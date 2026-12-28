use super::{Packet, RATE, Stereo, mix_packets};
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

struct Pending {
    gain: f32,
    packets: VecDeque<Packet>,
}

impl Pending {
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
    now: u64,
) {
    for (_, (_, mut pending)) in sources.extract_if(|_, (source, _)| !running(source)) {
        // A bad timestamp in the future must not keep a retired queue alive.
        pending.packets.retain(|p| p.start <= now);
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

fn roots<T>(matches: Vec<(u32, T, u8)>, parents: &HashMap<u32, u32>) -> Vec<(u32, T, u8)> {
    let selected: HashSet<_> = matches.iter().map(|(pid, ..)| *pid).collect();
    let parent = |pid: &u32| parents.get(pid).copied().filter(|p| *p != 0);
    matches
        .into_iter()
        .filter(|(pid, ..)| {
            // A parent's WASAPI loopback already contains all its children.
            !std::iter::successors(parent(pid), parent)
                .take(128)
                .any(|p| selected.contains(&p))
        })
        .take(32)
        .collect()
}

pub(super) struct ProcessMix {
    game: Arc<Mutex<Option<PathBuf>>>,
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

    fn discover(&self) -> Result<Vec<(u32, OwnedHandle, u8)>> {
        let game = game_snapshot(&self.game, self.game_volume);
        if game.is_none() && self.apps.is_empty() {
            return Ok(Vec::new());
        }
        let apps = || game.iter().chain(&self.apps);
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
                        && let Some(app) = apps().find(|a| matches_image(&a.executable, &path))
                    {
                        matches.push((pid, proc, app.volume));
                    }
                }
            }
            ok = unsafe { Process32NextW(snapshot.as_raw_handle(), &mut entry) };
        }
        Ok(roots(matches, &parents))
    }

    fn refresh_sources(&mut self, matches: Vec<(u32, OwnedHandle, u8)>) -> Result<()> {
        let mut roots = HashSet::new();
        for (pid, process, volume) in matches {
            roots.insert(pid);
            if !running(&process) {
                continue;
            }
            let gain = f32::from(volume) / 100.;
            if let Some((_, pending)) = self.sources.get_mut(&pid) {
                pending.gain = gain;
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
            let pending = Pending {
                gain,
                packets: VecDeque::new(),
            };
            self.sources.insert(pid, (source, pending));
        }
        self.sources.retain(|pid, _| roots.contains(pid));
        Ok(())
    }

    pub fn mix(&mut self, start: u64, output: &mut [Stereo], level: u8) -> Result<()> {
        let matches = (Instant::now() >= self.refresh)
            .then(|| self.discover())
            .transpose()?;
        // Check the old handles after taking the snapshot and before replacing
        // or removing any PID, even when the new selection is empty.
        retire_exited(
            &mut self.sources,
            &mut self.draining,
            |source| running(&source.process),
            (self.origin.elapsed().as_secs_f64() * f64::from(RATE)) as u64,
        );
        if let Some(matches) = matches {
            self.refresh_sources(matches)?;
            self.refresh = Instant::now() + Duration::from_secs(2);
        }
        for (source, pending) in self.sources.values_mut() {
            for _ in 0..32 {
                if !running(&source.process) {
                    break;
                }
                let frames = match source.capture.get_next_packet_size() {
                    Ok(None | Some(0)) => break,
                    _ if !running(&source.process) => break,
                    Ok(Some(frames)) => frames as usize,
                    Err(error) => return Err(error.into()),
                };
                ensure!(frames <= RATE as usize, "Oversized WASAPI packet");
                self.scratch.resize(frames * 8, 0);
                let packet = source.capture.read_from_device(&mut self.scratch);
                if !running(&source.process) {
                    break;
                }
                let (n, info) = packet?;
                let position = if info.flags.timestamp_error || info.timestamp < self.epoch {
                    (self.origin.elapsed().as_secs_f64() * f64::from(RATE)) as u64
                } else {
                    (info.timestamp - self.epoch) * u64::from(RATE) / 10_000_000
                };
                if !info.flags.silent && n > 0 {
                    let samples = self.scratch[..n as usize * 8]
                        .chunks_exact(8)
                        .map(|p| {
                            [
                                f32::from_le_bytes(p[..4].try_into().unwrap()),
                                f32::from_le_bytes(p[4..].try_into().unwrap()),
                            ]
                        })
                        .collect();
                    if pending.packets.len() >= 64 {
                        pending.packets.pop_front();
                    }
                    pending.packets.push_back(Packet {
                        start: position,
                        samples,
                    });
                }
            }
            pending.mix(start, output, level);
        }
        self.draining.retain_mut(|pending| {
            pending.mix(start, output, level);
            !pending.packets.is_empty()
        });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exited_process_drains_once_across_refresh_and_pid_reuse() -> Result<()> {
        let mut mix = ProcessMix::new(vec![], Arc::default(), None, Instant::now())?;
        let packet = |start| Packet {
            start,
            samples: vec![[1., -0.5]; 4],
        };
        let old = Pending {
            gain: 0.5,
            packets: VecDeque::from([packet(48_000), packet(48_002), packet(96_000)]),
        };
        let mut sources = HashMap::from([(7, (false, old))]);
        retire_exited(&mut sources, &mut mix.draining, |&alive| alive, 48_006);
        assert!(sources.is_empty());
        let replacement = Pending {
            gain: 1.,
            packets: VecDeque::new(),
        };
        sources.insert(7, (true, replacement));
        retire_exited(&mut sources, &mut mix.draining, |&alive| alive, 48_007);
        assert!(sources[&7].1.packets.is_empty());

        // The first refresh has no selected apps. Only the old queue is audible.
        let mut delay = [[0.; 2]; 3840];
        mix.mix(44_160, &mut delay, 50)?;
        assert!(delay.iter().all(|s| *s == [0.; 2]));
        let mut first = [[0.; 2]; 3];
        mix.mix(48_000, &mut first, 50)?;
        assert_eq!(first, [[0.25, -0.125]; 3]);
        let mut last = [[0.; 2]; 4];
        mix.mix(48_003, &mut last, 50)?;
        assert_eq!(
            last,
            [[0.25, -0.125], [0.25, -0.125], [0.25, -0.125], [0.; 2]]
        );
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
        let selected = [1, 2, 4, 7, 8, 10].map(|pid| (pid, (), 100));
        let roots = roots(selected.into(), &parents);
        assert_eq!(
            roots,
            [(1, (), 100), (4, (), 100), (8, (), 100), (10, (), 100)]
        );
    }

    #[test]
    fn root_limit_counts_only_independent_trees_in_discovery_order() {
        let selected = (1..=35).map(|pid| (pid, (), 100)).collect();
        let roots = roots(selected, &HashMap::from([(2, 1)]));
        assert_eq!(roots.len(), 32);
        assert_eq!(roots[31].0, 33);
    }
}
