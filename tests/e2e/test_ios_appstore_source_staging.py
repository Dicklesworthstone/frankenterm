"""Exercise the actual packaging staging code against retained real files."""
import pathlib
import re
import runpy
import subprocess
import tempfile
import unittest


SCRIPT = pathlib.Path(__file__).resolve().parents[2] / 'scripts/package-ios-appstore.sh'
SIGNING_SCRIPT = SCRIPT.parent / 'release/apple-login-session.py'
CODE = re.search(
    r"stage_source\(\) \{\npython3 .*?<<'PY'\n(.*?)\nPY\n\}",
    SCRIPT.read_text(), re.S,
).group(1)


class SourceStagingTests(unittest.TestCase):
    def setUp(self):
        self.base = pathlib.Path(tempfile.mkdtemp(prefix='ft-ios-stage-test-'))
        self.source = self.base / 'source'
        self.stage = self.base / 'stage'
        for package in ('FrankenTermSSH', 'FrankenTermTerminal'):
            (self.source / 'apps/apple' / package).mkdir(parents=True)
        (self.source / 'input.swift').write_text('let value = 42\n')
        (self.source / 'alias').symlink_to('input.swift')

    def run_stage(self, mode):
        return subprocess.run(
            ['python3', '-c', CODE, mode, str(self.source), str(self.stage),
             str(self.base / 'receipt.json')], capture_output=True, text=True, timeout=10,
        )

    def prepare(self):
        result = self.run_stage('prepare')
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_unchanged_and_generated_frameworks_pass(self):
        self.prepare()
        self.assertEqual(self.run_stage('verify').returncode, 0)
        for package in ('FrankenTermSSH', 'FrankenTermTerminal'):
            output = self.stage / 'apps/apple' / package / 'Artifacts/Test.xcframework'
            output.mkdir(parents=True)
            (output / 'library.a').write_bytes(b'generated library')
        self.assertEqual(self.run_stage('verify').returncode, 0)
        self.assertFalse((self.source / 'apps/apple/FrankenTermSSH/Artifacts').exists())

    def test_changed_input_fails(self):
        self.prepare()
        (self.stage / 'input.swift').write_text('changed source')
        result = self.run_stage('verify')
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('input.swift', result.stderr)

    def test_new_source_fails(self):
        self.prepare()
        (self.stage / 'unexpected.swift').write_text('new source')
        self.assertNotEqual(self.run_stage('verify').returncode, 0)

    def test_xcode_can_create_empty_metadata_directories_only(self):
        workspace = 'apps/apple/FrankenTerm.xcodeproj/project.xcworkspace/xcshareddata/swiftpm'
        (self.source / workspace).mkdir(parents=True)
        (self.source / 'apps/apple/FrankenTermKit').mkdir()
        self.prepare()
        (self.stage / workspace / 'configuration').mkdir()
        for package in ('FrankenTermKit', 'FrankenTermSSH', 'FrankenTermTerminal'):
            (self.stage / 'apps/apple' / package / '.swiftpm/xcode').mkdir(parents=True)
        self.assertEqual(self.run_stage('verify').returncode, 0)
        (self.stage / workspace / 'configuration/mirrors.json').write_text('{}')
        self.assertNotEqual(self.run_stage('verify').returncode, 0)

    def test_link_at_a_metadata_directory_is_rejected(self):
        self.prepare()
        (self.stage / 'apps/apple/FrankenTermSSH/.swiftpm').symlink_to(self.base)
        self.assertNotEqual(self.run_stage('verify').returncode, 0)

    def test_changed_mode_fails(self):
        self.prepare()
        (self.stage / 'input.swift').chmod(0o700)
        self.assertNotEqual(self.run_stage('verify').returncode, 0)

    def test_retargeted_link_fails(self):
        self.prepare()
        (self.stage / 'alias').rename(self.base / 'retained-alias')
        (self.stage / 'alias').symlink_to('./input.swift')
        self.assertNotEqual(self.run_stage('verify').returncode, 0)

    def test_nested_stage_is_refused_before_copy(self):
        self.stage = self.source / 'nested'
        self.assertNotEqual(self.run_stage('prepare').returncode, 0)
        self.assertFalse(self.stage.exists())


class SigningJobStatusTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.read_status = staticmethod(runpy.run_path(str(SIGNING_SCRIPT))['signing_exit_status'])

    def test_signaled_job_preserves_the_signal_in_its_exit_status(self):
        report = 'service = {\n\tstate = not running\n\tlast terminating signal = Terminated: 15\n}\n'
        self.assertEqual(self.read_status(report), (143, 15))

    def test_normal_success_and_failure_keep_the_child_exit_code(self):
        for code in (0, 7):
            with self.subTest(code=code):
                report = f'service = {{\n\tstate = exited\n\tlast exit code = {code}\n}}\n'
                self.assertEqual(self.read_status(report), (code, None))

    def test_running_or_never_started_job_has_no_exit_result(self):
        running = ('service = {\n\tstate = running\n\tlast exit code = 0\n'
                   '\tresource coalition = {\n\t\tstate = exited\n\t}\n}\n')
        waiting = 'service = {\n\tstate = not running\n\tlast exit code = (never exited)\n}\n'
        self.assertIsNone(self.read_status(running))
        self.assertIsNone(self.read_status(waiting))


if __name__ == '__main__':
    unittest.main()
