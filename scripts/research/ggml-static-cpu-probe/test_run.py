"""Runner contract tests; no native inference, models, or network required."""

import contextlib
import io
import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

import run


LLAMA = '\n'.join((
    'LLAMA_BEGIN', 'GGML_VERSION=0.13.1',
    'LLAMA_REPEAT=0 EOG=true IDS=[42, 43]', 'LLAMA_TEXT="example"',
    'LLAMA_REPEAT=1 EOG=true IDS=[42, 43]', 'LLAMA_TEXT="example"', 'LLAMA_END',
))
WHISPER = '\n'.join((
    'WHISPER_BEGIN', 'GGML_VERSION=0.9.5',
    'WHISPER_SEGMENT=0:300:"Example."', 'WHISPER_END',
))
OUTPUT = {'llama': LLAMA, 'whisper': WHISPER, 'both': LLAMA + '\n' + WHISPER}


class RunnerTests(unittest.TestCase):
    def setUp(self):
        self.scratch = tempfile.TemporaryDirectory()
        self.addCleanup(self.scratch.cleanup)
        self.work = Path(self.scratch.name).resolve()

    def child(self, exe, output, tag, *, exit_code=0, delay=0):
        source = f'import time; print({output!r}, flush=True); time.sleep({delay}); raise SystemExit({exit_code})'
        return run.Run(self.work, exe, [sys.executable, '-I', '-c', source], tag)

    def test_report_requires_success_and_complete_engine_output(self):
        cases = [
            ('llama', LLAMA, 0, True),
            ('whisper', WHISPER, 0, True),
            ('both', OUTPUT['both'], 0, True),
            ('both', LLAMA, 0, False),
            ('llama', LLAMA, 7, False),
            ('llama', LLAMA.replace('LLAMA_END', ''), 0, False),
            ('llama', LLAMA.replace('LLAMA_TEXT="example"', 'LLAMA_TEXT=""'), 0, False),
            ('whisper', WHISPER.replace('Example.', ''), 0, False),
            ('whisper', '', 0, False),
        ]
        for i, (exe, output, exit_code, completed) in enumerate(cases):
            with self.subTest(exe=exe, case=i):
                with self.child(exe, output, str(i), exit_code=exit_code) as child:
                    self.assertEqual(child.wait(5).result()['completed'], completed)

    def test_memory_measurement_is_independent_of_inference_completion(self):
        for suffix, expected in [('', None), ('\nPEAK_WS_BYTES=0', None),
                                 ('\nPEAK_WS_BYTES=104857600', 100)]:
            with self.subTest(suffix=suffix), self.child('llama', LLAMA + suffix, 'memory') as child:
                report = child.wait(5).result()
                self.assertTrue(report['completed'])
                self.assertEqual(report['peak_ws_mib'], expected)

    def test_timeout_reaps_even_with_complete_output(self):
        with self.child('llama', LLAMA, 'timeout', delay=30) as child:
            result = child.wait(0.1).result()
            self.assertTrue(result['timed_out'])
            self.assertFalse(result['completed'])
            self.assertIsNotNone(child.p.poll())

    def test_second_launch_failure_reaps_owned_first_child(self):
        with self.assertRaises(FileNotFoundError):
            with contextlib.ExitStack() as children:
                first = children.enter_context(self.child('llama', LLAMA, 'first', delay=30))
                children.enter_context(run.Run(self.work, 'whisper',
                                                [str(self.work / 'absent.exe')], 'missing'))
        self.assertIsNotNone(first.p.poll())

    def test_commands_cannot_attest_failed_or_different_outputs(self):
        for scenario in ('success', 'failed', 'empty', 'different'):
            def factory(work, profile, exe, tag, mode=None):
                self.assertEqual(work, self.work)
                output = OUTPUT[exe]
                if scenario == 'empty':
                    output = ''
                if scenario == 'different' and '-con-' in tag:
                    output = output.replace('Example.', 'Different.')
                return self.child(exe, output, tag, exit_code=7 if scenario == 'failed' else 0)

            with self.subTest(scenario=scenario), patch.object(run, 'run_engine', factory), \
                    contextlib.redirect_stdout(io.StringIO()) as capture:
                rc = run.mitigation(self.work, 'release')
                report = json.loads(capture.getvalue())
                expected = {'success': True, 'failed': None, 'empty': None, 'different': False}[scenario]
                self.assertEqual(report['parity_concurrent_equals_sequential'], expected)
                self.assertEqual(rc, int(expected is not True))
                self.assertEqual(run.isolated(self.work, 'release'), int(scenario in ('failed', 'empty')))
                self.assertEqual(run.repro(self.work, 'release', 'lw'), int(scenario in ('failed', 'empty')))

    def test_relative_scratch_root_is_resolved_once(self):
        relative = Path('scratch')
        with patch.object(sys, 'argv', ['run.py', 'isolated', '--work', str(relative)]), \
                patch.object(run, 'check_pins') as check, patch.object(run, 'isolated', return_value=0) as isolated:
            self.assertEqual(run.main(), 0)
            check.assert_called_once_with(relative.resolve())
            isolated.assert_called_once_with(relative.resolve(), 'release')

    def test_import_inspection_refuses_error_and_no_evidence(self):
        with patch.object(run.shutil, 'which', return_value='llvm-readobj'), \
                patch.object(run.subprocess, 'run', side_effect=subprocess.CalledProcessError(1, ['reader'])):
            with self.assertRaises(subprocess.CalledProcessError):
                run.imports(self.work, 'release')
        with patch.object(run.shutil, 'which', return_value='llvm-readobj'), \
                patch.object(run.subprocess, 'run', return_value=subprocess.CompletedProcess([], 0, stdout='')):
            with self.assertRaises(SystemExit):
                run.imports(self.work, 'release')


if __name__ == '__main__':
    unittest.main()
