"""Drive the actual recorder and a private PipeWire graph without a compositor."""

if not __debug__:
    raise SystemExit("Linux QA requires assertions. Disable PYTHONOPTIMIZE and run without -O.")

from contextlib import contextmanager, ExitStack
import json
import os
from pathlib import Path
import subprocess as sp
import sys
import tempfile
import time

from gi.repository import GLib
from screencast import DISPLAY, EMBEDDED, HIDDEN, METADATA, WINDOW, ScreenCast

runtime = Path(os.environ["XDG_RUNTIME_DIR"])
if (os.environ.get("CLIPP_SCOPE") != "linux-smoke" or runtime != Path.home() / "run"
        or os.environ.get("PIPEWIRE_RUNTIME_DIR") != str(runtime)
        or os.environ.get("WAYLAND_DISPLAY") != "wayland-test" or "DISPLAY" in os.environ):
    sys.exit("Use scripts/test-wayland.sh to isolate the test session")
engine = Path(sys.argv[1]).resolve() / "clipp-engine"
library = Path(os.environ["XDG_DATA_HOME"]) / "clipp-rs-tests/linux-smoke"


def wait_for(check, reason, timeout=12):
    # Process portal methods and signals even while waiting for an IPC reply.
    context = GLib.MainContext.default()
    end = time.monotonic() + timeout
    while time.monotonic() < end:
        while context.pending():
            context.iteration(False)
        if result := check():
            return result
        time.sleep(0.01)
    raise RuntimeError(reason)


@contextmanager
def process(*args, env=None):
    child = sp.Popen(args, env=env)
    try:
        yield child
    finally:
        child.terminate()
        try:
            child.wait(timeout=4)
        except sp.TimeoutExpired:
            child.kill()
            child.wait()


def check_live_replay_length(portal):
    session = portal.session
    status = command("status")
    pid = status["capture"]["encoder_pid"]
    settings = status["settings"]

    def resize(seconds, alternate=0):
        shortcut = {"alternate_key": "Ctrl+F10", "alternate_seconds": alternate} if alternate else {}
        command("configure", settings={**settings, "replay_seconds": seconds, "preferences": shortcut})
        capture = command("status")["capture"]
        assert capture["encoder_pid"] == pid and portal.session is session
        return capture["buffered_seconds"]

    command("start_session")
    frame = command("status")["capture"]["frames"]
    assert resize(1) == 1
    resize(1, alternate=4)
    wait_for(lambda: command("status")["capture"]["buffered_seconds"] == 4, "Replay did not grow")
    wait_for(lambda: command("status")["capture"]["frames"] >= frame + 100, "Session stalled")
    assert "exceeds" in command("save", seconds=5, expect_error=True)
    before = set(library.rglob("Clip-*.mp4"))
    command("save", seconds=2)
    wait_for(lambda: set(library.rglob("Clip-*.mp4")) - before, "Missing shared-buffer replay")
    assert resize(3) == 3
    before = set(library.rglob("Clip-*.mp4"))
    command("save", seconds=3)
    assert resize(1) == 1
    assert command("status")["capture"]["recording"]
    command("stop_session")
    resize(10)
    clip = wait_for(lambda: next((p for p in library.rglob("Clip-*.mp4") if p not in before), None),
                    "Missing resized replay")
    recording = wait_for(lambda: next(library.rglob("Session-*.mp4"), None), "Missing session")
    for path in [clip, recording]:
        duration = sp.check_output(["ffprobe", "-v", "error", "-show_entries", "format=duration",
                                    "-of", "csv=p=0", path], timeout=5)
        assert float(duration) > 1.9, (path, duration)
    print("Replay lengths changed without replacing the portal, encoder or pinned footage")


def command(op, expect_error=False, **data):
    with tempfile.TemporaryFile() as output:
        with sp.Popen([engine, "--command", json.dumps(dict(op=op, **data))], stdout=output) as client:
            try:
                wait_for(lambda: client.poll() is not None, f"Timed out waiting for {op}")
            finally:
                if client.poll() is None:
                    client.kill()
        output.seek(0)
        response = json.load(output)
    key = "Err" if expect_error else "Ok"
    assert key in response, (op, response)
    return response[key]


