"""Harness for the two-ggml-consumers-in-one-process probe (#826 / #825).

Windows x64 only (MSVC). Research tooling, not part of the app.
Python 3.9+, standard library only.

  python run.py fetch                     # download + verify the two pinned models
  python run.py build  [--profile dev|dev-crt|release]
  python run.py imports [--profile P]     # which CRT/STL DLLs each exe imports
  python run.py isolated [--profile P]    # llama.exe / whisper.exe alone
  python run.py repro lw|wl|par [--profile P]
  python run.py mitigation [--profile P]  # two subprocesses: sequential, then concurrent

Scratch directory (models, binaries, logs): --work or $AG_PROBE_WORK, default
%TEMP%\\ag-ggml-probe. Keep it short: cmake's native builds are sensitive to
MAX_PATH. Every child runs with a scrubbed environment and CREATE_NO_WINDOW.
"""

import argparse
from contextlib import ExitStack
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time
import urllib.request
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPO = HERE.parents[2]
WAV = REPO / 'src-tauri/fixtures/source_separation/audio/librispeech-6930-75918-0000-3s.wav'

# (size, sha256, url). URLs are the revision-pinned entries of src-tauri/src/models/pins.json.
FIXTURES = {
    'lfm.gguf': (
        229310080, '687a31c3e7864647aa181e1feb156e4e5da33978c174d7dbf0d289f6014a5621',
        'https://huggingface.co/LiquidAI/LFM2-350M-Extract-GGUF/resolve/'
        'b8f758b9ff37b0cad9bedfc5223cb71e31aebe9c/LFM2-350M-Extract-Q4_K_M.gguf'),
    'tiny.bin': (
        77704715, '921e4cf8686fdd993dcd081a5da5b6c365bfde1162e72b08d75ac75289920b1f',
        'https://huggingface.co/ggerganov/whisper.cpp/resolve/'
        '5359861c739e955e79d9a303bcbc70fb988958b1/ggml-tiny.en.bin'),
}
WAV_PIN = (96078, '8e27de5020bcf2ac5ce3a24968a4350d4b25c713c6e93967f1155e53d85cb55d')


def sha256(path):
    h = hashlib.sha256()
    with open(path, 'rb') as f:
        for b in iter(lambda: f.read(1 << 20), b''):
            h.update(b)
    return h.hexdigest()


def verify(path, size, digest):
    if not path.is_file() or path.stat().st_size != size or sha256(path) != digest:
        raise SystemExit(f'{path.name}: missing or wrong size/SHA-256 (run `fetch`)')


def fetch(work):
    work.mkdir(parents=True, exist_ok=True)
    for name, (size, digest, url) in FIXTURES.items():
        p = work / name
        if not (p.is_file() and p.stat().st_size == size and sha256(p) == digest):
            print(f'download {name}', flush=True)
            part = p.with_suffix(p.suffix + '.part')
            with urllib.request.urlopen(url) as r, open(part, 'wb') as f:
                shutil.copyfileobj(r, f)
            verify(part, size, digest)
            part.replace(p)
        verify(p, size, digest)
        print(f'PIN {name} {size} {digest}')
    verify(WAV, *WAV_PIN)
    print(f'PIN {WAV.name} {WAV_PIN[0]} {WAV_PIN[1]}')


def tool(work, profile):
    return work / f'target-{profile}' / ('release' if profile == 'release' else 'debug')


def build(work, profile):
    env = dict(os.environ, CARGO_TARGET_DIR=str(work / f'target-{profile}'))
    cmd = ['cargo', 'build', '--locked']
    if profile == 'release':
        cmd.append('--release')
    elif profile == 'dev-crt':
        # dev profile, but build scripts compiled without debug-assertions:
        # llama-cpp-sys-2's build.rs only emits `link-lib=msvcrtd` under cfg!(debug_assertions)
        cmd += ['--config', 'profile.dev.build-override.debug-assertions=false']
    subprocess.run(cmd, cwd=HERE, env=env, check=True)
    for n in ('llama', 'whisper', 'both'):
        print(f'{n}.exe', sha256(tool(work, profile) / f'{n}.exe'))


