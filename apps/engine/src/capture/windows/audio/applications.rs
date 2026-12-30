use super::{Block, Packet, RATE, Stereo, mix_packets};
use crate::capture::games::{process_path, same_path};
use anyhow::{Context, Result, ensure};
use clipp_protocol::ApplicationAudio;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    ffi::{OsStr, OsString},
    mem::size_of,
    os::windows::{
        ffi::OsStringExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use wasapi::{AudioCaptureClient, AudioClient, Direction, SampleType, StreamMode, WaveFormat};
use windows_sys::Win32::{
    Foundation::{INVALID_HANDLE_VALUE, WAIT_TIMEOUT},
    System::{
        Diagnostics::ToolHelp::*,
        Performance::{QueryPerformanceCounter, QueryPerformanceFrequency},
        Threading::{
            OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
            WaitForSingleObject,
        },
    },
};

struct Loopback {
    _client: AudioClient,
    capture: AudioCaptureClient,
    process: OwnedHandle,
}

fn running(process: &OwnedHandle) -> bool {
    unsafe { WaitForSingleObject(process.as_raw_handle(), 0) == WAIT_TIMEOUT }
}

fn elapsed_frames(elapsed: Duration) -> u64 {
    (elapsed.as_nanos() * u128::from(RATE) / 1_000_000_000) as u64
}

fn decode_packet(data: &[u8], info: wasapi::BufferInfo, epoch: u64, acquired: Duration) -> Packet {
    let frames = data.chunks_exact(size_of::<Stereo>());
    let (start, skip) = if info.flags.timestamp_error || info.timestamp < epoch {
        // The read completes at the end of the fallback interval. Discard any
        // leading frames before the recording origin instead of shifting them.
        let end = elapsed_frames(acquired);
        let len = frames.len() as u64;
        (end.saturating_sub(len), len.saturating_sub(end) as usize)
    } else {
        ((info.timestamp - epoch) * u64::from(RATE) / 10_000_000, 0)
    };
    let samples = frames
        .skip(skip)
        .map(|p| {
            [
                f32::from_le_bytes(p[..4].try_into().unwrap()),
                f32::from_le_bytes(p[4..].try_into().unwrap()),
            ]
        })
        .collect();
    Packet { start, samples }
}

struct Pending {
    slot: usize,
    gain: f32,
    packets: VecDeque<Packet>,
}

impl Pending {
    fn route(&mut self, start: u64, system: &mut [Stereo], processes: &mut [Block], level: u8) {
        let output = if processes.is_empty() {
            system
        } else {
            &mut processes[self.slot][..system.len()]
        };
        self.mix(start, output, level);
    }

    fn truncate_at(&mut self, cutoff: u64) {
        self.packets.retain_mut(|p| {
            p.samples.truncate(cutoff.saturating_sub(p.start) as usize);
            !p.samples.is_empty()
        });
    }

    fn mix(&mut self, start: u64, output: &mut [Stereo], level: u8) {
        mix_packets(
            &mut self.packets,
            start,
            output,
            self.gain * f32::from(level) / 100.,
            false,
        );
    }
}

// Only PCM survives process exit. Never key a draining queue by a reusable PID.
fn retire_exited<T>(
    sources: &mut HashMap<u32, (T, Pending)>,
    draining: &mut Vec<Pending>,
    running: impl Fn(&T) -> bool,
    cutoff: u64,
) {
    for (_, (_, mut pending)) in sources.extract_if(|_, (source, _)| !running(source)) {
        pending.truncate_at(cutoff);
        if !pending.packets.is_empty() {
            draining.push(pending);
        }
    }
}

struct Apartment(std::marker::PhantomData<*mut ()>);

impl Apartment {
    fn mta() -> Result<Self> {
        wasapi::initialize_mta()
            .ok()
            .context("Initializing WASAPI multithreaded apartment")?;
        Ok(Self(std::marker::PhantomData))
    }
}

impl Drop for Apartment {
    fn drop(&mut self) {
        // The guard stays on the initializing thread and outlives its audio clients.
        unsafe {
            wasapi::deinitialize();
        }
    }
}

pub(in crate::capture) fn active_applications() -> Result<Vec<clipp_protocol::Choice>> {
    let _apartment = Apartment::mta().ok();
    let devices = wasapi::DeviceEnumerator::new()?.get_device_collection(Direction::Render)?;
    let mut paths = std::collections::BTreeSet::new();
    'devices: for device in (&devices).into_iter().flatten() {
        let Ok(sessions) = device
            .get_iaudiosessionmanager()
            .and_then(|m| m.get_audiosessionenumerator())
        else {
            continue;
        };
        for session in (&sessions).into_iter().flatten() {
            if session.get_state().ok() != Some(wasapi::SessionState::Active) {
                continue;
            }
            let Ok(pid) = session.get_process_id() else {
                continue;
            };
            let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
            if !handle.is_null() {
                let handle = unsafe { OwnedHandle::from_raw_handle(handle) };
                if let Some(path) = process_path(handle.as_raw_handle()) {
                    paths.insert(path);
                }
            }
            if paths.len() >= 64 {
                break 'devices;
            }
        }
    }
    let mut list = paths
        .into_iter()
        .map(|p| clipp_protocol::Choice {
            label: p.file_stem().unwrap_or_default().to_string_lossy().into(),
            id: p.to_string_lossy().into(),
        })
        .collect::<Vec<_>>();
    list.sort_by_key(|c| c.label.to_lowercase());
    Ok(list)
}

