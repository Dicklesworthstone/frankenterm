"""Production Swift mux effect boundaries over an independent libssh channel.

The Swift protocol oracle checks every resize/input sink and read-only viewing
progress. The server independently verifies public-key authentication, one exec
channel, no PTY/shell, no raw input, and complete connection retirement.
"""
import base64
import hashlib
import importlib.util
import os
from pathlib import Path
import sys
import unittest

from cryptography.hazmat.primitives.asymmetric import ed25519

NATIVE_LIBRARY, TEST_BUNDLE = sys.argv[1:3]
sys.argv = [sys.argv[0], NATIVE_LIBRARY]
spec = importlib.util.spec_from_file_location(
    "native_observation_fixture", Path(__file__).resolve().parents[1] / "Native" / "test_native.py")
fixture = importlib.util.module_from_spec(spec)
spec.loader.exec_module(fixture)
SELECTOR = "FrankenTermSSHTests.MuxObservationTests/testLiveMuxAccessModeEffectBoundary"
IDENTITY_SELECTOR = "FrankenTermSSHTests.MuxObservationTests/testReconnectPreflightRequiresExactIdentityBeforeSelectionAndGeometry"
PREPARING_SELECTOR = "FrankenTermSSHTests.MuxObservationTests/testPreparingOutputAndPaletteCannotAdmitInputBeforeTheCompleteModelUpdate"
DISCOVERY_SELECTOR = "FrankenTermSSHTests.MuxObservationTests/testOnlyUnansweredOptionalDiscoveryFallsBackEarly"


class MuxObservationInteropTests(unittest.TestCase):
    def test_viewing_and_interactive_effect_boundaries(self):
        self.check_modes(SELECTOR, ["observe", "input-only", "input-refused", "interactive", "companion-oversize", "oversize", "input-only-oversize", "invalid-grid", "no-panes"])

    def test_exact_identity_reconnect_and_explicit_selection(self):
        self.check_modes(IDENTITY_SELECTOR, ["identity-same", "identity-moved", "identity-replaced", "identity-unavailable"])

    def test_preparatory_output_preserves_palette_order_and_input_barrier(self):
        self.check_modes(PREPARING_SELECTOR, ["preparing-output"])

    def test_default_mux_discovery_preserves_required_and_responding_channels(self):
        self.check_modes(DISCOVERY_SELECTOR, ["probe-optional", "probe-required", "probe-explicit", "probe-fragmented"])

    def check_modes(self, selector, modes):
        for mode in modes:
            with self.subTest(mode=mode):
                key = ed25519.Ed25519PrivateKey.from_private_bytes(bytes(range(32)))
                greeting = "immediate"
                if selector == DISCOVERY_SELECTOR:
                    greeting = "fragmented" if mode == "probe-fragmented" else "delayed"
                server = fixture.LoopbackServer(key, allow_exec=True, greeting=greeting)
                try:
                    env = dict(os.environ, FT_MUX_OBSERVATION_PORT=str(server.address[1]),
                        FT_MUX_OBSERVATION_HOSTKEY=base64.b64encode(server.host_blob).decode(),
                        FT_MUX_OBSERVATION_MODE=mode)
                    result = fixture.run_xctest(TEST_BUNDLE, selector, env)
                    output = result.stdout + result.stderr
                    self.assertEqual(result.returncode, 0, output[-18000:])
                    self.assertIn("Executed 1 test", output)
                    self.assertNotIn("skipped", output.lower())
                    self.assertEqual(server.accepted_connections, 1)
                    self.assertTrue(server.done.wait(2), "closed observer retained native channel work")
                    self.assertEqual(server.errors, [])
                    self.assertEqual([event[1] for event in server.events if event[0] == "authentication"], [0, 1])
                    effects = [event for event in server.events if event[0] in ["channel", "pty", "shell", "exec", "resize"]]
                    self.assertEqual([event[0] for event in effects], ["channel", "exec"])
                    command = effects[1][1]
                    if selector != DISCOVERY_SELECTOR:
                        self.assertEqual(command, b"fixture-mux-observe")
                    elif mode == "probe-explicit":
                        self.assertEqual(command, b"ft mobile attach --stdio --no-auto-start")
                    else:
                        # Pin the complete discovery script independently, including
                        # socket ownership checks and the single exec per relay.
                        self.assertEqual(hashlib.sha256(command).hexdigest(),
                            "219d7540826b60e7c213088a11cae8dd559f8092c21c5758dc8a37372d82e3c8")
                    self.assertEqual(server.received, b"", "Protocol effects bypassed the mux oracle into the SSH byte stream")
                finally:
                    server.close()


if __name__ == "__main__":
    unittest.main()
