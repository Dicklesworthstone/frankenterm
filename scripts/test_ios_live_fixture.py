"""Host-side isolation regressions. No personal SSH server or desktop required."""

import argparse
import json
import os
import socket
import subprocess
import sys
import unittest
from pathlib import Path
from unittest.mock import patch

if __package__:
    from . import ios_live_fixture as live
else:
    import ios_live_fixture as live


class IsolationTests(unittest.TestCase):
    mux_server = None

    def test_xctest_setup_stops_swapped_port_before_ssh(self):
        """Exercise both XCTest overrides, including their target membership."""
        if self.mux_server is None:
            self.skipTest("Supply --mux-server to run the Simulator regression")
        destination = "platform=iOS Simulator,id=" + os.environ["UDID"]
        tests = [
            "LiveSSHTerminalTests/testRestoredWorkspaceRunsARealShellRenderedThroughMetal",
            "TerminalSessionControllerTests/testChoosingAManualMachineOpensItsShellAndSwitchingBackKeepsIt",
        ]
        with live.fixture(self.mux_server, default_mux=True) as (env, _, root):
            env["TEST_RUNNER_FT_LIVE_SSH_PORT"] = env["TEST_RUNNER_FT_LIVE_SSH_DEFAULT_MUX_PORT"]
            log = root / "default.log"
            # The two pinned preflight connections may log their disconnect
            # asynchronously. Count every inbound connection, even before auth.
            self.assertEqual(log.read_bytes().count(b"Connection from "), 2)
            subprocess.run(["/bin/launchctl", "asuser", str(os.getuid()),
                            Path.home() / ".local/bin/ensure-simulator-audio-safe", "prepare"],
                           check=True, timeout=60)
            result = subprocess.run([
                "xcodebuild", "test-without-building", "-xctestrun", os.environ["XCTESTRUN"],
                "-jobs", "2", "-parallel-testing-enabled", "NO", "-destination", destination,
                "-collect-test-diagnostics", "never", "-resultBundlePath", root / "negative.xcresult",
                *["-only-testing:FrankenTermTests/" + test for test in tests],
            ], env=env, capture_output=True, check=False, timeout=240)
            self.assertEqual(log.read_bytes().count(b"Connection from "), 2,
                             "Swapped endpoint received a connection")
            self.assertEqual(result.returncode, 65, str(root))
            report = subprocess.run(["xcrun", "xcresulttool", "get", "test-results", "summary",
                                     "--path", root / "negative.xcresult"],
                                    capture_output=True, check=True, timeout=30)
            try:
                summary = json.loads(report.stdout)
            except (json.JSONDecodeError, UnicodeDecodeError) as error:
                self.fail(f"Unreadable XCTest result under {root}: {error}")
            self.assertEqual(summary["failedTests"], 2)
            failures = summary["testFailures"]
            self.assertCountEqual([item["testIdentifierString"] for item in failures],
                                  [test + "()" for test in tests])
            for item in failures:
                self.assertIn("Refusing unverified live SSH fixture", item["failureText"])

    def test_inherited_routes_are_never_certified(self):
        for key in ("FT_LIVE_SSH_PORT", "TEST_RUNNER_FT_LIVE_MUX_COMMAND",
                    "TEST_RUNNER_FT_LIVE_SSH_DEFAULT_MUX_PORT", "FT_LIVE_ISOLATION_SHA256"):
            with patch.dict(os.environ, {key: "stale"}):
                with self.assertRaises(RuntimeError):
                    live.runner_environment({})

    def test_default_port_requires_a_fresh_server(self):
        with self.assertRaises(ValueError), live.fixture(default_mux=True):
            self.fail("Accepted default mux without a server")

    def test_only_exact_private_loss_markers_are_allowed(self):
        root = Path("/private/tmp/ft-isolation-example")
        request = f"test ! -e {root}/files/result.nomux-AABBCCDD && {live.ATTACH}"
        self.assertFalse(live.allow_attach(root, request + "; printf unexpected"))
        self.assertFalse(live.allow_attach(root, request.replace("files/", "files/../")))
        self.assertFalse(live.allow_attach(root, request.replace("AABBCCDD", "anything")))
        self.assertFalse(live.allow_attach(root, request.replace("example", "other")))
        self.assertFalse(live.allow_attach(root, live.ATTACH + " --socket /tmp/other"))
        self.assertFalse(live.allow_attach(root, "ft mobile attach --stdio --no-auto-start"))
        self.assertFalse(live.allow_attach(root, ""))

    @unittest.skipUnless(sys.platform == "darwin", "Uses the macOS loopback sshd")
    def test_plain_server_never_dials_even_a_present_socket(self):
        with live.fixture() as (env, client, root), socket.socket(socket.AF_UNIX) as sentinel:
            self.assertEqual(root.stat().st_mode & 0o777, 0o700)
            self.assertNotIn(live.PREFIX + "FT_LIVE_MUX_COMMAND", env)
            sentinel.bind(str(root / "mux.sock"))
            sentinel.listen()
            sentinel.setblocking(False)
            for command in (live.ATTACH, "ft mobile attach --stdio --no-auto-start",
                            "exec nc -U " + str(root / "mux.sock"), "printf unexpected"):
                result = subprocess.run(["/usr/bin/ssh", *client[1:], command], input=b"", capture_output=True,
                                        check=False, timeout=10)
                self.assertEqual((result.returncode, result.stdout), (1, b""))
                with self.assertRaises(BlockingIOError):
                    sentinel.accept()
            result = subprocess.run(["/usr/bin/ssh", *client[1:], "-T"], check=True, capture_output=True, timeout=10,
                                    input=b'printf "%s\\n" "$HOME" "$FRANKENTERM_UNIX_SOCKET"\nexit\n')
            self.assertEqual(result.stdout.decode().splitlines(), [str(root), str(root / "empty.sock")])
            self.assertFalse((root / "empty.sock").exists())


if __name__ == "__main__":
    parser = argparse.ArgumentParser(add_help=False)
    parser.add_argument("--mux-server", type=Path)
    options, remaining = parser.parse_known_args()
    IsolationTests.mux_server = options.mux_server
    unittest.main(argv=[sys.argv[0], *remaining])
