"""Run through scripts/test-linux.sh, never on a user's display."""

if not __debug__:
    raise SystemExit("Linux QA requires assertions. Disable PYTHONOPTIMIZE and run without -O.")

from contextlib import contextmanager
import fcntl
import json
import os
from pathlib import Path
import shutil
import socket
import subprocess as sp
import sys
import time

from linux_audio import (
    CHAT_TONES, MUSIC_TONE, check_app_tracks, check_disconnect, check_monitor_rejected,
    check_tracks, private_audio, tone,
)

if os.environ.get("CLIPP_SCOPE") != "linux-smoke" or Path.home() / "run" != Path(os.environ["XDG_RUNTIME_DIR"]):
    sys.exit("Use scripts/test-linux.sh to create the isolated session")

binaries = Path(sys.argv[1]).resolve()
engine = binaries / "clipp-engine"
dashboard = Path(sys.argv[2]).resolve() if sys.argv[2] else binaries / "clipp-dashboard"
engine_only = sys.argv[3] == "engine"
runtime = Path(os.environ["XDG_RUNTIME_DIR"]) / "clipp-rs-linux-smoke"
library = Path(os.environ["XDG_DATA_HOME"]) / "clipp-rs-tests/linux-smoke"


def wait_for(check, reason, timeout=20):
    end = time.monotonic() + timeout
    while time.monotonic() < end:
        if result := check():
            return result
        time.sleep(0.15)
    raise RuntimeError(reason)


def command(op, **data):
    result = sp.run([engine, "--command", json.dumps(dict(op=op, **data))],
                    capture_output=True, text=True, timeout=65)
    response = json.loads(result.stdout)
    if "Err" in response:
        raise RuntimeError(f"{op} failed. {response['Err']}")
    return response["Ok"]


def check_monitor_order():
    # RandR 1.5 virtual monitors need no physical outputs.
    def displays():
        return [s for s in command("sources")["targets"] if s["id"].startswith("display:")]

    def monitor(width):
        return next(s["id"] for s in displays() if f"{width} × 800" in s["label"])

    try:
        sp.run(["xrandr", "--setmonitor", "right", "780/204x800/205+500+0", "none"], check=True)
    except FileNotFoundError:
        print("Skipping virtual monitor checks. Install x11-xserver-utils for xrandr.")
        return
    try:
        selected = monitor(780)
        command("configure", settings=dict(target=selected, replay_enabled=False))
        sp.run(["xrandr", "--setmonitor", "left", "500/160x800/205+0+0", "none"], check=True)
        try:
            assert monitor(780) == selected, "Reordering displays changed the selected monitor"
            left = monitor(500)
            command("configure", settings=dict(target=left, replay_enabled=False))
        finally:
            sp.run(["xrandr", "--delmonitor", "left"], check=True)
        try:
            command("screenshot")
        except RuntimeError as error:
            assert "disconnected" in str(error), error
        else:
            raise AssertionError("A different monitor replaced the missing screenshot source")
        assert command("status")["settings"]["target"] == left
        error = reject_switch(dict(target=left, desktop_audio="", microphone=""), replay_enabled=True)
        assert "disconnected" in error, error
        assert not command("status")["capture"]["active"]
    finally:
        sp.run(["xrandr", "--delmonitor", "right"], check=True)
    print("X11 monitor selections survive reordering and reject disconnected displays")


def check_missing_display_at_startup():
    path = library / "settings.json"
    saved = json.loads(path.read_text())
    # A previous login selected a RandR monitor named "missing".
    path.write_text(json.dumps({**saved, "target": "display:x11:bWlzc2luZw",
                                "replay_enabled": True, "microphone": "", "desktop_audio": ""}))
    with recorder() as state:
        assert not state["capture"]["active"] and not state["settings"]["replay_enabled"]
        assert not json.loads(path.read_text())["replay_enabled"]
    print("A missing display at startup leaves Replay off on disk")


def offered_window(title):
    return next((t["id"] for t in command("sources")["targets"]
                 if t["label"] == title and t["id"].startswith("window:")), None)


def recorder_ready(process):
    # A previous recorder can leave its socket on disk until the next bind.
    if process.poll() is not None:
        raise RuntimeError(f"Recorder exited with {process.returncode}")
    try:
        status = command("status")
    except RuntimeError:
        return None
    return status if status["pid"] == process.pid else None


