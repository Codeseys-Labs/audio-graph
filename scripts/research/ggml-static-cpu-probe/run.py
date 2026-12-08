"""Harness for the two-ggml-consumers-in-one-process probe (#826 / #825).

Windows x64 only (Win32 dialog handling). Research tooling,
not part of the app. Python 3.9+, standard library only.

  python run.py fetch                     # download + verify the two pinned models
  python run.py build  [--profile dev|dev-crt|release]
  python run.py imports [--profile P]     # which CRT/STL DLLs each exe imports
  python run.py isolated [--profile P]    # llama.exe / whisper.exe alone
  python run.py repro lw|wl|par [--profile P] [--dialog retry|abort|ignore]
  python run.py mitigation [--profile P]  # two subprocesses: sequential, then concurrent

Scratch directory (models, binaries, logs): --work or $AG_PROBE_WORK, default
%TEMP%\\ag-ggml-probe. Keep it short: cmake's native builds are sensitive to
MAX_PATH. Every child runs with a scrubbed environment and CREATE_NO_WINDOW.
"""

import argparse
import ctypes
import ctypes.wintypes as wt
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
CRT_DIALOG = 'Microsoft Visual C++ Runtime Library'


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
                                 capture_output=True, text=True).stdout
            dlls = sorted(set(re.findall(r'^\s+(\S+\.dll)\s*$', out, re.I | re.M)))
        else:
            out = subprocess.run([reader, '--coff-imports', str(exe_dir / f'{n}.exe')],
                                 capture_output=True, text=True).stdout
            dlls = sorted(set(re.findall(r'Name:\s*(\S+\.dll)', out, re.I)))
        print(f'{n}: {" ".join(dlls)}')


# ---- Win32 helpers -------------------------------------------------------

u32 = ctypes.WinDLL('user32', use_last_error=True)
k32 = ctypes.WinDLL('kernel32', use_last_error=True)
WNDENUM = ctypes.WINFUNCTYPE(wt.BOOL, wt.HWND, wt.LPARAM)
u32.EnumWindows.argtypes = [WNDENUM, wt.LPARAM]
u32.EnumChildWindows.argtypes = [wt.HWND, WNDENUM, wt.LPARAM]
u32.GetWindowThreadProcessId.argtypes = [wt.HWND, ctypes.POINTER(wt.DWORD)]
u32.GetWindowTextLengthW.argtypes = [wt.HWND]
u32.GetWindowTextW.argtypes = [wt.HWND, wt.LPWSTR, ctypes.c_int]
u32.PostMessageW.argtypes = [wt.HWND, wt.UINT, wt.WPARAM, wt.LPARAM]
SEM_FAILCRITICALERRORS, SEM_NOGPFAULTERRORBOX = 1, 2
WM_COMMAND = 0x0111
DIALOG_IDS = {'abort': 3, 'retry': 4, 'ignore': 5}


def _text(h):
    n = u32.GetWindowTextLengthW(h)
    b = ctypes.create_unicode_buffer(n + 1)
    u32.GetWindowTextW(h, b, n + 1)
    return b.value


def crt_dialogs(pid):
    """(hwnd, body text) of every debug-CRT message box owned by pid."""
    found = []

    def top(h, _):
        owner = wt.DWORD()
        u32.GetWindowThreadProcessId(h, ctypes.byref(owner))
        if owner.value == pid and _text(h) == CRT_DIALOG:
            body = []

            def child(c, _):
                t = _text(c)
                if t.startswith('Debug') or t.startswith('Microsoft Visual'):
                    body.append(t)
                return True
            u32.EnumChildWindows(h, WNDENUM(child), 0)
            found.append((h, '\n'.join(body)))
        return True
    u32.EnumWindows(WNDENUM(top), 0)
    return found


class Run:
    """One child process with timing, counters, and optional dialog handling."""

    def __init__(self, work, profile, exe, args, tag, dialog=None, max_dialogs=1):
        self.tag, self.dialog, self.max_dialogs = tag, dialog, max_dialogs
        self.dialogs = []
        system = os.environ['SystemRoot']
        # scrubbed environment: no inherited paths, tokens or credentials
        env = {'SystemRoot': system, 'WINDIR': system, 'PATH': str(Path(system) / 'System32'),
               'TEMP': str(work), 'TMP': str(work), 'OMP_NUM_THREADS': '2'}
        old = k32.SetErrorMode(SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX)
        self.out, self.err = work / f'{tag}.out', work / f'{tag}.err'
        self.t0 = time.perf_counter()
        self.p = subprocess.Popen(
            [str(tool(work, profile) / f'{exe}.exe')] + args, cwd=work, env=env,
            stdout=open(self.out, 'wb'), stderr=open(self.err, 'wb'),
            creationflags=subprocess.CREATE_NO_WINDOW)
        k32.SetErrorMode(old)
        self.wall = None

    def step(self):
        """One poll: answer any CRT dialog, stamp the wall time when the child exits."""
        if self.wall is not None:
            return True
        if self.p.poll() is None:
            if self.dialog:
                for h, text in crt_dialogs(self.p.pid):
                    if len(self.dialogs) < self.max_dialogs:
                        self.dialogs.append(text)
                        u32.PostMessageW(h, WM_COMMAND, DIALOG_IDS[self.dialog], 0)
                        time.sleep(0.3)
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
        r = {'tag': self.tag, 'exit': rc, 'exit_hex': f'0x{rc & 0xffffffff:08x}',
             'timed_out': self.timed_out, 'wall_s': round(self.wall, 2),
             'peak_ws_mib': round(int(peak.group(1)) / 2**20) if peak else None,
             'parity': parity(out)}
        if self.dialogs:
            r['dialogs'] = self.dialogs
        return r


