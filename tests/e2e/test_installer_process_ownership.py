#!/usr/bin/env python3
"""Run the installer's Linux census against retained, proc-shaped files.

The production shell function and its embedded Python run unchanged. Only the
proc root is supplied through the installer's source-only test seam; no user
processes are started, stopped, or renamed. This is census behavior coverage,
not native process-lifecycle or activation qualification.
"""

import os
import pathlib
import http.server
import shutil
import ssl
import subprocess
import sys
import tempfile
import threading
import time
import unittest


INSTALLER = pathlib.Path(__file__).resolve().parents[2] / "install.sh"


@unittest.skipUnless(sys.platform.startswith("linux"), "Linux /proc census")
class InstallerProcessOwnership(unittest.TestCase):
    def setUp(self):
        # Keep the stock executable's path outside any FrankenTerm checkout or
        # directory named for the product. Retain every fixture for diagnosis.
        self.root = pathlib.Path(tempfile.mkdtemp(prefix="ft-census-", dir="/tmp"))
        self.proc = self.root / "proc"
        self.proc.mkdir()
        self.destination = self.root / "destination"
        self.destination.mkdir()
        self.next_pid = 100

    def add_process(self, executable, *, comm=None, invalid_exe=False):
        process = self.proc / str(self.next_pid)
        self.next_pid += 1
        process.mkdir()
        name = pathlib.Path(executable).name
        (process / "comm").write_text((comm or name[:15]) + "\n")
        if invalid_exe:
            # readlink fails with OSError, like inaccessible exe metadata.
            (process / "exe").mkdir()
        else:
            target = pathlib.Path(executable)
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_text("#!/bin/sh\nexit 0\n")
            target.chmod(0o755)
            (process / "exe").symlink_to(target)

    def environment(self):
        env = os.environ.copy()
        env.pop("FT_INSTALL_TEST_MUX_OWNERSHIP_STATE", None)
        env.pop("FT_INSTALL_TEST_FORCE_PS_CENSUS", None)
        env.update(
            FT_INSTALL_TEST_LIBRARY_ONLY="1",
            FT_INSTALL_TEST_ENABLE_RESOURCE_OVERRIDES="1",
            FT_INSTALL_TEST_PROC_ROOT=str(self.proc),
            DEST=str(self.destination),
        )
        return env

    def census(self):
        result = subprocess.run(
            [
                "bash", "-c",
                'source "$1"; installer_mux_ownership_state',
                "installer-census-test", str(INSTALLER),
            ],
            env=self.environment(), capture_output=True, text=True, timeout=10,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        return result.stdout.strip()

    def test_stock_wezterm_does_not_block_activation(self):
        self.add_process(self.root / "stock" / "wezterm-gui")
        self.add_process(self.root / "stock" / "wezterm-mux-server")
        self.assertEqual(self.census(), "inactive")

    def test_frankenterm_process_blocks_activation(self):
        self.add_process(self.root / "owned" / "frankenterm-gui")
        self.assertEqual(self.census(), "active")

    def test_pre_rebrand_process_under_destination_blocks_activation(self):
        self.add_process(self.destination / "wezterm-mux-server")
        self.assertEqual(self.census(), "active")

    def test_pre_rebrand_process_under_frankenterm_path_blocks_activation(self):
        self.add_process(self.root / "FrankenTerm" / "wezterm-gui")
        self.assertEqual(self.census(), "active")

    def test_truncated_executable_identity_remains_ambiguous(self):
        self.add_process(self.root / "unknown" / "frankenterm-mux")
        self.assertEqual(self.census(), "ambiguous")

    def test_recognized_name_with_unknown_executable_remains_ambiguous(self):
        self.add_process(self.root / "unknown" / "renamed-gui", comm="frankenterm-gui")
        self.assertEqual(self.census(), "ambiguous")

    def test_unreadable_executable_identity_remains_ambiguous(self):
        self.add_process(self.root / "unknown" / "wezterm-gui", invalid_exe=True)
        self.assertEqual(self.census(), "ambiguous")

    def test_stock_process_does_not_clear_an_ambiguous_process(self):
        self.add_process(self.root / "unknown" / "frankenterm-mux")
        self.add_process(self.root / "stock" / "wezterm-gui")
        self.assertEqual(self.census(), "ambiguous")

    def test_active_process_takes_precedence_over_ambiguity(self):
        self.add_process(self.root / "unknown" / "frankenterm-mux")
        self.add_process(self.root / "owned" / "frankenterm-pty-guardian")
        self.assertEqual(self.census(), "active")

    def test_unrelated_executable_metadata_is_not_needed(self):
        self.add_process(self.root / "unrelated" / "sleep", invalid_exe=True)
        self.assertEqual(self.census(), "inactive")

    def test_unavailable_proc_root_remains_ambiguous(self):
        self.proc = self.root / "missing-proc"
        self.assertEqual(self.census(), "ambiguous")

    def test_executing_installer_rejects_the_source_only_override(self):
        result = subprocess.run(
            ["bash", str(INSTALLER), "--help"],
            env=self.environment(), capture_output=True, text=True, timeout=10,
        )
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("requires sourcing from an isolated test shell", result.stderr)


@unittest.skipUnless(os.name == "posix", "POSIX installer process probes")
class InstallerCandidateVerification(unittest.TestCase):
    """Exercise the actual --verify block against owned candidate processes.

    ft-xxfwy.4: a pending candidate must pass the same bounded health contract
    as an activated generation, without accidentally executing the old DEST.
    These are installer behavior tests, not signed-release qualification.
    """

    def setUp(self):
        self.root = pathlib.Path(tempfile.mkdtemp(prefix="ft-verify-", dir="/tmp"))
        self.destination = self.root / "old destination"
        self.candidate = self.root / "pending candidate"
        self.destination.mkdir()
        self.candidate.mkdir()
        self.log = self.root / "candidate-calls.log"
        self.child_pid = self.root / "child.pid"
        self.report = self.root / "ft-doctor.json"
        source = INSTALLER.read_text()
        start = source.index('if [ "$VERIFY" -eq 1 ]; then')
        end = source.index("\n# The candidate manifest came", start)
        self.verify_block = source[start:end]
        program = "#!" + sys.executable + "\n" + r'''
import os, pathlib, subprocess, sys, time

role = pathlib.Path(sys.argv[0]).name
mode = os.environ["FT_INSTALL_TEST_VERIFY_MODE"]
with open(os.environ["FT_INSTALL_TEST_VERIFY_LOG"], "a") as log:
    log.write(role + " " + " ".join(sys.argv[1:]) + "\n")
if sys.argv[1:] == ["--version"]:
    if mode == "bad-mux-version" and role == "frankenterm-mux-server":
        raise SystemExit(7)
    if mode == "hang-version" and role == "ft":
        time.sleep(60)
    print(role + " 0.0.0-test")
elif role == "ft" and sys.argv[1:] == ["doctor", "--json"]:
    if mode == "nonzero":
        print('{"ok":true}')
        raise SystemExit(9)
    elif mode == "hang":
        time.sleep(60)
    elif mode == "inherited-pipe":
        child = subprocess.Popen([sys.executable, "-c", "import time; time.sleep(60)"])
        pathlib.Path(os.environ["FT_INSTALL_TEST_VERIFY_CHILD"]).write_text(str(child.pid))
    elif mode == "oversized":
        print('{"ok":true,"detail":"' + "x" * (1024 * 1024) + '"}')
        raise SystemExit(0)
    elif mode == "stderr":
        sys.stderr.write("private candidate diagnostic\n" * 100_000)
    elif mode == "stdin":
        if sys.stdin.read():
            raise SystemExit(10)
    reports = {
        "not-ok": '{"ok":false}', "null": 'null', "array": '[]',
        "missing-ok": '{}', "truthy-ok": '{"ok":1}',
        "malformed": '{"ok":true', "trailing": '{"ok":true} {"ok":true}',
    }
    print(reports.get(mode, '{"ok":true,"candidate":"pending"}'))
else:
    raise SystemExit(11)
'''
        for name in ("ft", "frankenterm-mux-server", "frankenterm-pty-guardian"):
            executable = self.candidate / name
            executable.write_text(program)
            executable.chmod(0o755)
            old = self.destination / name
            old.write_text("#!/bin/sh\necho old-generation-must-not-run >&2\nexit 99\n")
            old.chmod(0o755)

    def environment(self, mode):
        env = os.environ.copy()
        env.pop("FT_INSTALL_TEST_ACTIVATION_READINESS_FAIL", None)
        env.pop("FT_INSTALL_TEST_PROBE_TIMEOUT_SECONDS", None)
        env.update(
            FT_INSTALL_TEST_LIBRARY_ONLY="1",
            FT_INSTALL_TEST_ENABLE_RESOURCE_OVERRIDES="1",
            FT_INSTALL_TEST_VERIFY_MODE=mode,
            FT_INSTALL_TEST_VERIFY_LOG=str(self.log),
            FT_INSTALL_TEST_VERIFY_CHILD=str(self.child_pid),
        )
        return env

    def verify(self, mode="healthy", pending=True):
        script = '''source "$1"
DEST="$2"
PUBLISHED_PROCESS_FAMILY_ROOT="$3"
TMP="$4"
PENDING_PROCESS_FAMILY_GENERATION="$5"
VERIFY=1
QUIET=1
HAS_GUM=0
''' + self.verify_block
        return subprocess.run(
            ["bash", "-c", script, "installer-verify-test", str(INSTALLER),
             str(self.destination), str(self.candidate), str(self.root),
             "pending-generation" if pending else ""],
            env=self.environment(mode), input="unconsumed installer input\n",
            capture_output=True, text=True, timeout=20,
        )

    def test_healthy_pending_candidate_probes_every_role_by_immutable_path(self):
        result = self.verify()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.report.read_text(), '{"ok":true,"candidate":"pending"}\n')
        self.assertEqual(self.log.read_text().splitlines(), [
            "ft --version", "frankenterm-mux-server --version",
            "frankenterm-pty-guardian --version", "ft doctor --json",
        ])
        self.assertNotIn("old-generation", result.stderr)

    def test_activated_candidate_still_uses_immutable_path(self):
        result = self.verify(pending=False)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn('"candidate":"pending"', self.report.read_text())

    def test_unsuccessful_and_nonobject_health_reports_are_rejected(self):
        for mode in ("not-ok", "null", "array", "missing-ok", "truthy-ok",
                     "malformed", "trailing", "nonzero"):
            with self.subTest(mode=mode):
                result = self.verify(mode)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("installation verification did not pass", result.stderr)
                self.assertEqual(self.report.read_bytes(), b"", "failed payload must not be published")

    def test_unhealthy_mux_prevents_the_doctor_probe(self):
        result = self.verify("bad-mux-version")
        self.assertNotEqual(result.returncode, 0)
        self.assertNotIn("doctor --json", self.log.read_text())
        self.assertEqual(self.report.read_bytes(), b"")

    def test_silent_and_version_hangs_respect_the_shared_deadline(self):
        for mode in ("hang", "hang-version"):
            with self.subTest(mode=mode):
                # Use the production 10-second budget, with a 20-second outer
                # watchdog and 60-second fixture. This checks cancellation,
                # not Python-startup performance on a shared, busy test host.
                result = self.verify(mode)
                self.assertNotEqual(result.returncode, 0)
                self.assertEqual(self.report.read_bytes(), b"")

    def test_child_holding_stdout_cannot_keep_the_installer_waiting(self):
        result = self.verify("inherited-pipe")
        self.assertNotEqual(result.returncode, 0)
        self.assertTrue(self.child_pid.exists(), "the owned descendant must actually start")
        self.assertEqual(self.report.read_bytes(), b"")

    def test_output_budget_is_enforced_before_any_report_is_written(self):
        result = self.verify("oversized")
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(self.report.read_bytes(), b"")
        self.assertLess(len(result.stderr), 1024)

    def test_noisy_stderr_and_inherited_stdin_do_not_escape_probe_ownership(self):
        for mode in ("stderr", "stdin"):
            with self.subTest(mode=mode):
                result = self.verify(mode)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(result.stderr, "")
                self.assertLess(self.report.stat().st_size, 1024)

    def test_activation_default_remains_silent_and_probes_dest(self):
        result = subprocess.run(
            ["bash", "-c", 'source "$1"; DEST="$2"; probe_activated_process_family',
             "installer-probe-test", str(INSTALLER), str(self.candidate)],
            env=self.environment("healthy"), capture_output=True, text=True, timeout=20,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, "")
        self.assertIn("ft doctor --json", self.log.read_text())