fn matches_name(app: &Path, name: &OsStr) -> bool {
    app.file_name().is_some_and(|n| {
        n.eq_ignore_ascii_case(name)
            || ((!n.is_ascii() || !name.is_ascii())
                && n.to_string_lossy().to_lowercase() == name.to_string_lossy().to_lowercase())
    })
}

fn matches_image(app: &Path, image: &Path) -> bool {
    if !same_path(app, image) {
        return false;
    }
    let Some((a, b)) = app.file_name().zip(image.file_name()) else {
        return false;
    };
    // Unicode case variants can be distinct files in a case-sensitive directory.
    a.eq_ignore_ascii_case(b)
        || matches!((app.canonicalize(), image.canonicalize()), (Ok(a), Ok(b)) if a == b)
}

fn game_snapshot(game: &Mutex<Option<PathBuf>>, volume: Option<u8>) -> Option<ApplicationAudio> {
    let volume = volume?;
    let executable = game.lock().unwrap().clone()?;
    Some(ApplicationAudio { executable, volume })
}

// A selected game can also appear in the application list. Give its tree
// to Game once, leaving the application's own slot available when it changes.
fn route(
    game: Option<&ApplicationAudio>,
    apps: &[ApplicationAudio],
    path: &Path,
) -> Option<(usize, u8)> {
    game.map(|app| (0, app))
        .into_iter()
        .chain(apps.iter().enumerate().map(|(i, app)| (i + 1, app)))
        .find(|(_, app)| matches_image(&app.executable, path))
        .map(|(slot, app)| (slot, app.volume))
}

type Match<T = OwnedHandle> = (u32, T, (usize, u8));

fn roots<T>(matches: Vec<Match<T>>, parents: &HashMap<u32, u32>) -> Vec<Match<T>> {
    let selected: HashSet<_> = matches.iter().map(|(pid, ..)| *pid).collect();
    let parent = |pid: &u32| parents.get(pid).copied().filter(|p| *p != 0);
    let ancestors = |pid: &u32| std::iter::successors(parent(pid), parent).take(128);
    // WASAPI includes all descendants. A muted child cannot be subtracted
    // from a parent's loopback, so leave that entire tree silent.
    let mut muted = HashSet::new();
    for (pid, _, (_, level)) in &matches {
        if *level == 0 {
            muted.insert(*pid);
            muted.extend(ancestors(pid));
        }
    }
    matches
        .into_iter()
        .filter(|(pid, ..)| !muted.contains(pid) && !ancestors(pid).any(|p| selected.contains(&p)))
        .take(32)
        .collect()
}

