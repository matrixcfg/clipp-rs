"""Run a packaged Mac build in a temporary home. No screen or mic input."""
import json
import os
from pathlib import Path
import secrets
import shutil
import socket
import subprocess as sp
import sys
import tempfile
import time


def wait(check, reason, seconds=30):
    end = time.monotonic() + seconds
    while time.monotonic() < end:
        if result := check():
            return result
        time.sleep(0.15)
    raise RuntimeError(reason)


def prepare(home, library, ffmpeg):
    # A missing display, two interrupted saves sharing the same run and
    # one unverified screenshot left by an interrupted one-shot job.
    run = library / "spool/runs/1-2-3"
    run.mkdir(parents=True)
    (library / "media").mkdir()
    (library / "media/Screenshot-1-2-6.capture").write_bytes(b"unfinished")
    missing = "display:mac:" + "0" * 32
    (library / "settings.json").write_text(json.dumps({
        "replay_enabled": True, "target": missing, "microphone": "", "desktop_audio": "",
    }))
    sp.run([ffmpeg, "-nostdin", "-v", "error", "-f", "lavfi", "-i",
            "testsrc2=size=480x270:rate=24:duration=4", "-f", "lavfi", "-i",
            "sine=frequency=440:sample_rate=48000:duration=4", "-c:v", "libx264",
            "-preset", "ultrafast", "-g", "24", "-sc_threshold", "0", "-bf", "0",
            "-c:a", "aac", "-f", "hls", "-hls_time", "1", "-hls_list_size", "0",
            "-hls_segment_filename", "p%09d.ts", "index.m3u8"],
           cwd=run, timeout=30, check=True)
    for name, start, end in [("Session-1-2-4", 0, None), ("Clip-1-2-5", 1, 3.0)]:
        job = library / "spool/jobs" / name
        job.mkdir(parents=True)
        (job / "intent.json").write_text(json.dumps({
            "run": run.name, "start": start, "end": end,
            "game": "Synthetic Game", "timestamps_ms": [1000] if not start else [],
        }))
    exe = home / "Synthetic Game.app/Contents/MacOS/Fixture"
    exe.parent.mkdir(parents=True)
    exe.touch(mode=0o755)
    return missing, str(exe)


def test_recorder(bin_dir, home):
    # Find the native Rust test executable through Cargo. Give it the exact
    # packaged media binaries even on a fresh signing runner.
    output = sp.check_output(["cargo", "test", "--locked", "-p", "clipp-engine",
                              "--no-run", "--message-format=json"], text=True)
    records = (json.loads(line) for line in output.splitlines())
    binary, = [r["executable"] for r in records if r["reason"] == "compiler-artifact"
               and r["target"]["name"] == "clipp-engine" and r["profile"]["test"]
               and r.get("executable")]
    target = home / "target"
    target.mkdir()
    (target / "media").symlink_to(bin_dir, target_is_directory=True)
    return shutil.copy(binary, target / "fixture-engine")


def measure_background_recording(recorder, encoder):
    # Leave the recorder completely alone during the sample. Measure CPU
    # time across the interval, excluding startup and earlier library work.
    def usage():
        rows = sp.check_output(
            ["/bin/ps", "-p", f"{recorder},{encoder}", "-o", "pid=", "-o", "time=", "-o", "rss="],
            env=dict(os.environ, LC_ALL="C"), text=True, timeout=5)
        counters = {}
        for line in rows.splitlines():
            pid, cpu, rss = line.split()
            seconds = 0.0
            for value in cpu.split(":"):
                seconds = 60 * seconds + float(value)
            counters[int(pid)] = (seconds, int(rss) / 1024)
        return counters

    before = usage()
    start = time.monotonic()
    time.sleep(5)
    after = usage()
    elapsed = time.monotonic() - start
    print(f"Generated 640x360 at 24 fps, software H.264, no audio, {elapsed:.1f}s without IPC")
    for pid, role in [(recorder, "Rust test recorder"), (encoder, "Packaged FFmpeg")]:
        cpu = (after[pid][0] - before[pid][0]) / elapsed
        print(f"{role} used {cpu:.1%} of one CPU core and ended at {after[pid][1]:.1f} MiB RSS")


