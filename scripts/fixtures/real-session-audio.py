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

        # Model an open pipe that never returns EOF, independently of the runner's stdin.
        with patch.object(os, "read", side_effect=lambda *_: threading.Event().wait()), \
             patch.object(audio, "owner_gone", short_watch):
            if scenario.get("blocked"):
                audio.default_readback = lambda _: threading.Event().wait()
            rows.append(command(["monitor", snap, stop]))
    else:
        args = {"validate": [], "snapshot": [snap], "lower": [snap, "1"],
                "same": [snap], "restore": [snap]}[step]
        rows.append(command([step, *args]))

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
            rows.append(command(["play", snap, "fixture.input", stop]))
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