pub(super) struct ProcessMix {
    game: Arc<Mutex<Option<PathBuf>>>,
    last_game: Option<ApplicationAudio>,
    game_volume: Option<u8>,
    apps: Vec<ApplicationAudio>,
    sources: HashMap<u32, (Loopback, Pending)>,
    draining: Vec<Pending>,
    refresh: Instant,
    epoch: u64,
    origin: Instant,
    scratch: Vec<u8>,
    // Fields drop in declaration order. Release all sources before COM.
    _apartment: Apartment,
}
impl ProcessMix {
    pub fn new(
        apps: Vec<ApplicationAudio>,
        game: Arc<Mutex<Option<PathBuf>>>,
        game_volume: Option<u8>,
        origin: Instant,
    ) -> Result<Self> {
        let apartment = Apartment::mta()?;
        let (mut freq, mut tick) = (0, 0);
        ensure!(
            unsafe { QueryPerformanceFrequency(&mut freq) } != 0
                && unsafe { QueryPerformanceCounter(&mut tick) } != 0,
            "Audio clock unavailable"
        );
        let epoch = ((tick as u128 * 10_000_000 / freq as u128) as u64)
            .saturating_sub((origin.elapsed().as_nanos() / 100) as u64);
        Ok(Self {
            apps,
            game,
            last_game: None,
            game_volume,
            sources: HashMap::new(),
            draining: Vec::new(),
            refresh: Instant::now(),
            epoch,
            origin,
            scratch: Vec::new(),
            _apartment: apartment,
        })
    }

