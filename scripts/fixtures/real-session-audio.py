"""Isolated device doubles for the runbook's extracted audio helper."""
import contextlib
import importlib.util
import io
import json
import os
from pathlib import Path
import subprocess
import sys
import threading
import time
from types import ModuleType, SimpleNamespace
from unittest.mock import MagicMock, patch


def module(name, **members):
    mod = ModuleType(name)
    vars(mod).update(members)
    sys.modules[name] = mod
    return mod


class Volume:
    def __init__(self):
        self.muted = False
        self.scalar = 0.8
        self.writes = []
        self.stuck = False

    def GetMute(self):
        return self.muted

    def GetMasterVolumeLevelScalar(self):
        return self.scalar

    def SetMute(self, value, context):
        self.writes.append(["mute", value])
        if not self.stuck:
            self.muted = bool(value)

    def SetMasterVolumeLevelScalar(self, value, context):
        self.writes.append(["volume", value])
        if not self.stuck:
            self.scalar = value


devices = [SimpleNamespace(id=str(i), FriendlyName=name, EndpointVolume=Volume())
           for i, name in enumerate(["fixture default", "fixture selected", "fixture alternate"])]
default = devices[0]
soundcards = [SimpleNamespace(id=d.id, isloopback=True) for d in devices]


def speakers():
    return default


def active(flow, state):
    assert (flow, state) == (0, 1)
    return devices


module("pycaw")
module("pycaw.constants", DEVICE_STATE=SimpleNamespace(ACTIVE=SimpleNamespace(value=1)),
       EDataFlow=SimpleNamespace(eRender=SimpleNamespace(value=0)))
module("pycaw.pycaw", AudioUtilities=SimpleNamespace(GetSpeakers=speakers, GetAllDevices=active))
sc = module("soundcard", all_speakers=lambda: soundcards,
            all_microphones=lambda include_loopback: soundcards if include_loopback else [])
module("numpy", frombuffer=MagicMock(), float32=float)

script, scenario = sys.argv[1], json.loads(sys.argv[2])
spec = importlib.util.spec_from_file_location("audio", script)
audio = importlib.util.module_from_spec(spec)
spec.loader.exec_module(audio)
os.environ.pop("RS_OUTPUT_ENDPOINT", None)
if "match" in scenario:
    os.environ["RS_OUTPUT_ENDPOINT"] = scenario["match"]
snap = str(Path(script).with_name("snapshot.json"))
stop = str(Path(script).with_name("stop"))

# The real owner watcher in a process whose standard input is what is under
# test. It answers by exit code: nothing else of this process is read.
owner = scenario.get("owner")
if owner == "handle-query":
    import ctypes

    gone = audio.owner_gone()
    if gone.wait(0.5):
        os._exit(5)
    returned = threading.Event()

    def query():
        # What a native library does while it loads: the older C runtime's
        # fstat on standard input. It stalls behind a pending read on a pipe.
        ctypes.CDLL("msvcrt")._fstat64(0, ctypes.create_string_buffer(128))
        returned.set()

    threading.Thread(target=query, daemon=True).start()
    os._exit(0 if returned.wait(2) else 3)
elif owner == "present":
    gone = audio.owner_gone()
    if gone.wait(0.7):
        os._exit(5)  # gone while the owner is still there
    Path(script).with_name("ready").touch()
    if not gone.wait(8):
        os._exit(3)
    Path(script).with_name("gone-at").write_text(str(time.time() * 1000), encoding="utf-8")
    os._exit(0)
elif owner == "absent":
    os._exit(0 if audio.owner_gone().wait(1) else 3)


def command(args):
    output = io.StringIO()
    code = 0
    try:
        with contextlib.redirect_stdout(output):
            audio.main(["audio.py", *args])
    except SystemExit as result:
        code = result.code
    return {"code": code, "result": json.loads(output.getvalue() or "null")}


for change in scenario.get("changes", []):
    if change == "render-id":
        sc.all_speakers = lambda: [SimpleNamespace(id="1-near")]
    elif change == "loopback-id":
        sc.all_microphones = lambda include_loopback: [SimpleNamespace(id="1-near", isloopback=True)]
    elif change == "non-loopback":
        soundcards[1].isloopback = False
    elif change == "duplicate-name":
        devices[2].FriendlyName = devices[1].FriendlyName
    else:
        raise AssertionError(change)

