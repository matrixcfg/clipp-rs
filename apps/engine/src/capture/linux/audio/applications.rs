//! Monitor selected sink inputs directly. Never open an unfiltered output
//! monitor, move playback streams or change the user's audio graph.
use super::{Game, Track, client::Client, stream};
use crate::capture::linux::x11::WindowProcess;
use anyhow::{Result, ensure};
use clipp_protocol::{AudioTracks, Choice, Preferences, Settings};
use libpulse_binding::{
    callbacks::ListResult,
    context::subscribe::InterestMaskSet,
    stream::{PeekResult, State, Stream},
};
use std::{
    cell::{Cell, RefCell},
    collections::{BTreeSet, HashMap, VecDeque},
    io::Write,
    os::unix::net::UnixStream,
    path::Path,
    process::Command,
    rc::Rc,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

fn connect() -> Result<Client> {
    let client = Client::connect()?;
    ensure!(
        client.context.is_local() == Some(true)
            && client
                .context
                .get_server_protocol_version()
                .is_some_and(|v| v >= 13),
        "Application audio requires a local server with stream monitoring"
    );
    Ok(client)
}

#[derive(PartialEq)]
struct Playback {
    index: u32,
    pid: u32,
    monitor: String,
    monitor_index: u32,
}

fn playbacks(client: &mut Client, include_corked: bool) -> Result<Vec<Playback>> {
    let monitors = Rc::new(RefCell::new(HashMap::new()));
    let list = monitors.clone();
    let operation = client.context.introspect().get_sink_info_list(move |item| {
        if let ListResult::Item(sink) = item
            && let Some(name) = &sink.monitor_source_name
        {
            list.borrow_mut()
                .insert(sink.index, (sink.monitor_source, name.to_string()));
        }
    });
    client.wait(operation)?;
    let streams = Rc::new(RefCell::new(Vec::new()));
    let list = streams.clone();
    let operation = client
        .context
        .introspect()
        .get_sink_input_info_list(move |item| {
            let ListResult::Item(input) = item else {
                return;
            };
            if input.mute || (input.corked && !include_corked) {
                return;
            }
            let pid = input
                .proplist
                .get_str("pipewire.sec.pid")
                .or_else(|| input.proplist.get_str("application.process.id"))
                .and_then(|s| s.parse().ok());
            if let Some(pid) = pid
                && let Some((index, name)) = monitors.borrow().get(&input.sink)
            {
                list.borrow_mut().push(Playback {
                    index: input.index,
                    pid,
                    monitor: name.clone(),
                    monitor_index: *index,
                });
            }
        });
    client.wait(operation)?;
    Ok(streams.take())
}

pub(super) fn choices() -> Result<Vec<Choice>> {
    let paths = playbacks(&mut connect()?, false)?
        .into_iter()
        .filter_map(|input| WindowProcess::open(input.pid)?.executable())
        .collect::<BTreeSet<_>>();
    let mut apps = paths
        .into_iter()
        .take(64)
        .map(|path| Choice {
            label: path
                .file_stem()
                .unwrap_or_default()
                .to_string_lossy()
                .into(),
            id: path.to_string_lossy().into(),
        })
        .collect::<Vec<_>>();
    apps.sort_by_key(|app| app.label.to_lowercase());
    Ok(apps)
}

struct Selection {
    prefs: Preferences,
    game: Game,
    level: u8,
}

impl Selection {
    fn route(&self, mut pid: u32, game: Option<&Path>) -> Option<(usize, u8)> {
        // Use the same pinned /proc identity and Wine/Proton path resolution
        // as game detection. A stream belongs to at most one selected tree.
        let mut selected = None;
        for _ in 0..64 {
            if pid <= 1 {
                break;
            }
            let Some(process) = WindowProcess::open(pid) else {
                break;
            };
            let Some(path) = process.executable() else {
                break;
            };
            if let Some(volume) = self.prefs.game_volume
                && game == Some(path.as_path())
            {
                return Some((0, volume));
            }
            if let Some((i, app)) = self
                .prefs
                .applications
                .iter()
                .enumerate()
                .find(|(_, app)| app.executable == path)
            {
                let slot = i + usize::from(self.prefs.game_volume.is_some());
                // A game ancestor must not unmute a selected child.
                if app.volume == 0 {
                    return Some((slot, 0));
                }
                selected.get_or_insert((slot, app.volume));
            }
            let Some(parent) = process.parent() else {
                break;
            };
            pid = parent;
        }
        selected
    }
}

pub(super) fn attach(
    cmd: &mut Command,
    settings: &Settings,
    game: Game,
) -> Result<(Track, Vec<String>)> {
    let mut prefs = settings.preferences.clone().unwrap_or_default();
    for app in &mut prefs.applications {
        if let Ok(path) = app.executable.canonicalize() {
            app.executable = path;
        }
    }
    let mut slots = Vec::new();
    if prefs.audio_tracks == AudioTracks::PerApplication {
        if prefs.game_volume.is_some() {
            slots.push("game".into());
        }
        slots.extend((0..prefs.applications.len()).map(|i| format!("app{i}")));
    }
    if slots.is_empty() {
        // Even a selection with no running apps must advance the audio clock.
        slots.push(if prefs.audio_tracks == AudioTracks::Separate {
            "system".into()
        } else {
            String::new()
        });
    }
    let outputs = (0..slots.len())
        .map(|_| Track::pipe(cmd, "f32le"))
        .collect::<Result<_>>()?;
    let level = settings.recording_options.unwrap_or_default().system_volume;
    let selection = Selection { prefs, game, level };
    let worker = Track::spawn("applications", move |stop| record(selection, outputs, stop))?;
    Ok((worker, slots))
}

struct Tap {
    playback: Playback,
    input: Stream,
    slot: usize,
    gain: f32,
    samples: VecDeque<i16>,
}

impl Tap {
    fn read(&mut self) -> Result<()> {
        if self.input.get_state() != State::Ready {
            return Ok(());
        }
        let device = self.input.get_device_index();
        ensure!(
            self.input.get_monitor_stream() == Some(self.playback.index)
                && (device == Some(self.playback.monitor_index)
                    || device == Some(self.playback.index)),
            "Application monitor changed its source"
        );
        while self.input.readable_size().unwrap_or(0) > 0 {
            match self.input.peek()? {
                PeekResult::Empty => break,
                PeekResult::Data(bytes) => self.samples.extend(
                    bytes
                        .chunks_exact(2)
                        .map(|p| i16::from_le_bytes([p[0], p[1]])),
                ),
                PeekResult::Hole(size) => self.samples.extend(std::iter::repeat_n(0, size / 2)),
            }
            self.input.discard()?;
            // Bound queued audio after a long scheduling pause.
            self.samples
                .drain(..self.samples.len().saturating_sub(9600));
        }
        Ok(())
    }
}

fn refresh(client: &mut Client, selection: &Selection, taps: &mut HashMap<u32, Tap>) -> Result<()> {
    let game = selection.game.lock().unwrap().clone();
    let mut old = std::mem::take(taps);
    for playback in playbacks(client, true)? {
        let Some((slot, volume)) = selection.route(playback.pid, game.as_deref()) else {
            continue;
        };
        if volume == 0 || selection.level == 0 {
            continue;
        }
        let index = playback.index;
        if let Some(tap) = old.remove(&index)
            && tap.playback == playback
            && tap.slot == slot
            && tap.input.get_state().is_good()
        {
            taps.insert(index, tap);
            continue;
        }
        let input = stream::open(client, "application", &playback.monitor, Some(index))?;
        let gain = f32::from(volume) * f32::from(selection.level) / (10000. * 32768.);
        taps.insert(
            index,
            Tap {
                playback,
                input,
                slot,
                gain,
                samples: VecDeque::new(),
            },
        );
    }
    Ok(())
}

fn record(selection: Selection, mut outputs: Vec<UnixStream>, stop: &AtomicBool) -> Result<()> {
    let mut client = connect()?;
    // Keep paused inputs attached and discover short-lived streams promptly.
    let changed = Rc::new(Cell::new(false));
    let notify = changed.clone();
    client
        .context
        .set_subscribe_callback(Some(Box::new(move |_, _, _| notify.set(true))));
    let subscription = client
        .context
        .subscribe(InterestMaskSet::SINK_INPUT, |_| {});
    client.wait(subscription)?;
    let mut taps = HashMap::new();
    let mut update = Instant::now();
    let mut next = update + Duration::from_millis(40);
    let mut blocks = vec![[0f32; 960]; outputs.len()];
    while !stop.load(Ordering::Relaxed) {
        if changed.replace(false) || Instant::now() >= update {
            refresh(&mut client, &selection, &mut taps)?;
            update = Instant::now() + Duration::from_millis(250);
        }
        client.poll_for(next.saturating_duration_since(Instant::now()))?;
        for tap in taps.values_mut() {
            tap.read()?;
        }
        if Instant::now() < next {
            continue;
        }
        blocks.fill([0.; 960]);
        for tap in taps.values_mut() {
            let slot = if blocks.len() == 1 { 0 } else { tap.slot };
            for (dst, sample) in blocks[slot]
                .iter_mut()
                .zip(tap.samples.drain(..tap.samples.len().min(960)))
            {
                *dst += f32::from(sample) * tap.gain;
            }
        }
        for (block, pipe) in blocks.iter().zip(&mut outputs) {
            let mut bytes = [0; 960 * 4];
            for (dst, sample) in bytes.chunks_exact_mut(4).zip(block) {
                dst.copy_from_slice(&sample.to_le_bytes());
            }
            pipe.write_all(&bytes)?;
        }
        next += Duration::from_millis(10);
    }
    Ok(())
}

#[test]
fn game_precedes_selected_wine_program_and_its_parent() -> Result<()> {
    use clipp_protocol::ApplicationAudio;
    use std::{fs, io::Read, os::unix::process::CommandExt, process::Stdio};

    let dir = tempfile::tempdir()?;
    let loader = dir.path().join("wine64-preloader");
    let game = dir.path().join("Game.exe");
    // A multicall cat can refuse to run under a different executable name.
    fs::copy("/bin/sh", &loader)?;
    fs::write(&game, [])?;
    let mut child = Command::new(loader)
        .arg0(format!("Z:{}", game.display()))
        .args(["-c", "printf x; read -r line"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    // Wait for the child before reading the Wine command line from /proc.
    child.stdout.as_mut().unwrap().read_exact(&mut [0])?;
    let mut selection = Selection {
        prefs: Preferences {
            game_volume: Some(40),
            applications: vec![
                ApplicationAudio {
                    executable: std::env::current_exe()?,
                    volume: 90,
                },
                ApplicationAudio {
                    executable: game.clone(),
                    volume: 0,
                },
            ],
            ..Default::default()
        },
        game: Game::default(),
        level: 100,
    };
    assert_eq!(selection.route(child.id(), Some(&game)), Some((0, 40)));
    assert_eq!(selection.route(child.id(), None), Some((2, 0)));
    let parent = std::env::current_exe()?;
    assert_eq!(selection.route(child.id(), Some(&parent)), Some((2, 0)));
    selection.prefs.applications.pop();
    assert_eq!(selection.route(child.id(), None), Some((1, 90)));
    child.wait()?;
    Ok(())
}
