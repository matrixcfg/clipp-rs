"""Synthetic inputs and track checks for the isolated Linux smoke test."""

from array import array
from cmath import exp
from contextlib import contextmanager
from math import sin, tau
import json
import os
from pathlib import Path
import subprocess as sp
import tempfile


# A short packet or a restart can cut a tone mid-cycle in a 50 ms block.
# Keep the test tones at least 700 Hz apart, including the 400 Hz output
# and 1200 Hz microphone, so those edges don't register as another source.
CHAT_TONES = (1900, 2600)
MUSIC_TONE = 3300


@contextmanager
def tone(sink, frequency, executable="pacat"):
    # A finite file bounds playback even if the test runner exits unexpectedly.
    second = array("h", (int(4000 * sin(tau * frequency * i / 48000)) for i in range(48000)))
    with tempfile.TemporaryFile() as samples:
        for _ in range(120):
            samples.write(second)
        samples.seek(0)
        with sp.Popen(["pacat", "--playback", "--raw", "--rate=48000", "--channels=1",
                       "--format=s16le", "--latency-msec=50", "--device", sink],
                      executable=executable, stdin=samples) as player:
            try:
                yield
            finally:
                player.terminate()


@contextmanager
def private_audio():
    socket = Path.home() / "pulse/native"
    if os.environ.get("PULSE_SERVER") != f"unix:{socket}" or not socket.is_socket():
        raise RuntimeError("Expected a private PulseAudio server")
    sp.run(["pactl", "set-default-sink", "test"], check=True)
    with tone("test", 400), tone("voice", 1200):
        yield


def check_monitor_rejected(command, settings):
    sp.run(["pactl", "set-default-source", "test.monitor"], check=True)
    try:
        assert sp.check_output(["pactl", "get-default-source"], text=True).strip() == "test.monitor"
        for source in ("default", "test.monitor"):
            try:
                command("configure", settings=dict(settings, desktop_audio="", microphone=source))
            except RuntimeError as error:
                assert "Microphone unavailable" in str(error), error
            else:
                raise AssertionError("An output monitor was accepted as a microphone")
            assert not command("status")["capture"]["active"]
    finally:
        sp.run(["pactl", "set-default-source", "mic"], check=True)


def check_disconnect(command, settings, wait_for):
    # A rescue policy may otherwise reroute this microphone to the monitor.
    sp.run(["pactl", "set-default-source", "test.monitor"], check=True)
    assert command("status")["capture"]["active"]
    sp.run(["pactl", "unload-module", "module-remap-source"], check=True)
    wait_for(lambda: not command("status")["capture"]["active"], "Recording followed a missing microphone")
    assert "audio" in command("status")["last_event"].lower()
    sp.run(["pactl", "load-module", "module-remap-source", "master=voice.monitor",
            "source_name=mic"], check=True, stdout=sp.DEVNULL)
    sp.run(["pactl", "set-default-source", "mic"], check=True)
    command("configure", settings=settings)
    assert command("status")["capture"]["active"]
    print("Capture stopped on microphone loss and restarted with the replacement")


def peak(samples, frequency):
    # Measure 50 ms blocks so asynchronous resampling cannot cancel a tone
    # over the duration of a recording.
    basis = [exp(-1j * tau * frequency * i / 8000) for i in range(400)]
    return max(abs(sum(x * y for x, y in zip(samples[start:start + 400], basis))) / 200
               for start in range(0, len(samples) - 399, 400))


def check_tracks(video, off=None):
    levels = []
    for index, name in enumerate(("mix", "desktop_audio", "microphone")):
        raw = sp.check_output([
            "ffmpeg", "-v", "error", "-nostdin", "-i", video, "-map", f"0:a:{index}",
            "-t", "8", "-ac", "1", "-ar", "8000", "-f", "s16le", "pipe:1",
        ], timeout=15)
        samples = memoryview(raw).cast("h")
        assert len(samples) >= 400, (video.name, index)
        if name == off:
            assert max(map(abs, samples)) <= 1, f"Unexpected signal on disabled {name} track"
        levels.append([round(peak(samples, frequency)) for frequency in (400, 1200)])
    mix, system, mic = levels
    if off != "desktop_audio":
        assert mix[0] > 400 and system[0] > max(400, 8 * system[1]), levels
    else:
        assert mix[0] * 8 < mix[1], levels
    if off != "microphone":
        assert mix[1] > 400 and mic[1] > max(400, 8 * mic[0]), levels
    else:
        assert mix[1] * 8 < mix[0], levels
    print(f"{video.name.split('-')[0]} track levels at 400 and 1200 Hz: {levels}")


def check_app_tracks(video, streams, mic, restart):
    names = ["Recording mix", "Game"] + (["Microphone"] if mic else []) + ["Chat", "Music"]
    assert [s["tags"]["handler_name"] for s in streams[1:]] == names, streams
    tags = json.loads(sp.check_output([
        "ffprobe", "-v", "error", "-show_entries", "format_tags=clipp_mix_v1", "-of", "json", video,
    ]))["format"]["tags"]
    mix = json.loads(tags["clipp_mix_v1"])
    assert mix["system"] == 100
    assert [s["level"] for s in mix["sources"]] == [100] + ([100] if mic else []) + [50, 100]
    assert all(s["pre_fader"] for s in mix["sources"])
    expected = [[*CHAT_TONES, MUSIC_TONE] + ([1200] if mic else []), []]
    if mic:
        expected.append([1200])
    expected += [CHAT_TONES, [MUSIC_TONE]]
    for i, (stream, tones) in enumerate(zip(streams[1:], expected)):
        assert stream["codec_name"] == "aac" and stream["channels"] == 2
        assert stream["disposition"]["default"] == int(i == 0)
        assert abs(float(stream["duration"]) - float(streams[0]["duration"])) < 0.25, stream
        raw = sp.check_output(["ffmpeg", "-v", "error", "-nostdin", "-i", video,
                               "-map", f"0:a:{i}", "-ac", "1", "-ar", "8000", "-f", "s16le", "-"])
        samples = memoryview(raw).cast("h")
        # 400 Hz is playing on the very same output but was never selected.
        levels = {f: round(peak(samples, f)) for f in (400, 1200, *CHAT_TONES, MUSIC_TONE)}
        print(video.name.split("-")[0], names[i], levels, flush=True)
        for f, level in levels.items():
            assert level > 350 if f in tones else level < 150, (names[i], levels)
        # Both chat tones should be at 50% in the recording mix and full
        # strength in the isolated stream, including after an unadjusted trim.
        if i == 0:
            recorded = levels
        if names[i] == "Chat":
            for f in CHAT_TONES:
                assert 0.4 < recorded[f] / levels[f] < 0.6, (recorded, levels)
        if restart and names[i] == "Music":
            assert peak(samples[:12000], MUSIC_TONE) > 350 and peak(samples[-12000:], MUSIC_TONE) > 350
            assert min(peak(samples[n:n+4000], MUSIC_TONE) for n in range(12000, len(samples)-12000, 2000)) < 100
