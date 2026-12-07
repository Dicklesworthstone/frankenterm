"""Exercise the repair writer's PNG frames with the actual recording reader."""
import io
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from zipfile import ZIP_STORED, ZipFile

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
    @unittest.skipUnless(zxingcpp, "page-set round trip needs Pillow and zxing-cpp")
    def test_large_request_exports_playable_pages_and_recovers_exact_ciphertext(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            def run(*args, success=True):
                result = subprocess.run(["node", ROOT / "scripts/recover-qr-checkpoints.mjs", *args],
                                        capture_output=True, timeout=120)
                self.assertEqual(result.returncode == 0, success, result.stderr)
                return result

            source, frames = root / "original.ftairgap", root / "frames.txt"
            data = bytearray((index * 31 + (index >> 8)) & 255 for index in range(2 * 32768 + 74))
            data[:8] = b"FTAG\x01\x01\x00\x00"
            data[24:28] = (len(data) - 58).to_bytes(4, "big")
            data[28:30] = (28).to_bytes(2, "big")
            source.write_bytes(data)
            run("--repair-frames", frames, "--source", source)
            all_symbols = frames.read_text("ascii").splitlines()
            self.assertEqual(len(all_symbols), 259)
            frames.write_text(all_symbols[0] + "\n", "ascii")
            progress, request = root / "scan.ftqrprogress", root / "request.txt"
            run("--save-progress", progress, "--frames", frames)
            run("--request-all-text", request, progress)
            args = ["--source", source, "--request-file", request]
            refused = root / "too-large.apng"
            self.assertIn(b"258 symbols", run("--repair-apng", refused, *args, success=False).stderr)
            self.assertFalse(refused.exists())
            bundle, recovered = root / "pages.zip", root / "recovered.ftairgap"
            run("--repair-apng-set", bundle, *args)
            recordings = []
            with ZipFile(bundle) as archive:
                self.assertEqual(archive.namelist(), ["Page-001.apng", "Page-002.apng", "Page-003.apng"])
                for member, count in zip(archive.infolist(), [128, 129, 1]):
                    self.assertEqual(member.compress_type, ZIP_STORED)
                    page = root / member.filename
                    page.write_bytes(archive.read(member))
                    with Image.open(page) as animation:
                        self.assertEqual(animation.n_frames, count)
                    recordings.extend(["--recording", page])
            run("--output", recovered, progress, *recordings)
            self.assertEqual(recovered.read_bytes(), data)
            direct = root / "direct.ftairgap"
            run("--output", direct, progress, "--recording", bundle)
            self.assertEqual(direct.read_bytes(), data)

            # This is a genuine QR for page 3 relabeled as page 2. Reject the
            # mismatch even in save-progress mode, where full rank is optional.
            mislabeled = root / "wrong-page.zip"
            with ZipFile(mislabeled, "w") as archive:
                archive.write(root / "Page-003.apng", "Page-002.apng")
            rejected = root / "bad.ftqrprogress"
            self.assertIn(b"does not belong", run("--save-progress", rejected, "--recording",
                                                  mislabeled, success=False).stderr)
            self.assertFalse(rejected.exists())

    @unittest.skipUnless(zxingcpp, "recording input needs zxing-cpp")
    def test_page_set_rejects_unexpected_entries_before_decoding(self):
        from zipfile import ZIP_DEFLATED
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            for name, compression in [("../Page-001.apng", ZIP_STORED), ("Page-129.apng", ZIP_STORED),
                                      ("Page-001.apng", ZIP_DEFLATED)]:
                with self.subTest(name=name, compression=compression):
                    archive = root / "bad.zip"
                    with ZipFile(archive, "w", compression=compression) as bundle:
                        bundle.writestr(name, b"unrelated file")
                    result = subprocess.run([sys.executable, READER, archive], capture_output=True, timeout=20)
                    self.assertNotEqual(result.returncode, 0)
                    self.assertIn(b"Invalid or repeated page", result.stderr)
                    self.assertEqual(result.stdout, b"")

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