def wait_all(runs, timeout):
    """Wait for every run; each gets its own wall time, whichever order they end in."""
    deadline = time.monotonic() + timeout
    for r in runs:
        r.timed_out = False
    while not all([r.step() for r in runs]):
        if time.monotonic() > deadline:
            for r in runs:
                if r.wall is None:
                    r.p.kill()
                    r.p.wait()
                    r.timed_out = True
                    r.wall = time.perf_counter() - r.t0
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


def args_for(exe, work, mode=None):
    return {'llama': [str(work)], 'whisper': [str(work), str(WAV)],
            'both': [mode, str(work), str(WAV)]}[exe]


def check_pins(work):
    for name, (size, digest, _) in FIXTURES.items():
        verify(work / name, size, digest)
    verify(WAV, *WAV_PIN)


def show(r):
    print(json.dumps(r, indent=1))


def isolated(work, profile):
    for exe in ('llama', 'whisper'):
        show(Run(work, profile, exe, args_for(exe, work), f'{profile}-isolated-{exe}').wait(240).result())


def repro(work, profile, mode, dialog):
    r = Run(work, profile, 'both', args_for('both', work, mode), f'{profile}-both-{mode}',
            dialog=dialog, max_dialogs=50 if dialog == 'ignore' else 1).wait(180)
    show(r.result())


def mitigation(work, profile):
    """Same two fixtures in two isolated subprocesses: sequential, then concurrent."""
    rows = {}
    t0 = time.perf_counter()
    seq = [Run(work, profile, e, args_for(e, work), f'{profile}-seq-{e}').wait(240)
           for e in ('llama', 'whisper')]
    rows['sequential'] = {'wall_s': round(time.perf_counter() - t0, 2), 'children': [r.result() for r in seq]}
    t0 = time.perf_counter()
    con = [Run(work, profile, e, args_for(e, work), f'{profile}-con-{e}') for e in ('llama', 'whisper')]
    wait_all(con, 240)
    rows['concurrent'] = {'wall_s': round(time.perf_counter() - t0, 2), 'children': [r.result() for r in con]}
    base = {r.tag.rsplit('-', 1)[1]: parity(r.stdout()) for r in seq}
    rows['parity_concurrent_equals_sequential'] = all(
        parity(r.stdout()) == base[r.tag.rsplit('-', 1)[1]] for r in con)
    rows['sequential_parity'] = base
    (work / f'mitigation-{profile}.json').write_text(json.dumps(rows, indent=1))
    show(rows)


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument('cmd', choices=['fetch', 'build', 'imports', 'isolated', 'repro', 'mitigation'])
    ap.add_argument('mode', nargs='?', choices=['lw', 'wl', 'par'])
    ap.add_argument('--profile', choices=['dev', 'dev-crt', 'release'], default='dev')
    ap.add_argument('--dialog', choices=list(DIALOG_IDS), default='retry',
                    help='answer for a debug-CRT assertion box (retry = int3, 0x80000003)')
    ap.add_argument('--work', default=os.environ.get('AG_PROBE_WORK') or str(Path(tempfile.gettempdir()) / 'ag-ggml-probe'))
    a = ap.parse_args()
    work = Path(a.work)
    if a.cmd == 'fetch':
        return fetch(work)
    if a.cmd == 'build':
        work.mkdir(parents=True, exist_ok=True)
        return build(work, a.profile)
    if a.cmd == 'imports':
        return imports(work, a.profile)
    check_pins(work)
    if a.cmd == 'isolated':
        isolated(work, a.profile)
    elif a.cmd == 'repro':
        if not a.mode:
            ap.error('repro needs lw, wl or par')
        repro(work, a.profile, a.mode, a.dialog)
    else:
        mitigation(work, a.profile)


if __name__ == '__main__':
    if sys.platform != 'win32':
        raise SystemExit('Windows x64 harness only')
    main()