def imports(work, profile):
    exe_dir = tool(work, profile)
    reader = shutil.which('llvm-readobj') or shutil.which('dumpbin')
    if not reader:
        raise SystemExit('need llvm-readobj or dumpbin on PATH')
    for n in ('llama', 'whisper', 'both'):
        if reader.lower().endswith('dumpbin.exe') or 'dumpbin' in reader.lower():
            out = subprocess.run([reader, '/imports', str(exe_dir / f'{n}.exe')],
                                 capture_output=True, text=True, check=True).stdout
            dlls = sorted(set(re.findall(r'^\s+(\S+\.dll)\s*$', out, re.I | re.M)))
        else:
            out = subprocess.run([reader, '--coff-imports', str(exe_dir / f'{n}.exe')],
                                 capture_output=True, text=True, check=True).stdout
            dlls = sorted(set(re.findall(r'Name:\s*(\S+\.dll)', out, re.I)))
        if not dlls:
            raise SystemExit(f'{n}: no import observations')
        print(f'{n}: {" ".join(dlls)}')


def stop(p):
    if p.poll() is None:
        p.kill()
    p.wait()


class Run:
    """Own one child process and reap it even if reporting is interrupted."""

    def __init__(self, work, exe, command, tag):
        self.tag, self.exe = tag, exe
        system = os.environ['SystemRoot']
        env = {'SystemRoot': system, 'WINDIR': system, 'PATH': str(Path(system) / 'System32'),
               'TEMP': str(work), 'TMP': str(work), 'OMP_NUM_THREADS': '2'}
        self.out, self.err = work / f'{tag}.out', work / f'{tag}.err'
        self.wall = None
        self.timed_out = False
        self.t0 = time.perf_counter()
        with self.out.open('wb') as out, self.err.open('wb') as err:
            self.p = subprocess.Popen(
                command,
                cwd=work, env=env, stdout=out, stderr=err,
                creationflags=subprocess.CREATE_NO_WINDOW)

    def __enter__(self):
        return self

    def __exit__(self, *_):
        stop(self.p)

    def step(self):
        if self.wall is not None:
            return True
        if self.p.poll() is None:
            return False
        self.wall = time.perf_counter() - self.t0
        return True

    def wait(self, timeout):
        return wait_all([self], timeout)[0]

    def stdout(self):
        return self.out.read_text(encoding='utf-8', errors='replace')

    def result(self):
        rc = self.p.returncode
        out = self.stdout()
        peak = re.search(r'PEAK_WS_BYTES=(\d+)', out)
        peak_bytes = int(peak.group(1)) if peak else 0
        r = {'tag': self.tag, 'exit': rc, 'exit_hex': f'0x{rc & 0xffffffff:08x}',
             'timed_out': self.timed_out, 'wall_s': round(self.wall, 2),
             'peak_ws_mib': round(peak_bytes / 2**20) if peak_bytes else None,
             'parity': parity(out),
             'completed': rc == 0 and not self.timed_out and valid_output(out, self.exe)}
        return r


def wait_all(runs, timeout):
    """Wait for every run; each gets its own wall time, whichever order they end in."""
    deadline = time.monotonic() + timeout
    while not all([r.step() for r in runs]):
        if time.monotonic() > deadline:
            for r in runs:
                if r.wall is None:
                    r.timed_out = True
                    stop(r.p)
                    r.step()
            break
        time.sleep(0.05)
    return runs


def parity(out):
    """Per-engine hash of the deterministic output lines (timings and logs excluded)."""
    lines = out.splitlines()
    def h(prefixes):
        keep = [l for l in lines if l.startswith(prefixes)]
        return {'lines': len(keep), 'sha256': hashlib.sha256('\n'.join(keep).encode()).hexdigest()[:16]}
    return {'llama': h(('LLAMA_REPEAT=', 'LLAMA_TEXT=')), 'whisper': h(('WHISPER_SEGMENT=',)),
            'ggml': sorted({l.split('=')[1] for l in lines if l.startswith('GGML_VERSION=')})}


def valid_output(out, exe):
    lines = out.splitlines()
    if not any(line.startswith('GGML_VERSION=') and line.removeprefix('GGML_VERSION=').strip()
               for line in lines):
        return False
    if exe in ('llama', 'both'):
        repeats = [line for line in lines if line.startswith('LLAMA_REPEAT=')]
        texts = [line for line in lines if line.startswith('LLAMA_TEXT=')]
        if (lines.count('LLAMA_BEGIN') != 1 or lines.count('LLAMA_END') != 1
                or len(repeats) != 2 or len(texts) != 2):
            return False
        for i, line in enumerate(repeats):
            if not re.fullmatch(rf'LLAMA_REPEAT={i} EOG=(true|false) IDS=\[-?\d+(, -?\d+)*\]', line):
                return False
        if any(not re.fullmatch(r'LLAMA_TEXT=".+?"', line) for line in texts):
            return False
    if exe in ('whisper', 'both'):
        segments = [line for line in lines if line.startswith('WHISPER_SEGMENT=')]
        if (lines.count('WHISPER_BEGIN') != 1 or lines.count('WHISPER_END') != 1
                or not segments or any(not re.fullmatch(r'WHISPER_SEGMENT=\d+:\d+:".+?"', line)
                                       for line in segments)):
            return False
    return True