def check_cursor_modes(portal):
    # Cancel at Start so we can inspect SelectSources without opening a stream.
    portal.cancel = True
    for modes, show, expected in [
        (EMBEDDED | METADATA, False, METADATA),
        (HIDDEN | METADATA, False, HIDDEN),
        (EMBEDDED, False, None),
        (HIDDEN, True, HIDDEN),
        (EMBEDDED | HIDDEN, True, EMBEDDED),
    ]:
        portal.cursor_modes = modes
        portal.selection = None
        settings = dict(target="portal:window", desktop_audio="", replay_enabled=True,
                        recording_options={"capture_cursor": show})
        error = command("configure", settings=settings, expect_error=True)
        if expected is None:
            assert "hide the cursor" in error and portal.selection is None, error
        else:
            assert "cancelled" in error.lower(), error
            assert portal.selection["cursor_mode"] == expected, (modes, show, portal.selection)
        stopped(portal)
    portal.cancel = False
    print("Cursor requests respect the modes advertised by the desktop")


def video_node(name, env):
    for obj in json.loads(sp.check_output(["pw-dump"], timeout=4, env=env)):
        if obj["type"] == "PipeWire:Interface:Node":
            props = obj["info"]["props"]
            if props.get("node.name") == name:
                return obj["id"], props["object.serial"]


def start(target="portal:window", reject=False, fps=30):
    settings = dict(target=target, width=640, height=360, fps=fps, desktop_audio="",
                    microphone="", encoder="software", replay_enabled=True)
    return command("configure", settings=settings, expect_error=reject)


def stopped(portal):
    wait_for(lambda: not command("status")["capture"]["active"], "Recording survived source loss")
    wait_for(lambda: portal.session.released, "Recorder did not release its ScreenCast session")


@contextmanager
def recorder():
    with process(engine, "--background") as child:
        socket = runtime / "clipp-rs-linux-smoke/engine-v1.sock"
        wait_for(socket.is_socket, "Engine did not start")
        status = command("status")
        assert status["pid"] == child.pid and Path(status["capture"]["library_folder"]) == library
        yield status
        command("quit")
        assert child.wait(timeout=6) == 0


def check_rejections(portal):
    check_cursor_modes(portal)
    for kind, cancel, revoke, reason in [
        (WINDOW, True, False, "cancelled"),
        (DISPLAY, False, False, "different source"),
        (None, False, False, "window-only"),
        (WINDOW, False, True, "stopped sharing"),
    ]:
        portal.kind, portal.cancel, portal.revoke = kind, cancel, revoke
        error = start(reject=True)
        assert reason in error.lower(), error
        stopped(portal)
        assert portal.opened == 0
    portal.revoke = False
    # A stale serial must not select the only available video source.
    portal.stale_serial = True
    start(reject=True)
    stopped(portal)
    assert portal.opened == 1
    assert portal.video.poll() is None, "Stale grant had no live source to reject"
    portal.stale_serial = False
    print("Cancelled, mismatched, unconfirmed, revoked and stale sources rejected")


def check_cancelled_restart(portal):
    start()
    before = portal.requests
    portal.cancel = True
    error = start(fps=25, reject=True)
    assert "cancelled" in error.lower(), error
    stopped(portal)
    assert portal.requests == before + 1, f"Changing FPS opened {portal.requests - before} dialogs"
    settings = command("status")["settings"]
    assert not settings["replay_enabled"] and settings["fps"] == 30
    assert not json.loads((library / "settings.json").read_text())["replay_enabled"]
    portal.cancel = False
    start()
    print("Cancelling a video change stops replay after one dialog")


def check_cancelled_startup(portal):
    before = portal.requests
    portal.cancel = True
    with recorder() as status:
        assert "cancelled" in status["last_event"].lower(), status["last_event"]
        stopped(portal)
        assert not status["settings"]["replay_enabled"]
    portal.cancel = False
    with recorder() as status:
        assert not status["settings"]["replay_enabled"] and not status["capture"]["active"]
        assert portal.requests == before + 1
    print("Normal quit preserves replay, cancelling at startup keeps it off on the next launch")