@unittest.skipUnless(os.name == "posix", "POSIX installer archive staging")
class InstallerArchiveSelection(unittest.TestCase):
    """A failed binary download must not become a source installation.

    Run the production staging function with a controlled transport, including
    a partial destination on failure. The existing generation and selector are
    independent sentinels; none of these cases may publish or activate bytes.
    """

    def setUp(self):
        self.root = pathlib.Path(tempfile.mkdtemp(prefix="ft-archive-", dir="/tmp"))
        self.destination = self.root / "installed"
        self.generation = self.destination / "generation"
        self.generation.mkdir(parents=True)
        for role in ("ft", "frankenterm-mux-server", "frankenterm-pty-guardian"):
            (self.generation / role).write_bytes(b"retained installed generation\n")
        self.selector = self.destination / "current"
        self.selector.symlink_to("generation")
        self.stage = self.root / "stage"
        self.stage.mkdir(mode=0o700)
        self.calls = self.root / "download.log"
        self.archive_name = "ft-linux-amd64.tar.xz"

    def prepare(self, *, status=0, url="https://fixture.invalid/release.tar.xz",
                source=False, offline=""):
        script = r'''source "$1"
TMP="$2" DEST="$3" URL="$4" FROM_SOURCE="$5" OFFLINE_TARBALL="$6"
TAR=ft-linux-amd64.tar.xz QUIET=1 HAS_GUM=0
CHECKSUM=0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef
CHECKSUM_URL=https://fixture.invalid/release.sha256
MINISIGN_SIGNATURE_URL=https://fixture.invalid/release.minisig
download_https_bounded() {
  printf '%s\n' "$@" >> "$FT_TEST_DOWNLOAD_LOG"
  printf 'fixture archive bytes\n' > "$2"
  return "$FT_TEST_DOWNLOAD_STATUS"
}
run_with_spinner() { shift; "$@"; }
prepare_process_family_archive || exit 1
printf 'admitted:%s\n' "$FROM_SOURCE"
'''
        env = os.environ.copy()
        env.update(
            FT_INSTALL_TEST_LIBRARY_ONLY="1",
            FT_TEST_DOWNLOAD_LOG=str(self.calls),
            FT_TEST_DOWNLOAD_STATUS=str(status),
        )
        result = subprocess.run(
            ["bash", "-c", script, "installer-archive-test", str(INSTALLER),
             str(self.stage), str(self.destination), url, "1" if source else "0",
             str(offline)],
            env=env, capture_output=True, text=True, timeout=10,
        )
        self.assertEqual(os.readlink(self.selector), "generation")
        self.assertEqual(sorted(p.name for p in self.destination.iterdir()),
                         ["current", "generation"])
        for role in ("ft", "frankenterm-mux-server", "frankenterm-pty-guardian"):
            self.assertEqual((self.generation / role).read_bytes(),
                             b"retained installed generation\n")
        return result

    def test_failed_release_download_never_admits_source_or_partial_bytes(self):
        # HTTP failure, timeout, byte-limit refusal, and a generic transport
        # rejection all leave partial bytes staged and must stop before build
        # or archive verification/extraction can be admitted.
        for status in (22, 28, 63, 1):
            with self.subTest(status=status):
                result = self.prepare(status=status)
                self.assertEqual(result.returncode, 1, result.stderr)
                self.assertEqual(result.stdout, "")
                self.assertIn("Release archive download failed", result.stderr)
                self.assertIn("--from-source explicitly", result.stderr)
                self.assertEqual((self.stage / self.archive_name).read_bytes(),
                                 b"fixture archive bytes\n")

    def test_missing_archive_url_fails_before_transfer(self):
        result = self.prepare(url="")
        self.assertEqual(result.returncode, 1)
        self.assertEqual(result.stdout, "")
        self.assertIn("No release archive URL was resolved", result.stderr)
        self.assertFalse(self.calls.exists())
        self.assertFalse((self.stage / self.archive_name).exists())

    def test_successful_archive_retains_binary_verification_path(self):
        result = self.prepare()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, "admitted:0\n")
        self.assertEqual(self.calls.read_text().splitlines(), [
            "https://fixture.invalid/release.tar.xz", str(self.stage / self.archive_name),
            "1073741824", "300", "1", "268435456",
        ])

    def test_source_choice_does_not_require_or_download_a_release_archive(self):
        result = self.prepare(source=True, url="")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, "admitted:1\n")
        self.assertFalse(self.calls.exists())

    def test_offline_archive_is_staged_without_network(self):
        archive = self.root / self.archive_name
        archive.write_bytes(b"offline archive bytes\n")
        result = self.prepare(offline=archive, url="")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, "admitted:0\n")
        self.assertFalse(self.calls.exists())
        self.assertEqual((self.stage / self.archive_name).read_bytes(),
                         b"offline archive bytes\n")

    def test_unreadable_offline_archive_is_not_replaced_with_source(self):
        result = self.prepare(offline=self.root / "missing.tar.xz", url="")
        self.assertEqual(result.returncode, 1)
        self.assertEqual(result.stdout, "")
        self.assertFalse(self.calls.exists())
        self.assertIn("Offline archive is not one stable bounded", result.stderr)