@contextmanager
def recorder(**environment):
    child = sp.Popen([engine, "--background"], env={**os.environ, **environment})
    try:
        yield wait_for(lambda: recorder_ready(child), "Recorder did not start")
        command("quit")
        assert child.wait(timeout=10) == 0
    finally:
        if child.poll() is None:
            child.terminate()
            child.wait(timeout=5)


def check_window_tickets():
    previous = None
    for title in ("First window", "Replacement window"):
        with sp.Popen(["xmessage", "-title", title, "Synthetic"]) as window:
            try:
                with recorder() as state:
                    current = wait_for(lambda: offered_window(title), "Missing X11 window")
                    assert offered_window(title) == current
                    if previous is not None:
                        saved = state["settings"]
                        assert saved["target"] == "window:0" and not saved["replay_enabled"]
                        assert previous != current
                        for stale in (previous, "window:+0" + previous.removeprefix("window:")):
                            error = reject_switch({}, target=stale)
                            assert "Refresh the window list" in error, error
                    command("configure", settings=dict(target=current))
                    previous = current
            finally:
                window.terminate()
    print("Window choices survive refresh and expire on recorder restart")


def check_desktop_change():
    settings = dict(target="display:0", width=640, height=360, fps=24, replay_enabled=True,
                    encoder="software", desktop_audio="", microphone="")
    with recorder():
        command("configure", settings=settings)
    with recorder() as same:
        assert same["capture"]["active"] and same["settings"]["replay_enabled"]

    # Simulate a Wayland service inheriting only the XWayland display.
    with recorder(XDG_SESSION_TYPE="wayland") as other:
        assert not other["capture"]["active"] and not other["settings"]["replay_enabled"]
        assert "capture_desktop" not in other["settings"] and other["settings"]["fps"] == 24
        assert any(t["id"] == "portal:window" for t in command("sources")["targets"])
        command("configure", settings={**settings, "replay_enabled": False})

    # Restore a saved portal display on X11 without asking for actual sharing.
    path = library / "settings.json"
    saved = json.loads(path.read_text())
    assert saved["capture_desktop"] == "wayland"
    path.write_text(json.dumps({**saved, "replay_enabled": True}))
    with recorder() as other:
        assert not other["capture"]["active"] and not other["settings"]["replay_enabled"]
    print("Saved Replay stays on the desktop that selected the display")


def media(pattern, before=()):
    return wait_for(lambda: next((p for p in library.rglob(pattern) if p not in before), None),
                    f"Missing {pattern}")


def probe(path):
    return json.loads(sp.check_output([
        "ffprobe", "-v", "error", "-show_streams", "-of", "json", path,
    ]))["streams"]


def cursor_pixels(image):
    # The fixture is centered on the stationary pointer in the private Xvfb.
    return sp.check_output([
        "ffmpeg", "-v", "error", "-i", image, "-vf", "crop=96:96",
        "-pix_fmt", "rgb24", "-f", "rawvideo", "-",
    ], timeout=5)


def check_window_cursor(settings, baseline):
    def snapshot():
        before = set(library.rglob("Screenshot-*.png"))
        command("screenshot")
        return cursor_pixels(media("Screenshot-*.png", before))

    def frames():
        return command("status")["capture"]["frames"]

    command("configure", settings={**settings, "replay_enabled": True, "fps": 12})
    assert snapshot() != baseline, "Missing pointer on the selected window"
    with sp.Popen(["xmessage", "-geometry", "480x320+400+240", "-title", "Cover", "Other app"]) as cover:
        try:
            wait_for(lambda: offered_window("Cover"), "Missing covering window")
            first = frames()
            wait_for(lambda: frames() >= first + 3, "Covered window stalled")
            assert snapshot() == baseline, "The covering app's cursor leaked into the selected window"
        finally:
            cover.terminate()
    print("The window cursor belongs to the selected application")


def reject_switch(settings, **change):
    try:
        command("configure", settings={**settings, **change})
    except RuntimeError as error:
        return str(error)
    raise AssertionError(f"Unexpectedly accepted {change}")


def check_source_switches(settings):
    # A missing display fails when opening the input. A stale window fails
    # earlier, when resolving the picker entry. Neither may re-arm the desktop.
    for change in (dict(target="display:99"), dict(target="window:999999"),
                   dict(microphone="missing-mic")):
        assert command("status")["capture"]["active"]
        error = reject_switch(settings, **change)
        status = command("status")
        assert "Replay paused" in error, error
        assert not status["capture"]["active"], (change, error, status["capture"])
        assert not status["settings"]["replay_enabled"], error
        saved = json.loads((library / "settings.json").read_text())
        assert not saved["replay_enabled"], saved
        assert all(saved[key] == settings[key] for key in change), saved
        command("configure", settings=settings)
    print("Failed source switches leave replay off until explicitly resumed")


