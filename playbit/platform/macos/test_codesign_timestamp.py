#!/usr/bin/env python3
"""Check native timestamp retry without real signing credentials or network access."""
import json
import os
from pathlib import Path
import signal
import subprocess
import sys
import tempfile
import time
import unittest

SIGNER = """\
import json, os, sys, time
from pathlib import Path
state = Path(os.environ['SIGNER_STATE'])
runs = json.loads(state.read_text()) if state.exists() else []
runs.append(dict(arguments=sys.argv[1:], pid=os.getpid()))
state.write_text(json.dumps(runs))
print(f'signer stdout {len(runs)}', flush=True)
mode = os.environ['SIGNER_MODE']
if mode == 'hang':
    print('signer before timeout', file=sys.stderr, flush=True)
    time.sleep(60)
if mode == 'recover' and len(runs) == 3:
    raise SystemExit(0)
if mode == 'stdout':
    print('A timestamp was expected but was not found.', flush=True)
if mode == 'mixed':
    print('fixture: signing identity is not valid', file=sys.stderr)
if mode == 'another-error':
    print('fixture: signing identity is not valid', file=sys.stderr)
else:
    if mode in ('timestamp', 'mixed'):
        print('fixture: replacing existing signature', file=sys.stderr)
    if mode != 'stdout':
        error = ('The timestamp service is not available.' if mode == 'unavailable'
                 else 'A timestamp was expected but was not found.')
        print(f'fixture: {error}', file=sys.stderr)
raise SystemExit(7)
"""


class CodesignTimestampTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        root = Path(temporary.name)
        self.signer = root / "synthetic-codesign"
        self.signer.write_text(f'#!{sys.executable}\n{SIGNER}')
        self.signer.chmod(0o700)
        self.state = root / "state.json"

    def command(self, mode, seconds, delay=0, output_seconds=0.1):
        driver = (
            'import sys, codesign_timestamp as signer; '
            'signer.CODESIGN=sys.argv[1]; signer.TOTAL_SECONDS=float(sys.argv[2]); '
            'signer.RETRY_SECONDS=float(sys.argv[3]); signer.OUTPUT_SECONDS=float(sys.argv[4]); '
            'signer.sign(*sys.argv[5:])'
        )
        command = [sys.executable, '-B', '-c', driver, str(self.signer),
            str(seconds), str(delay), str(output_seconds), 'fixture identity', '--options',
            'runtime', 'target with spaces']
        options = dict(cwd=Path(__file__).resolve().parent,
            env=dict(os.environ, SIGNER_STATE=str(self.state), SIGNER_MODE=mode))
        return command, options

    def sign(self, mode, *, seconds=5, delay=0):
        command, options = self.command(mode, seconds, delay)
        result = subprocess.run(command, capture_output=True, timeout=15, **options)
        return result, json.loads(self.state.read_text())

    def signer_pid(self):
        deadline = time.monotonic() + 3
        while time.monotonic() < deadline:
            try:
                return json.loads(self.state.read_text())[0]['pid']
            except (FileNotFoundError, json.JSONDecodeError):
                time.sleep(0.01)
        self.fail('synthetic signer never started')

    def stop_wrapper_and_fixture(self, wrapper):
        if wrapper.poll() is None:
            wrapper.kill()
        wrapper.wait(timeout=5)
        if self.state.exists():
            try:
                os.kill(json.loads(self.state.read_text())[-1]['pid'], signal.SIGKILL)
            except ProcessLookupError:
                pass

    def test_transient_attempts_repeat_only_the_exact_sign_command(self):
        result, runs = self.sign('recover')
        self.assertEqual(result.returncode, 0)
        self.assertEqual(len(runs), 3)
        for run in runs:
            self.assertEqual(run['arguments'], ['--force','--sign','fixture identity','--timestamp',
                '--options','runtime','target with spaces'])
        self.assertEqual(result.stdout, b'signer stdout 1\nsigner stdout 2\nsigner stdout 3\n')
        self.assertEqual(result.stderr.count(b'fixture: A timestamp was expected but was not found.'), 2)

    def test_retry_count_and_failure_diagnostics_are_preserved(self):
        for mode, message in (
                ('timestamp', b'fixture: A timestamp was expected but was not found.'),
                ('unavailable', b'fixture: The timestamp service is not available.')):
            with self.subTest(mode=mode):
                self.state.unlink(missing_ok=True)
                result, runs = self.sign(mode)
                self.assertEqual(result.returncode, 7)
                self.assertEqual(len(runs), 11)
                self.assertEqual(result.stderr.count(message), 11)
                self.assertTrue(result.stderr.rstrip().endswith(message))

    def test_other_errors_do_not_retry_even_with_mixed_or_stdout_timestamp_text(self):
        for mode in ('another-error', 'mixed', 'stdout'):
            with self.subTest(mode=mode):
                self.state.unlink(missing_ok=True)
                result, runs = self.sign(mode)
                self.assertEqual(result.returncode, 7)
                self.assertEqual(len(runs), 1)
                self.assertNotIn(b'Retrying', result.stderr)
                if mode != 'stdout':
                    self.assertIn(b'signing identity is not valid', result.stderr)

    def test_retry_wait_cannot_exceed_the_deadline(self):
        result, runs = self.sign('timestamp', seconds=1, delay=2)
        self.assertEqual(result.returncode, 7)
        self.assertEqual(len(runs), 1)
        self.assertNotIn(b'Retrying', result.stderr)

    def test_hung_signer_is_reaped_without_retry(self):
        result, runs = self.sign('hang', seconds=1)
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(len(runs), 1)
        self.assertIn(b'signer before timeout', result.stderr)
        self.assertIn(b'timestamp deadline', result.stderr)
        with self.assertRaises(ProcessLookupError):
            os.kill(runs[0]['pid'], 0)

    def test_unread_full_output_pipes_cannot_stall_capture_or_retry(self):
        for mode, seconds, expected_code, attempts, block_stderr in (
                ('hang', 1, 1, 1, False), ('hang', 1, 1, 1, True),
                ('timestamp', 5, 7, 11, True)):
            with self.subTest(mode=mode, block_stderr=block_stderr):
                self.state.unlink(missing_ok=True)
                reader, writer = os.pipe()
                try:
                    os.set_blocking(writer, False)
                    while True:
                        try:
                            os.write(writer, b'x' * 4096)
                        except BlockingIOError:
                            break
                    os.set_blocking(writer, True)
                    # Make any separate grace period visible above CI scheduling jitter.
                    output_seconds = 0.4 if mode == 'hang' else 0.1
                    command, options = self.command(mode, seconds, output_seconds=output_seconds)
                    stderr = writer if block_stderr else subprocess.PIPE
                    wrapper = subprocess.Popen(command, stdout=writer, stderr=stderr, **options)
                    try:
                        until = time.monotonic() + seconds + 0.5
                        while wrapper.poll() is None and time.monotonic() < until:
                            self.assertTrue(os.get_blocking(writer))
                            time.sleep(0.002)
                        self.assertEqual(wrapper.wait(timeout=0), expected_code)
                        if wrapper.stderr is not None:
                            with wrapper.stderr:
                                diagnostic = wrapper.stderr.read()
                            self.assertIn(b'signer before timeout', diagnostic)
                            self.assertIn(b'timestamp deadline', diagnostic)
                        runs = json.loads(self.state.read_text())
                        self.assertEqual(len(runs), attempts)
                        self.assertTrue(os.get_blocking(writer))
                        with self.assertRaises(ProcessLookupError):
                            os.kill(runs[-1]['pid'], 0)
                    except BaseException:
                        self.stop_wrapper_and_fixture(wrapper)
                        raise
                finally:
                    os.close(writer)
                    os.close(reader)

    def test_direct_sigterm_retires_the_active_signer(self):
        command, options = self.command('hang', 10)
        wrapper = subprocess.Popen(command, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
            **options)
        try:
            signer = self.signer_pid()
            wrapper.terminate()
            self.assertEqual(wrapper.wait(timeout=3), 128 + signal.SIGTERM)
            self.assertEqual(len(json.loads(self.state.read_text())), 1)
            with self.assertRaises(ProcessLookupError):
                os.kill(signer, 0)
        except BaseException:
            self.stop_wrapper_and_fixture(wrapper)
            raise

if __name__ == '__main__':
    unittest.main()
