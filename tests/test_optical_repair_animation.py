"""Exercise the repair writer's PNG frames with the actual recording reader."""
import io
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

try:
    import zxingcpp
    from PIL import Image, ImageChops
except ImportError:
    zxingcpp = None

ROOT = Path(__file__).resolve().parents[1]
WRITER = ROOT / "scripts" / "write-optical-repair.py"
READER = ROOT / "scripts" / "read-optical-recording.py"
SYMBOLS = (ROOT / "fixtures" / "ios-airgap" / "ftqr1-repair-symbols.txt").read_bytes().splitlines()


def render(payload):
    return subprocess.run([sys.executable, WRITER], input=payload, capture_output=True, timeout=20)


class RepairAnimationTests(unittest.TestCase):
    def test_refuses_non_ciphertext_and_excess_input_before_writing(self):
        invalid = [b"", b"FTCODE1:never-print-this", b"FTQR1/garbage", SYMBOLS[0] + b" ",
                   SYMBOLS[0] + b"\xff", b"FTQR1/" + b"A" * 2043, b"\n".join([SYMBOLS[0]] * 257)]
        for bad in invalid:
            with self.subTest(length=len(bad)):
                payload = SYMBOLS[0] + b"\n" + bad if bad else bad
                result = render(payload)
                self.assertNotEqual(result.returncode, 0)
                self.assertEqual(result.stdout, b"")
                self.assertNotIn(b"never-print-this", result.stderr)

    @unittest.skipUnless(zxingcpp, "optical round trip needs Pillow and zxing-cpp")
    def test_two_way_repair_with_only_a_request_photo_crossing_back_to_sender(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            def run(*args, payload=None, success=True):
                result = subprocess.run(["node", ROOT / "scripts" / "recover-qr-checkpoints.mjs", *args],
                                        input=payload, capture_output=True, timeout=30)
                self.assertEqual(result.returncode == 0, success, result.stderr)
            source, partial = root / "sender.ftairgap", root / "receiver.ftqrprogress"
            request, answer = root / "request.png", root / "answer.apng"
            result = root / "received.ftairgap"
            run("--output", source, "--frames", "-", payload=b"\n".join(SYMBOLS))
            run("--save-progress", partial, "--frames", "-", payload=b"\n".join(SYMBOLS[:8]))
            run("--request-qr", request, partial)
            run("--repair-apng", answer, "--source", source, "--request-image", request)
            with Image.open(answer) as animation:
                self.assertEqual(animation.n_frames, 9)
                slots = []
                for index in range(animation.n_frames):
                    animation.seek(index)
                    dwell = round(animation.info["duration"] / 200)
                    self.assertGreaterEqual(dwell, 1)
                    slots.extend([index] * dwell)
                self.assertEqual(len(slots), 11)
                for stride in range(2, 11):
                    for start in range(stride):
                        observed = {slots[(start + step * stride) % len(slots)] for step in range(len(slots))}
                        self.assertEqual(observed, set(range(9)))
            run("--output", result, partial, "--recording", answer)
            self.assertEqual(result.read_bytes(), source.read_bytes())
            run("--save-progress", root / "bad.ftqrprogress", "--recording", request, success=False)
            run("--repair-apng", root / "bad.apng", "--source", source, "--request-image", answer, success=False)

    @unittest.skipUnless(zxingcpp, "render and decode need Pillow and zxing-cpp")
    def test_still_and_looping_animation_recover_each_original_wire_symbol(self):
        for count in (1, len(SYMBOLS)):
            with self.subTest(count=count), tempfile.TemporaryDirectory() as tmp:
                frames = SYMBOLS[:count]
                result = render(b"\r\n".join(frames))
                self.assertEqual(result.returncode, 0, result.stderr)
                with Image.open(io.BytesIO(result.stdout), formats=["PNG"]) as image:
                    self.assertEqual(image.n_frames, count)
                    self.assertEqual(image.info["loop"], 0)
                    for index, text in enumerate(frames):
                        image.seek(index)
                        self.assertEqual(image.size, (1024, 1024))
                        self.assertEqual(image.info["duration"], 200)
                        raster = image.convert("L")
                        # Native version-22 profile: 105 modules of 9px, matching
                        # finder edges and at least 4 white modules on all sides.
                        self.assertEqual(ImageChops.invert(raster).getbbox(), (39, 39, 984, 984))
                        code, = zxingcpp.read_barcodes(raster, formats=zxingcpp.BarcodeFormat.QRCode)
                        self.assertEqual(code.ec_level, "Q")
                        self.assertEqual(code.bytes, text)
                path = Path(tmp) / "repair.apng"
                path.write_bytes(result.stdout)
                scan = subprocess.run([sys.executable, READER, path], capture_output=True, timeout=20)
                self.assertEqual(scan.returncode, 0, scan.stderr)
                self.assertEqual(scan.stdout.splitlines(), frames)


if __name__ == "__main__":
    unittest.main()