def check_game_presets():
    # Give two synthetic windows distinct executables, as a window manager
    # would report them to the recorder. Both stay open during preset changes.
    games = []
    try:
        for name in ("First", "Second"):
            exe = shutil.copy(shutil.which("xmessage"), Path.home() / name)
            window = sp.Popen([exe, "-title", name, "-geometry", "320x240", "Game"])
            games.append(window)
            wait_for(lambda: offered_window(name), f"Missing {name} window")
            xid = sp.check_output(["xdotool", "search", "--name", f"^{name}$"], text=True).strip()
            sp.run(["xprop", "-id", xid, "-f", "_NET_WM_PID", "32c", "-set",
                    "_NET_WM_PID", str(window.pid)], check=True)
            command("register_game", path=str(exe), name=name)

        def preset(name, mode):
            command("save_game_preset", preset=dict(executable=str(Path.home() / name),
                                                     name=name, mode=mode))

        def recording(name):
            capture = command("status")["capture"]
            return capture["active"] and capture.get("game") == name

        preset("First", "off")
        settings = dict(target="game:auto", replay_enabled=True, width=640, height=360,
                        encoder="software", fps=24, desktop_audio="", microphone="")
        command("configure", settings=settings)
        wait_for(lambda: recording("Second"), "Disabled game blocked automatic capture")
        preset("First", "clips")
        wait_for(lambda: recording("Second"), "An unrelated preset displaced the active game")
        preset("Second", "off")
        wait_for(lambda: recording("First"), "Disabling the active game blocked the next one")
        command("configure", settings={**settings, "replay_enabled": False})
    finally:
        for window in games:
            window.terminate()
            window.wait(timeout=5)
    print("Automatic capture skips disabled games and follows preset changes")


def check_quick_preview(clip):
    # Test scopes skip desktop shortcuts. Use the same private pipe as the recorder.
    before = command("status")["capture"]

    def visible():
        return sp.run(["xdotool", "search", "--onlyvisible", "--name", "^Quick Clip Preview"],
                      capture_output=True, timeout=5).stdout.strip()

    with sp.Popen([dashboard, "--quick-preview"], stdin=sp.PIPE, text=True) as player:
        try:
            request = dict(path=str(clip), theme="oled", muted=True, volume=35)
            print(json.dumps(request), file=player.stdin, flush=True)
            wait_for(visible, "Quick Clip Preview did not open")
            with (runtime / "dashboard.lock").open() as lock:
                fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            wait_for(lambda: command("status")["capture"]["frames"] > before["frames"],
                     "Recording stalled during preview")
            player.stdin.close()
            assert player.wait(timeout=10) == 0
        finally:
            if player.poll() is None:
                player.terminate()
    after = command("status")["capture"]
    assert after["recording"] and after["encoder_pid"] == before["encoder_pid"]
    print("Quick Clip Preview opened and closed during recording with the dashboard closed")


def check_applications(mic):
    chat, music = [shutil.copy(shutil.which("pacat"), Path.home() / name) for name in ("Chat", "Music")]
    settings = dict(target="display:0", width=640, height=360, fps=30, replay_enabled=True,
                    encoder="software", desktop_audio="clipp:apps", microphone=mic,
                    preferences=dict(separate_tracks="per_application", game_volume=100,
                                     applications=[dict(executable=str(chat), volume=50),
                                                   dict(executable=str(music), volume=100)]))
    previous = set(library.rglob("Clip-*.mp4"))
    with tone("test", CHAT_TONES[0], chat):
        with tone("test", MUSIC_TONE, music):
            def discovered():
                sources = command("sources")
                return {str(chat), str(music)} <= {a["id"] for a in sources["audio_applications"]}
            wait_for(discovered, "Application picker missed a playback stream")
            command("configure", settings=settings)
            time.sleep(2)
        # A second stream from the same app plays only short notifications.
        for _ in range(3):
            time.sleep(0.32)
            with tone("test", CHAT_TONES[1], chat):
                time.sleep(0.18)
        with tone("test", MUSIC_TONE, music):
            time.sleep(2)
            command("save", seconds=8)
            command("configure", settings={**settings, "replay_enabled": False})
    video = media("Clip-*.mp4", previous)
    check_app_tracks(video, probe(video), mic, True)
    target = Path.home() / "trim.mp4"
    command("render", edit=dict(id=video.stem, start_us=250000, end_us=4750000, audio="all",
                                 quality="balanced", limit_mb=4, output=dict(export=dict(path=str(target)))))
    wait_for(target.exists, "Missing multitrack trim")
    check_app_tracks(target, probe(target), mic, False)