rows = []
for step in scenario.get("steps", ["validate"]):
    if step == "switch":
        default = devices[2]
    elif step == "unavailable":
        default = None
    elif step == "stuck":
        devices[1].EndpointVolume.stuck = True
    elif step == "deadline":
        start_watch = audio.owner_gone

        def short_watch(max_seconds):
            assert max_seconds == 7200
            return start_watch(max_seconds=0.05)

        # An owner pipe that stays open and silent, independently of the runner's stdin.
        held, kept_open = os.pipe()
        os.dup2(held, 0)
        with patch.object(audio, "owner_gone", short_watch):
            if scenario.get("blocked"):
                audio.default_readback = lambda _: threading.Event().wait()
            rows.append(command(["monitor", snap, stop]))
    else:
        args = {"validate": [], "snapshot": [snap], "lower": [snap, "1"],
                "same": [snap], "restore": [snap]}[step]
        rows.append(command([step, *args]))

playback = scenario.get("playback")
if playback:
    # Run the extracted play command on a fake clock. Each device call takes
    # 0.125 s of it, and every published progress record is captured.
    clock = [100.0]
    gone = threading.Event()
    progress = Path(script).with_name("progress")
    published, seen_while_blocked, failures = [], [], [playback.get("failed_replaces", 0)]
    decoder = MagicMock()
    decoder.__enter__.return_value = decoder
    decoder.wait.return_value = 0
    reads = [0]

    def read(size):
        reads[0] += 1
        if playback["end"] == "end_of_audio" and reads[0] > playback["blocks"]:
            return b""
        return bytes(size)

    decoder.stdout.read.side_effect = read
    player = MagicMock()
    soundcards[1].player = lambda **kwargs: contextlib.nullcontext(player)
    calls = [0]

    def consume(*args):
        calls[0] += 1
        if calls[0] == playback.get("blocked_call"):
            # A device call that takes a minute: nothing else may publish.
            clock[0] += 60
            seen_while_blocked.append(json.loads(progress.read_text(encoding="utf-8")))
        clock[0] += 0.125
        if calls[0] == playback["blocks"]:
            if playback["end"] == "stopped":
                Path(stop).touch()
            elif playback["end"] == "owner_gone":
                gone.set()

    player.play.side_effect = consume
    replace = os.replace

    def publish(source, target):
        if failures[0]:
            failures[0] -= 1
            raise PermissionError("fixture")
        replace(source, target)
        published.append(json.loads(Path(target).read_text(encoding="utf-8")))

    with patch.object(subprocess, "Popen", return_value=decoder),          patch.object(audio, "owner_gone", lambda: gone),          patch.object(os, "replace", publish),          patch.object(time, "monotonic", lambda: clock[0]):
        rows.append(command(["play", snap, "fixture.input", stop, str(progress)]))
    print(json.dumps({"rows": rows, "published": published, "blocked": seen_while_blocked, "calls": calls[0],
                      "last": json.loads(progress.read_text(encoding="utf-8")) if progress.exists() else None}))
    sys.exit(0)

watch = scenario.get("watch")
if watch:
    # Write readiness outside command()'s captured output so the test can kill
    # the owner only after the monitor samples or the player consumes PCM.
    def ready(*args):
        Path(script).with_name("ready").touch()

    if watch == "monitor":
        readback = audio.default_readback

        def sample(s):
            ready()
            return readback(s)

        audio.default_readback = sample
        rows.append(command(["monitor", snap, stop]))
    elif watch == "play":
        decoder = MagicMock()
        decoder.__enter__.return_value = decoder
        decoder.stdout.read.side_effect = lambda n: bytes(n)
        player = MagicMock()
        soundcards[1].player = lambda **kwargs: contextlib.nullcontext(player)

        def consume(*args):
            ready()
            time.sleep(0.02)

        player.play.side_effect = consume
        with patch.object(subprocess, "Popen", return_value=decoder) as popen:
            rows.append(command(["play", snap, "fixture.input", stop, str(Path(script).with_name("progress"))]))
        assert popen.call_args.args[0][-3:] == ["-f", "s16le", "pipe:1"]
        assert popen.call_args.kwargs["stdout"] == subprocess.PIPE
        decoder.kill.assert_called_once()
    else:
        raise AssertionError(watch)

report = json.dumps({"rows": rows, "writes": [d.EndpointVolume.writes for d in devices]})
if watch:
    Path(script).with_name("result").write_text(report, encoding="utf-8")
else:
    print(report)