@unittest.skipUnless(
    os.name == "posix" and shutil.which("curl") and shutil.which("openssl"),
    "POSIX descriptor-backed downloads require curl and openssl",
)
class InstallerDownloadRetry(unittest.TestCase):
    """Exercise real curl retries against an owned HTTPS server.

    A first response stalls after writing a partial body. The next response
    succeeds, so checksum input must contain only the complete final body.
    The certificate is trusted explicitly; the production HTTPS policy and
    descriptor-pinned download function run without a mocked transport.
    """

    @classmethod
    def setUpClass(cls):
        cls.tls_root = pathlib.Path(tempfile.mkdtemp(prefix="ft-download-tls-", dir="/tmp"))
        cls.certificate = cls.tls_root / "certificate.pem"
        key = cls.tls_root / "key.pem"
        config = cls.tls_root / "openssl.cnf"
        config.write_text("""[req]
distinguished_name = name
x509_extensions = extensions
prompt = no
[name]
CN = localhost
[extensions]
basicConstraints = critical,CA:TRUE
keyUsage = critical,digitalSignature,keyEncipherment,keyCertSign
subjectAltName = IP:127.0.0.1
""")
        subprocess.run(
            ["openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes",
             "-days", "1", "-keyout", str(key), "-out", str(cls.certificate),
             "-config", str(config)],
            check=True, capture_output=True, timeout=30,
        )
        cls.context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        cls.context.load_cert_chain(str(cls.certificate), str(key))

    def setUp(self):
        self.root = pathlib.Path(tempfile.mkdtemp(prefix="ft-download-", dir="/tmp"))
        self.output = self.root / "release.tar.xz"
        self.retained = self.root / "retained-partial.tar.xz"
        self.victim = self.root / "unrelated.txt"
        self.victim.write_bytes(b"unrelated retained file\n")
        # curl reads this empty, fixture-owned configuration rather than the
        # operator's optional ~/.curlrc.
        (self.root / ".curlrc").write_text("")
        self.payload = b"complete release archive\n" * 4096
        self.partial = b"discarded incomplete attempt\n" * 2048
        self.requests = 0
        self.release_first_response = threading.Event()
        self.replace_output = False
        self.replacement_done = threading.Event()
        fixture = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def do_GET(self):
                fixture.requests += 1
                attempt = fixture.requests
                self.send_response(200)
                self.send_header("Content-Length", str(len(fixture.payload)))
                self.send_header("Connection", "close")
                self.end_headers()
                if attempt == 1:
                    self.wfile.write(fixture.partial)
                    self.wfile.flush()
                    if fixture.replace_output:
                        deadline = time.monotonic() + 2
                        while time.monotonic() < deadline:
                            if fixture.output.exists() and fixture.output.stat().st_size:
                                fixture.output.rename(fixture.retained)
                                fixture.output.symlink_to(fixture.victim)
                                fixture.replacement_done.set()
                                break
                            time.sleep(0.01)
                    fixture.release_first_response.wait(10)
                else:
                    self.wfile.write(fixture.payload)
                    self.wfile.flush()

            def log_message(self, *_args):
                pass

        self.server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.server.socket = self.context.wrap_socket(self.server.socket, server_side=True)
        self.server_thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.server_thread.start()

    def tearDown(self):
        self.release_first_response.set()
        self.server.shutdown()
        self.server.server_close()
        self.server_thread.join(timeout=5)

    def download(self, retry):
        env = os.environ.copy()
        env.update(
            FT_INSTALL_TEST_LIBRARY_ONLY="1",
            CURL_CA_BUNDLE=str(self.certificate),
            CURL_HOME=str(self.root),
            NO_PROXY="127.0.0.1",
            no_proxy="127.0.0.1",
        )
        return subprocess.run(
            ["bash", "-c", r'''source "$1"
PROXY_ARGS=() QUIET=1
download_https_bounded "$2" "$3" 1048576 1 "$4"
''', "installer-download-test", str(INSTALLER),
             f"https://127.0.0.1:{self.server.server_port}/archive", str(self.output),
             str(retry)],
            env=env, capture_output=True, text=True, timeout=20,
        )

    def test_timeout_retry_discards_partial_body_before_checksum(self):
        result = self.download(1)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.requests, 2, "a real partial-body retry must occur")
        self.assertEqual(self.output.read_bytes(), self.payload)
        self.assertEqual(result.stdout, "")

    def test_disabled_retry_retains_partial_bytes_and_refuses_success(self):
        result = self.download(0)
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(self.requests, 1)
        self.assertEqual(self.output.read_bytes(), self.partial)

    def test_retry_cannot_follow_replaced_download_path(self):
        self.replace_output = True
        result = self.download(1)
        self.assertTrue(self.replacement_done.is_set(), "replace after an actual partial write")
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(self.requests, 2)
        self.assertTrue(self.output.is_symlink())
        self.assertEqual(self.victim.read_bytes(), b"unrelated retained file\n")
        self.assertEqual(self.retained.read_bytes(), self.payload)


if __name__ == "__main__":
    unittest.main()