def exercise():
    app = sp.Popen([engine, "--background"] if engine_only else [dashboard, "--software-rendering"])
    try:
        wait_for(lambda: (runtime / "engine-v1.sock").is_socket(), "Engine did not start")
        assert Path(command("status")["capture"]["library_folder"]) == library
        if os.environ.get("CLIPP_TEST_PULSE_CONFIG"):
            check_applications("")
            return
        if not engine_only:
            wait_for(lambda: (runtime / "dashboard.sock").is_socket(), "Dashboard did not start")
            sp.run([dashboard], check=True, timeout=15)
            assert app.poll() is None
        check_monitor_order()
        settings = dict(target="display:0", width=640, height=360, fps=30,
                        replay_enabled=True, encoder="software", desktop_audio="default",
                        microphone="mic", preferences={"separate_tracks": True})
        check_monitor_rejected(command, settings)
        command("configure", settings=settings)
        settings["target"] = command("status")["settings"]["target"]
        assert settings["target"].startswith("display:x11:")

        def replay():
            status = command("status")
            if not status["capture"]["active"]:
                raise RuntimeError(f"Capture was stopped. {status['last_event']}")
            return status["capture"]["buffered_seconds"] >= 2

        wait_for(replay, "No replay")
        command("save", seconds=2)
        command("start_session")
        assert "Stop the current session" in reject_switch(settings, target="display:99")
        if not engine_only:
            with socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM) as sender:
                sender.sendto(b"quit", str(runtime / "dashboard.sock"))
            assert app.wait(timeout=10) == 0
            print("Dashboard activation and exit passed")
            check_quick_preview(media("Clip-*.mp4"))
        assert command("status")["capture"]["recording"]
        time.sleep(1)
        command("bookmark")
        time.sleep(2)
        command("stop_session")
        check_disconnect(command, settings, wait_for)
        for kind in ("Clip", "Session"):
            video = media(f"{kind}-*.mp4")
            streams = probe(video)
            assert [s["codec_name"] for s in streams] == ["h264", "aac", "aac", "aac"], streams
            duration = float(streams[0]["duration"])
            assert duration > 0.9
            assert (streams[0]["width"], streams[0]["height"]) == (640, 360)
            if kind == "Session":
                marks = json.loads(video.with_suffix(".bookmarks.json").read_text())["timestamps_ms"]
                assert isinstance(marks, list) and len(marks) == 1, marks
                assert type(marks[0]) is int and 0 < marks[0] < duration * 1000, (marks, duration)
            check_tracks(video)

        # A single live input still exports all three tracks. Exercise the
        # fragmented MP4 encoder too when this FFmpeg build supports it.
        encoders = sp.check_output(["ffmpeg", "-hide_banner", "-encoders"], text=True)
        for off in ("desktop_audio", "microphone"):
            single = {**settings, off: ""}
            if off == "microphone" and "libx265" in encoders:
                single.update(encoding={"format": "hevc", "performance": True}, fps=24)
            command("configure", settings=single)
            wait_for(replay, "Single input stalled")
            previous = set(library.rglob("Clip-*.mp4"))
            command("save", seconds=2)
            check_tracks(media("Clip-*.mp4", previous), off)
        command("configure", settings=settings)
        check_source_switches(settings)

        with sp.Popen(["xmessage", "-borderwidth", "0", "-geometry", "480x320+400+240",
                       "-title", "Fixture", "Synthetic"]) as window:
            try:
                settings.update(target=wait_for(lambda: offered_window("Fixture"), "Missing X11 window"),
                                desktop_audio="", microphone="", replay_enabled=False)
                ticket = settings["target"].removeprefix("window:")
                command("configure", settings={**settings, "target": f"window:0{ticket}"})
                assert json.loads((library / "settings.json").read_text())["target"] == settings["target"]
                command("screenshot")
                screenshot = media("Screenshot-*.png")
                image = probe(screenshot)[0]
                assert (image["width"], image["height"]) == (480, 320), image
                check_window_cursor(settings, cursor_pixels(screenshot))

                # Exercise the lowest supported rate on a small raw input.
                # Waiting to probe several frames used to time out here.
                settings.update(replay_enabled=True, fps=1)
                command("configure", settings=settings)
                wait_for(replay, "No window replay")
                pid = command("status")["capture"]["encoder_pid"]
                for invalid in ("window:+", f"window:0{2**64}"):
                    error = reject_switch(settings, target=invalid)
                    assert "Choose a display, game or window" in error, error
                command("configure", settings={**settings, "target": f"window:+{ticket}"})
                status = command("status")
                assert status["settings"]["target"] == settings["target"]
                assert status["capture"]["encoder_pid"] == pid
                # XComposite leaves the old pixmap readable after a resize.
                # A stale image must never turn into a frozen recording.
                xid = sp.check_output(["xdotool", "search", "--name", "^Fixture$"], text=True).strip()
                sp.run(["xdotool", "windowsize", xid, "560", "360"], check=True)
                wait_for(lambda: not command("status")["capture"]["active"], "Stale window recording")
                after_loss = command("status")
                assert "Window size changed" in after_loss["last_event"]
                assert not after_loss["settings"]["replay_enabled"]
                assert not json.loads((library / "settings.json").read_text())["replay_enabled"]
            finally:
                window.terminate()
        assert all(t["id"] != settings["target"] for t in command("sources")["targets"])
        print("Replay, session, bookmark, audio tracks and XComposite passed")
        check_game_presets()
        check_applications("mic")
    finally:
        endpoint = runtime / "engine-v1.sock"
        if endpoint.is_socket():
            # Hold an incomplete frame open through shutdown. The recorder must
            # still acknowledge Quit and release the endpoint promptly.
            with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as slow:
                slow.connect(str(endpoint))
                slow.sendall(b"\x08")
                reply = command("quit")
                assert reply["accepted"]
                wait_for(lambda: not endpoint.exists(), "Stale recorder socket", timeout=2)
            # The command server releases its socket before the recorder finishes
            # draining media. A second launch exits successfully while this lock is held.
            def released(path):
                with path.open() as lock:
                    try:
                        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
                        return True
                    except BlockingIOError:
                        return False
            wait_for(lambda: released(runtime / "engine-v1.lock"), "Engine did not release IPC")
            wait_for(lambda: released(library / "engine.lock"), "Engine did not release the library")
            if engine_only:
                assert app.wait(timeout=10) == 0
        if app.poll() is None:
            app.terminate()
            app.wait(timeout=10)