def check_selection(portal):
    portal.kind = DISPLAY
    previous = None
    for _ in range(2):
        start("display:0")
        assert portal.selection["types"] == DISPLAY
        assert portal.selection.get("restore_token") == previous
        previous = portal.token
        assert command("status")["capture"]["remembered_display"]
        portal.session.Closed({})
        stopped(portal)

    check_forget_during_screenshot(portal, previous)
    start("display:0")
    assert "restore_token" not in portal.selection
    previous = portal.token
    portal.session.Closed({})
    stopped(portal)

    portal.kind = WINDOW
    start()
    assert portal.selection["types"] == WINDOW and not portal.selection["multiple"]
    assert "persist_mode" not in portal.selection and "restore_token" not in portal.selection
    assert (library / "display-token").read_text() == previous
    command("forget_display")
    assert not command("status")["capture"]["remembered_display"]
    session = portal.session
    images = set(screenshots())
    command("screenshot")
    check_image(images)
    assert portal.session is session and not session.released
    wait_for(lambda: command("status")["capture"]["buffered_seconds"] >= 2, "No window replay")
    command("save", seconds=2)
    clip = wait_for(lambda: next(library.rglob("Clip-*.mp4"), None), "Missing replay")
    probe = sp.check_output(["ffprobe", "-v", "error", "-show_streams", "-of", "json", clip], timeout=10)
    stream = json.loads(probe)["streams"][0]
    assert (stream["width"], stream["height"]) == (640, 360) and float(stream["duration"]) > 0.9
    check_live_replay_length(portal)
    assert portal.video.poll() is None, "Window source exited before disconnect"
    portal.video.terminate()
    stopped(portal)
    print("Display restore, window selection, replay and PipeWire disconnect passed")


def screenshots():
    return library.rglob("Screenshot-*.png")


def check_image(before):
    image = wait_for(lambda: next((p for p in screenshots() if p not in before), None), "Missing screenshot")
    probe = sp.check_output(["ffprobe", "-v", "error", "-show_streams", "-of", "json", image], timeout=5)
    stream = json.loads(probe)["streams"][0]
    assert (stream["codec_name"], stream["width"], stream["height"]) == ("png", 640, 360)


def check_forget_during_screenshot(portal, token):
    portal.defer_start = True
    images = set(screenshots())
    command("screenshot")
    reply = wait_for(lambda: portal.pending, "The screenshot did not request sharing")
    assert portal.selection["restore_token"] == token
    command("forget_display")
    assert not (library / "display-token").exists()
    portal.defer_start = False
    portal.pending = None
    reply()
    check_image(images)
    stopped(portal)
    assert not command("status")["capture"]["remembered_display"], "Late grant restored the display"
    print("A pending screenshot cannot reinstate a forgotten display")


with ExitStack() as stack:
    stack.enter_context(process("pipewire"))
    wait_for(lambda: (runtime / "pipewire-0").is_socket(), "Private PipeWire server did not start")
    # The policy profile links virtual nodes without enumerating hardware.
    policy = stack.enter_context(process("wireplumber", "--profile=policy"))
    source = stack.enter_context(ExitStack())
    # These tools only need the private PipeWire socket. A synchronous D-Bus
    # query back to the portal during Start would wait on the caller itself.
    video_env = os.environ.copy()
    video_env.pop("DBUS_SESSION_BUS_ADDRESS", None)

    def video_source(request):
        # Older pipewiresink exits when the last consumer disconnects. Give each
        # grant its own node, even if the previous one is still disappearing.
        source.close()
        name = f"fixture-video-{request}"
        video = source.enter_context(process(
            "gst-launch-1.0", "-q", "videotestsrc", "is-live=true", "pattern=ball", "!",
            "video/x-raw,format=BGRx,width=640,height=360,framerate=30/1", "!",
            "pipewiresink", "mode=provide", f"stream-properties=props,node.name={name},media.class=Video/Source",
            env=video_env,
        ))
        node, serial = wait_for(lambda: video_node(name, video_env), "Missing synthetic PipeWire video source")
        assert policy.poll() is None, "WirePlumber needs the policy profile"
        return video, node, serial

    portal = ScreenCast(runtime, video_source)
    with recorder():
        check_rejections(portal)
        check_cancelled_restart(portal)
    check_cancelled_startup(portal)
    with recorder():
        check_selection(portal)