def exercise(bin_dir, home):
    scope = "recording-test-" + secrets.token_hex(8)
    env = dict(os.environ, HOME=str(home), CLIPP_SCOPE=scope)
    library = home / "Library/Application Support/clipp-rs-tests" / scope
    runtime = Path(f"/tmp/clipp-rs-{os.getuid()}-{scope}")
    engine = bin_dir / "clipp-engine"
    dashboard = bin_dir / "clipp-dashboard"

    def command(op, **payload):
        result = sp.run([engine, "--command", json.dumps(dict(op=op, **payload))],
                        env=env, capture_output=True, text=True, timeout=65)
        response = json.loads(result.stdout)
        if "Err" in response:
            raise RuntimeError(response["Err"])
        return response["Ok"]

    def ready():
        if app.poll() is not None:
            raise RuntimeError(f"Dashboard exited early ({app.returncode})")
        if (runtime / "dashboard.sock").is_socket() and (runtime / "engine-v1.sock").is_socket():
            return command("status")

    def finished(token):
        status = command("status")
        assert status["pid"] == pid
        render = status["render"]
        assert render["token"] == token, render
        state = render["state"]
        if isinstance(state, dict) and "failed" in state:
            raise RuntimeError(state["failed"])
        return state if state == "exported" or "saved" in state else None

    app = recorder = None
    runtime.mkdir(mode=0o700)
    try:
        missing, game = prepare(home, library, bin_dir / "ffmpeg")
        app = sp.Popen([dashboard, "--software-rendering"], env=env)
        status = wait(ready, "Dashboard or recorder did not start", 60)
        pid = status["pid"]
        assert Path(status["capture"]["library_folder"]).samefile(library)
        assert not status["update"]["can_install"] and "start_at_login" not in status["capture"]
        assert not status["capture"]["active"] and not status["settings"]["replay_enabled"]
        assert status["settings"]["target"] == missing
        # A passive refresh must list public choices without raising a
        # consent prompt. Never log the host's window or device names.
        choices = command("sources")
        targets = {entry["id"] for entry in choices["targets"]}
        assert "game:auto" in targets
        assert any(t.startswith("display:mac:") and len(t) == 44 for t in targets)
        assert {"", "default"} <= {entry["id"] for entry in choices["microphones"]}
        assert {"", "default", "clipp:apps"} == {entry["id"] for entry in choices["desktop_audio"]}
        # Simulate another client changing the target between the dashboard
        # reading Status and the recorder receiving a queued action.
        for op in ("screenshot", "start_session", "configure"):
            args = {"settings": {"target": "window:0"}} if op == "configure" else {}
            try:
                command(op, expected_target="window:45", **args)
            except RuntimeError as error:
                assert "capture source changed" in str(error), error
            else:
                raise AssertionError(f"{op} accepted a stale window")
        assert command("status")["settings"]["target"] == missing
        assert not (library / "media/Screenshot-1-2-6.capture").exists()
        new_source = dict(target="window:987654321", desktop_audio="clipp:apps",
                          microphone="missing-device", preferences={"talk_key": 0xA3})
        for op, payload in [("screenshot", {}), ("start_session", {}),
                            ("configure", {"settings": new_source})]:
            try:
                command(op, expected_target=missing, **payload)
            except RuntimeError as error:
                assert "disconnected" in str(error) or "window list" in str(error), error
            else:
                raise AssertionError(f"{op} accepted a missing source")
        assert not command("status")["capture"]["active"]
        assert command("status")["settings"]["target"] == "window:0"
        persisted = json.loads((library / "settings.json").read_text())
        assert persisted["target"] == "window:0" and not persisted["replay_enabled"]
        assert persisted["desktop_audio"] == "clipp:apps"
        assert persisted["microphone"] == "missing-device"
        assert persisted["preferences"]["talk_key"] == 0xA3
        for op in ("start_session", "screenshot"):
            try:
                command(op, expected_target="window:0")
            except RuntimeError as error:
                assert "selected window" in str(error), error
            else:
                raise AssertionError(f"{op} reopened a previous source after a failed switch")
        # Normalize the requested ticket only. The observed target must match exactly.
        unarmed = {"target": "window:+00", "microphone": "", "desktop_audio": ""}
        try:
            command("configure", expected_target="window:+00", settings=unarmed)
        except RuntimeError as error:
            assert "capture source changed" in str(error), error
        else:
            raise AssertionError("Configure accepted a different spelling of the observed target")
        command("configure", expected_target="window:0", settings=unarmed)
        saved = command("status")["settings"]
        assert saved["target"] == "window:0" and not saved["replay_enabled"]
        assert json.loads((library / "settings.json").read_text())["target"] == "window:0"
        print("Missing sources stay paused, including after a saved Replay restart")

        # A second launch activates the same dashboard and cannot create
        # another recorder. The engine is also the only owner of the library.
        sp.run([dashboard], env=env, timeout=15, check=True)
        sp.run([engine, "--background"], env=env, timeout=15, check=True)
        assert command("status")["pid"] == pid
        command("register_game", path=game, name="Synthetic Game")
        command("save_game_preset", preset=dict(executable=game, name="Synthetic Game",
                                                mode="off", fps=24, encoder="videotoolbox"))
        assert command("status")["game_presets"][0]["executable"] == game

        def recovered():
            clips = command("list", trashed=False, offset=0, limit=8)
            return {clip["kind"]: clip for clip in clips} if len(clips) == 2 else None

        clips = wait(recovered, "Lost the requested replay or interrupted session")
        assert set(clips) == {"clip", "session"}
        session = command("detail", id=clips["session"]["id"])
        assert session["bookmarks_ms"] == [1000], session
        assert 1700 <= clips["clip"]["duration_ms"] <= 2300
        assert session["duration_ms"] >= 3700
        print("Recovered the bookmarked session and a separate replay from one run")

        edit = dict(id=session["id"], start_us=500000, end_us=2500000, audio=0,
                    quality="balanced", limit_mb=None, output={"library": {"title": "Short clip"}})
        saved = command("render", edit=edit)
        short = wait(lambda: finished(saved["token"]), "Library edit did not finish")
        assert command("detail", id=short["saved"])["bookmarks_ms"] == [500]
        export = home / "Synthetic export.mp4"
        edit["output"] = {"export": {"path": str(export)}}
        edit["audio"] = None
        export_job = command("render", edit=edit)
        with socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM) as control:
            control.sendto(b"quit", str(runtime / "dashboard.sock"))
        assert app.wait(timeout=15) == 0
        # A closed datagram socket leaves its path behind. Only accept the
        # new dashboard's own bind as evidence it has started listening.
        (runtime / "dashboard.sock").unlink(missing_ok=True)
        wait(lambda: finished(export_job["token"]), "Export failed after dashboard close")
        info = json.loads(sp.check_output([bin_dir / "ffprobe", "-v", "error", "-of", "json",
                                           "-show_streams", "-show_format", export], timeout=15))
        assert [s["codec_name"] for s in info["streams"]] == ["h264"]
        assert abs(float(info["format"]["duration"]) - 2) < 0.15
        app = sp.Popen([dashboard, "--software-rendering"], env=env)
        wait(ready, "Dashboard did not reconnect")
        assert command("status")["pid"] == pid
        command("quit")
        assert app.wait(timeout=20) == 0
        wait(lambda: not (runtime / "engine-v1.sock").exists(), "Engine socket still active")
        print("Dashboard exit, edit, silent MP4 export, reconnection and orderly quit passed")

        # A fresh recorder must not reacquire the retired source from disk.
        app = sp.Popen([engine, "--background"], env=env)
        wait(lambda: (runtime / "engine-v1.sock").is_socket(), "Recorder did not restart")
        restarted = command("status")
        assert restarted["pid"] == app.pid and app.pid != pid
        assert restarted["settings"]["target"] == "window:0"
        assert not restarted["settings"]["replay_enabled"] and not restarted["capture"]["active"]
        assert restarted["game_presets"][0]["executable"] == game
        assert command("detail", id=session["id"])["bookmarks_ms"] == [1000]
        assert command("detail", id=short["saved"])["bookmarks_ms"] == [500]
        command("quit")
        assert app.wait(timeout=20) == 0
        print("Recorder restart kept the paused window target, game preset and both bookmark lists")

        # Only the Rust test executable recognizes this entry point. Check
        # its PID before starting capture so a production recorder can never
        # interpret this test as a request to record an actual display.
        binary = test_recorder(bin_dir, home)
        recorder = sp.Popen([binary, "--ignored", "--exact",
                             "capture::macos::record_generated_frames"], env=env)
        wait(lambda: (runtime / "engine-v1.sock").is_socket(), "Test engine did not start")
        assert command("status")["pid"] == recorder.pid
        (runtime / "dashboard.sock").unlink(missing_ok=True)
        app = sp.Popen([dashboard, "--software-rendering"], env=env)
        assert wait(ready, "Dashboard did not join the test recorder")["pid"] == recorder.pid
        # The all-zero UUID was rejected by the packaged engine above.
        # Only the test binary maps it to a generated two-tone surface.
        source = missing
        settings = dict(target=source, width=640, height=360, fps=24, encoder="software",
                        replay_enabled=True, desktop_audio="", microphone="")
        command("configure", expected_target="window:0", settings=settings)

        def buffered():
            current = command("status")
            assert current["pid"] == recorder.pid
            assert current["capture"]["active"], current["last_event"]
            return current["capture"]["buffered_seconds"]

        wait(lambda: buffered() >= 2, "Replay never became ready")
        command("save", seconds=2)
        command("start_session", expected_target=source)
        with socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM) as control:
            control.sendto(b"quit", str(runtime / "dashboard.sock"))
        assert app.wait(timeout=15) == 0
        baseline = buffered()
        wait(lambda: buffered() > baseline, "No new frames after closing the dashboard")
        recording = command("status")["capture"]
        assert recording["recording"] and recording["encoder"] == "software"
        command("bookmark")
        measure_background_recording(recorder.pid, recording["encoder_pid"])
        assert buffered() >= baseline + 4, "Recording stalled without a dashboard"
        command("stop_session")
        settings["replay_enabled"] = False
        command("configure", expected_target=source, settings=settings)
        command("quit")
        assert recorder.wait(timeout=30) == 0
        print("Replay advanced after the dashboard exited and the independent recorder drained")

        # Also cover a replacement dashboard scheduled after its parent
        # has already exited. The old PID must not delay the new recorder.
        app = sp.Popen([dashboard, "--after-update", str(recorder.pid),
                        "--software-rendering"], env=env)
        assert wait(ready, "Library did not reopen")["pid"] != recorder.pid
        saved_ids = {session["id"], short["saved"], clips["clip"]["id"]}
        rows = command("list", trashed=False, offset=0, limit=8)
        created = {row["kind"]: row for row in rows if row["id"] not in saved_ids}
        assert set(created) == {"clip", "session"}, created
        assert created["clip"]["duration_ms"] >= 1000
        recorded = command("detail", id=created["session"]["id"])
        assert recorded["duration_ms"] >= 2500
        mark, = recorded["bookmarks_ms"]
        assert 0 < mark < recorded["duration_ms"]
        command("quit")
        assert app.wait(timeout=20) == 0
        wait(lambda: not (runtime / "engine-v1.sock").exists(), "Updated recorder still active")
        print("Packaged engine reopened the generated replay and bookmarked recording")
    finally:
        if (runtime / "engine-v1.sock").is_socket():
            try:
                command("quit")
            except (RuntimeError, ValueError, sp.SubprocessError):
                pass
        if app is not None and app.poll() is None:
            app.terminate()
            app.wait(timeout=10)
        if recorder and recorder.poll() is None:
            recorder.terminate()
            recorder.wait(timeout=10)
        for name in ("engine-v1.lock", "dashboard.lock", "dashboard.sock"):
            (runtime / name).unlink(missing_ok=True)
        if not (runtime / "engine-v1.sock").exists():
            runtime.rmdir()


if __name__ == "__main__":
    if sys.platform != "darwin" or not __debug__:
        sys.exit("Run this test with python3 on a disposable Mac desktop")
    with tempfile.TemporaryDirectory() as temp:
        exercise(Path("target/macos/clipp-rs.app/Contents/MacOS").resolve(), Path(temp).resolve())