if config := os.environ.get("CLIPP_TEST_PULSE_CONFIG"):
    assert engine_only
    pulse = Path(os.environ["XDG_RUNTIME_DIR"]) / "pulse"
    os.environ.update(PULSE_RUNTIME_PATH=str(pulse), PULSE_SERVER=f"unix:{pulse}/native")
    with sp.Popen(["pipewire"]) as core:
        try:
            wait_for(lambda: (pulse.parent / "pipewire-0").is_socket(), "No private PipeWire server")
            with sp.Popen(["wireplumber"]) as policy, sp.Popen(["pipewire", "-c", config]) as server:
                try:
                    wait_for(lambda: (pulse / "native").is_socket(), "No private PipeWire-Pulse server")
                    sp.run(["pactl", "load-module", "module-null-sink", "sink_name=test"], check=True)
                    with tone("test", 400):
                        exercise()
                finally:
                    server.terminate()
                    policy.terminate()
        finally:
            core.terminate()
    sys.exit(0)

audio = ["pulseaudio", "--daemonize=no", "--use-pid-file=no", "--exit-idle-time=-1",
         "--log-level=error", "-n", "-L", "module-native-protocol-unix",
         "-L", "module-null-sink sink_name=test rate=48000",
         "-L", "module-null-sink sink_name=voice rate=48000",
         "-L", "module-remap-source master=voice.monitor source_name=mic"]
with sp.Popen(audio) as server:
    try:
        wait_for(lambda: (Path(os.environ["PULSE_RUNTIME_PATH"]) / "native").is_socket(),
                 "Private audio server did not start")
        with private_audio():
            exercise()
    finally:
        server.terminate()

check_missing_display_at_startup()
check_window_tickets()
check_desktop_change()