def compare_runs(sequential, concurrent):
    if len(sequential) != 2 or len(concurrent) != 2:
        return None
    if not all(row['completed'] for row in (*sequential, *concurrent)):
        return None
    return [row['parity'] for row in sequential] == [row['parity'] for row in concurrent]


def args_for(exe, work, mode=None):
    return {'llama': [str(work)], 'whisper': [str(work), str(WAV)],
            'both': [mode, str(work), str(WAV)]}[exe]


def run_engine(work, profile, exe, tag, mode=None):
    command = [str(tool(work, profile) / f'{exe}.exe'), *args_for(exe, work, mode)]
    return Run(work, exe, command, tag)


def check_pins(work):
    for name, (size, digest, _) in FIXTURES.items():
        verify(work / name, size, digest)
    verify(WAV, *WAV_PIN)


def show(r):
    print(json.dumps(r, indent=1))


def isolated(work, profile):
    results = []
    for exe in ('llama', 'whisper'):
        with run_engine(work, profile, exe, f'{profile}-isolated-{exe}') as run:
            result = run.wait(240).result()
            show(result)
            results.append(result)
    return int(not all(row['completed'] for row in results))


def repro(work, profile, mode):
    with run_engine(work, profile, 'both', f'{profile}-both-{mode}', mode) as run:
        result = run.wait(180).result()
        show(result)
        return int(not result['completed'])


def mitigation(work, profile):
    """Same two fixtures in two isolated subprocesses: sequential, then concurrent."""
    rows = {}
    t0 = time.perf_counter()
    seq = []
    for exe in ('llama', 'whisper'):
        with run_engine(work, profile, exe, f'{profile}-seq-{exe}') as run:
            seq.append(run.wait(240).result())
    rows['sequential'] = {'wall_s': round(time.perf_counter() - t0, 2), 'children': seq}
    t0 = time.perf_counter()
    with ExitStack() as children:
        con = [children.enter_context(
            run_engine(work, profile, exe, f'{profile}-con-{exe}'))
            for exe in ('llama', 'whisper')]
        wait_all(con, 240)
        concurrent = [run.result() for run in con]
    rows['concurrent'] = {'wall_s': round(time.perf_counter() - t0, 2), 'children': concurrent}
    equal = compare_runs(seq, concurrent)
    rows['parity_concurrent_equals_sequential'] = equal
    rows['sequential_parity'] = {row['tag'].rsplit('-', 1)[1]: row['parity'] for row in seq}
    (work / f'mitigation-{profile}.json').write_text(json.dumps(rows, indent=1), encoding='utf-8')
    show(rows)
    return int(equal is not True)


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument('cmd', choices=['fetch', 'build', 'imports', 'isolated', 'repro', 'mitigation'])
    ap.add_argument('mode', nargs='?', choices=['lw', 'wl', 'par'])
    ap.add_argument('--profile', choices=['dev', 'dev-crt', 'release'], default='release')
    ap.add_argument('--work', default=os.environ.get('AG_PROBE_WORK') or str(Path(tempfile.gettempdir()) / 'ag-ggml-probe'))
    a = ap.parse_args()
    work = Path(a.work).resolve()
    if a.cmd == 'fetch':
        return fetch(work)
    if a.cmd == 'build':
        work.mkdir(parents=True, exist_ok=True)
        return build(work, a.profile)
    if a.cmd == 'imports':
        return imports(work, a.profile)
    check_pins(work)
    if a.cmd == 'isolated':
        return isolated(work, a.profile)
    if a.cmd == 'repro':
        if not a.mode:
            ap.error('repro needs lw, wl or par')
        return repro(work, a.profile, a.mode)
    return mitigation(work, a.profile)


if __name__ == '__main__':
    if sys.platform != 'win32':
        raise SystemExit('Windows x64 harness only')
    raise SystemExit(main())