    fn discover(&self, game: Option<&ApplicationAudio>) -> Result<Vec<Match>> {
        if game.is_none() && self.apps.is_empty() {
            return Ok(Vec::new());
        }
        let apps = || game.into_iter().chain(&self.apps);
        let handle = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
        ensure!(
            handle != INVALID_HANDLE_VALUE,
            "Cannot list running audio applications"
        );
        let snapshot = unsafe { OwnedHandle::from_raw_handle(handle) };
        let mut entry = PROCESSENTRY32W {
            dwSize: size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut parents = HashMap::new();
        let mut matches = Vec::new();
        let mut ok = unsafe { Process32FirstW(snapshot.as_raw_handle(), &mut entry) };
        while ok != 0 {
            let pid = entry.th32ProcessID;
            parents.insert(pid, entry.th32ParentProcessID);
            let name = OsString::from_wide(
                &entry.szExeFile[..entry
                    .szExeFile
                    .iter()
                    .position(|v| *v == 0)
                    .unwrap_or(entry.szExeFile.len())],
            );
            if apps().any(|a| matches_name(&a.executable, &name)) {
                let handle = unsafe {
                    OpenProcess(
                        PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                        0,
                        pid,
                    )
                };
                if !handle.is_null() {
                    let proc = unsafe { OwnedHandle::from_raw_handle(handle) };
                    if let Some(path) = process_path(proc.as_raw_handle())
                        && let Some(route) = route(game, &self.apps, &path)
                    {
                        matches.push((pid, proc, route));
                    }
                }
            }
            ok = unsafe { Process32NextW(snapshot.as_raw_handle(), &mut entry) };
        }
        Ok(roots(matches, &parents))
    }

    fn refresh_sources(&mut self, matches: Vec<Match>) -> Result<()> {
        let mut roots = HashSet::new();
        for (pid, process, (slot, volume)) in matches {
            roots.insert(pid);
            if !running(&process) {
                continue;
            }
            let gain = f32::from(volume) / 100.;
            let pending = Pending {
                slot,
                gain,
                packets: VecDeque::new(),
            };
            if let Some((_, current)) = self.sources.get_mut(&pid) {
                if current.slot != slot {
                    self.draining.push(std::mem::replace(current, pending));
                }
                continue;
            }
            let client = AudioClient::new_application_loopback_client(pid, true);
            // Activation uses a numeric PID and can outlive the selected process.
            if !running(&process) {
                continue;
            }
            let mut client = client.context("Opening application loopback")?;
            client.initialize_client(
                &WaveFormat::new(32, 32, SampleType::Float, RATE as usize, 2, None),
                Direction::Capture,
                StreamMode::PollingShared {
                    autoconvert: true,
                    buffer_duration_hns: 400000,
                },
                None,
            )?;
            let capture = client.get_audiocaptureclient()?;
            client.start_stream()?;
            let source = Loopback {
                _client: client,
                capture,
                process,
            };
            self.sources.insert(pid, (source, pending));
        }
        self.sources.retain(|pid, _| roots.contains(pid));
        Ok(())
    }

    pub fn mix(
        &mut self,
        start: u64,
        output: &mut [Stereo],
        processes: &mut [Block],
        level: u8,
    ) -> Result<()> {
        let game = game_snapshot(&self.game, self.game_volume);
        let watch_mutes = self.game_volume == Some(0) || self.apps.iter().any(|a| a.volume == 0);
        let matches = (Instant::now() >= self.refresh || game != self.last_game)
            .then(|| self.discover(game.as_ref()))
            .transpose()?;
        // Check the old handles after taking the snapshot and before replacing
        // or removing any PID, even when the new selection is empty.
        retire_exited(
            &mut self.sources,
            &mut self.draining,
            |source| running(&source.process),
            elapsed_frames(self.origin.elapsed()),
        );
        if let Some(matches) = matches {
            self.refresh_sources(matches)?;
            // Recheck muted children inside the mixer's 80 ms capture delay.
            self.last_game = game;
            self.refresh = Instant::now()
                + if watch_mutes && !self.sources.is_empty() {
                    Duration::from_millis(50)
                } else {
                    Duration::from_secs(2)
                };
        }
        // A retired tree can no longer be checked for muted descendants.
        if watch_mutes {
            self.draining.clear();
        }
        for (source, pending) in self.sources.values_mut() {
            // Exit during polling must use this block's cutoff, even though
            // the next pass will detach the client from the PID map.
            let live = |pending: &mut Pending| {
                let alive = running(&source.process);
                if !alive && watch_mutes {
                    pending.packets.clear();
                } else if !alive {
                    pending.truncate_at(elapsed_frames(self.origin.elapsed()));
                }
                alive
            };
            for _ in 0..32 {
                if !live(pending) {
                    break;
                }
                let frames = match source.capture.get_next_packet_size() {
                    _ if !live(pending) => break,
                    Ok(None | Some(0)) => break,
                    Ok(Some(frames)) => frames as usize,
                    Err(error) => return Err(error.into()),
                };
                ensure!(frames <= RATE as usize, "Oversized WASAPI packet");
                self.scratch.resize(frames * size_of::<Stereo>(), 0);
                let packet = source.capture.read_from_device(&mut self.scratch);
                let acquired = self.origin.elapsed();
                if !live(pending) {
                    break;
                }
                let (n, info) = packet?;
                if !info.flags.silent && n > 0 {
                    let data = &self.scratch[..n as usize * size_of::<Stereo>()];
                    let packet = decode_packet(data, info, self.epoch, acquired);
                    if packet.samples.is_empty() {
                        continue;
                    }
                    if pending.packets.len() >= 64 {
                        pending.packets.pop_front();
                    }
                    pending.packets.push_back(packet);
                }
            }
            pending.route(start, output, processes, level);
        }
        self.draining.retain_mut(|pending| {
            pending.route(start, output, processes, level);
            !pending.packets.is_empty()
        });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn game_overlap_and_restarts_keep_the_same_application_slots() {
        let app = |exe: &str, volume| ApplicationAudio {
            executable: exe.into(),
            volume,
        };
        let apps = [app("chat.exe", 50), app("music.exe", 25)];
        let game = app("chat.exe", 80);
        assert_eq!(route(Some(&game), &apps, Path::new("other.exe")), None);
        assert_eq!(
            route(Some(&game), &apps, Path::new("chat.exe")),
            Some((0, 80))
        );
        assert_eq!(route(None, &apps, Path::new("chat.exe")), Some((1, 50)));
        let mut blocks = vec![[[0.; 2]; super::super::BLOCK]; 3];
        let mut system = [[0.; 2]; super::super::BLOCK];
        for (start, name) in [
            (0, "music.exe"),
            (0, "music.exe"),
            (3, "chat.exe"),
            (5, "music.exe"),
        ] {
            let (slot, level) = route(None, &apps, Path::new(name)).unwrap();
            let mut pending = Pending {
                slot,
                gain: f32::from(level) / 100.,
                packets: VecDeque::from([Packet {
                    start,
                    samples: vec![[1., -1.]; 2],
                }]),
            };
            pending.route(0, &mut system, &mut blocks, 50);
        }
        assert_eq!(blocks[2][0], [0.25, -0.25]);
        assert_eq!(blocks[2][3], [0., 0.]);
        assert_eq!(blocks[1][3], [0.25, -0.25]);
        assert_eq!(blocks[2][5], [0.125, -0.125]);
        assert_eq!(blocks[0], system);
    }

    #[test]
    fn retirement_keeps_only_the_frames_before_the_exclusive_cutoff() {
        let packet = |start| Packet {
            start,
            samples: (0..480).map(|i| [i as f32, -(i as f32) - 1.]).collect(),
        };
        let old = Pending {
            slot: 1,
            gain: 1.,
            packets: VecDeque::from([packet(48_000), packet(48_064), packet(48_096)]),
        };
        let mut sources = HashMap::from([(7, (false, old))]);
        let mut draining = Vec::new();
        retire_exited(&mut sources, &mut draining, |&alive| alive, 48_096);

        let mut output = [[0.; 2]; 480];
        let (first, rest) = output.split_at_mut(80);
        draining[0].mix(48_000, first, 100);
        draining[0].mix(48_080, rest, 100);
        for (i, frame) in output[..96].iter().enumerate() {
            assert_eq!(*frame, [i as f32, -(i as f32) - 1.]);
        }
        assert!(output[96..].iter().all(|s| *s == [0.; 2]));
        assert!(draining[0].packets.is_empty());
    }

    #[test]
    fn fallback_ends_at_acquisition_and_preserves_stereo_frames() {
        let data: Vec<_> = (0..480)
            .flat_map(|i| [i as f32, -(i as f32)])
            .flat_map(f32::to_le_bytes)
            .collect();
        let mut info = wasapi::BufferInfo::none();
        let epoch = 10_000_000;
        info.timestamp = epoch + 10_000_000;
        let acquired = Duration::from_millis(1002);
        assert_eq!(decode_packet(&data, info, epoch, acquired).start, 48_000);

        info.flags.timestamp_error = true;
        let packet = decode_packet(&data, info, epoch, acquired);
        assert_eq!(packet.start, 47_616);
        assert_eq!(packet.samples.len(), 480);
        assert_eq!(packet.samples[479], [479., -479.]);

        info.flags.timestamp_error = false;
        info.timestamp = epoch - 1;
        let packet = decode_packet(&data, info, epoch, Duration::from_millis(2));
        assert_eq!(packet.start, 0);
        assert_eq!(packet.samples.len(), 96);
        assert_eq!(packet.samples[0], [384., -384.]);
        assert_eq!(packet.samples[95], [479., -479.]);
    }

    #[test]
    fn exited_process_drains_once_across_refresh_and_pid_reuse() -> Result<()> {
        let mut mix = ProcessMix::new(vec![], Arc::default(), None, Instant::now())?;
        let packet = |start| Packet {
            start,
            samples: vec![[1., -0.5]; 4],
        };
        let old = Pending {
            slot: 1,
            gain: 0.5,
            packets: VecDeque::from([packet(48_000), packet(48_002), packet(96_000)]),
        };
        let mut sources = HashMap::from([(7, (false, old))]);
        retire_exited(&mut sources, &mut mix.draining, |&alive| alive, 48_006);
        assert!(sources.is_empty());
        let replacement = Pending {
            slot: 2,
            gain: 1.,
            packets: VecDeque::new(),
        };
        sources.insert(7, (true, replacement));
        retire_exited(&mut sources, &mut mix.draining, |&alive| alive, 48_007);
        assert!(sources[&7].1.packets.is_empty());

        // The first refresh has no selected apps. Only the old queue is audible.
        let mut delay = [[0.; 2]; 3840];
        mix.mix(44_160, &mut delay, &mut [], 50)?;
        assert!(delay.iter().all(|s| *s == [0.; 2]));
        let mut first = [[0.; 2]; 3];
        mix.mix(48_000, &mut first, &mut [], 50)?;
        assert_eq!(first, [[0.25, -0.125]; 3]);
        let mut last = [[0.; 2]; 4];
        mix.mix(48_003, &mut last, &mut [], 50)?;
        assert_eq!(
            last,
            [[0.25, -0.125], [0.25, -0.125], [0.25, -0.125], [0.; 2]]
        );
        assert!(mix.draining.is_empty());

        // The parent exited between snapshots. Its tail could contain a
        // muted child, even if the child has also exited by the next scan.
        mix.apps.push(ApplicationAudio {
            executable: "muted.exe".into(),
            volume: 0,
        });
        let replacement = sources.get_mut(&7).unwrap();
        replacement.0 = false;
        replacement.1.packets.push_back(packet(48_008));
        retire_exited(&mut sources, &mut mix.draining, |&alive| alive, 48_012);
        let mut blocks = vec![[[0.; 2]; super::super::BLOCK]; 3];
        let mut output = [[0.; 2]; 4];
        mix.mix(48_008, &mut output, &mut blocks, 100)?;
        assert_eq!(output, [[0.; 2]; 4]);
        assert_eq!(blocks[2][..4], [[0.; 2]; 4]);
        assert!(mix.draining.is_empty());
        Ok(())
    }

    #[test]
    fn unicode_name_still_requires_the_selected_image() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let app = temp.path().join("Äpp.exe");
        let image = temp.path().join("äpp.exe");
        assert!(matches_name(&app, image.file_name().unwrap()));
        assert!(!matches_name(&app, OsStr::new("other.exe")));
        assert!(!matches_image(&app, &image));
        std::fs::write(&image, b"synthetic")?;
        // On a case-sensitive filesystem the configured spelling must resolve too.
        assert_eq!(matches_image(&app, &image), app.exists());
        if !app.exists() {
            std::fs::write(&app, b"other")?;
            assert!(!matches_image(&app, &image));
        }
        let other = temp.path().join("other/äpp.exe");
        std::fs::create_dir(temp.path().join("other"))?;
        std::fs::write(&other, b"other")?;
        assert!(!matches_image(&image, &other));
        assert!(matches_image(&image, &image));
        Ok(())
    }

    #[test]
    fn game_snapshot_releases_the_lock_before_matching() {
        let game = Mutex::new(Some(PathBuf::from("first.exe")));
        let snapshot = game_snapshot(&game, Some(25)).unwrap();
        *game.try_lock().unwrap() = Some(PathBuf::from("next.exe"));
        assert_eq!(snapshot.executable, Path::new("first.exe"));
        assert_eq!(snapshot.volume, 25);
        assert!(game_snapshot(&game, None).is_none());
    }

    #[test]
    fn process_roots_stop_at_missing_parents_zero_and_cycles() {
        let parents = HashMap::from([
            (1, 0),
            (0, 1),
            (2, 3),
            (3, 1),
            (4, 5),
            (5, 6),
            (6, 5),
            (7, 7),
            (8, 9),
        ]);
        let mut selected = [1, 2, 4, 7, 8, 10].map(|pid| (pid, (), (pid as usize, 100)));
        let audible = |matches| {
            roots(matches, &parents)
                .into_iter()
                .map(|m| m.0)
                .collect::<Vec<_>>()
        };
        assert_eq!(audible(selected.into()), [1, 4, 8, 10]);
        selected[1] = (2, (), (2, 0));
        assert_eq!(audible(selected.into()), [4, 8, 10]);
    }

    #[test]
    fn root_limit_counts_only_independent_trees_in_discovery_order() {
        let selected = (1..=35).map(|pid| (pid, (), (0, 100))).collect();
        let roots = roots(selected, &HashMap::from([(2, 1)]));
        assert_eq!(roots.len(), 32);
        assert_eq!(roots[31].0, 33);
    }
}
