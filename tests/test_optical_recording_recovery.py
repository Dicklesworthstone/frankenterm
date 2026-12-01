"""Real local QR raster/movie tests. Run with Python, Pillow, zxing-cpp, av and Node."""
import hashlib
import json
from pathlib import Path
import subprocess
import tempfile
import unittest

try:
    import av
    import zxingcpp
    from PIL import Image
except ImportError:
    av = zxingcpp = Image = None

REPO = Path(__file__).resolve().parents[1]
FIXTURES = REPO / "fixtures" / "ios-airgap"


def qr_frame(text):
    code = zxingcpp.create_barcode(text, zxingcpp.BarcodeFormat.QRCode)
    matrix = memoryview(zxingcpp.write_barcode_to_image(code, scale=4, add_quiet_zones=True))
    height, width = matrix.shape
    qr = Image.frombytes("L", (width, height), matrix.tobytes())
    canvas = Image.new("L", (512, 512), 255)
    canvas.paste(qr, ((512 - width) // 2, (512 - height) // 2))
    return canvas


def save_animation(path, frames):
    frames[0].save(path, format="PNG", save_all=True, append_images=frames[1:], duration=100, loop=0)


def save_movie(path, frames):
    with av.open(str(path), "w") as output:
        video = output.add_stream("libx264", rate=10)
        video.width, video.height = frames[0].size
        video.pix_fmt = "yuv420p"
        for frame in frames:
            for packet in video.encode(av.VideoFrame.from_image(frame)):
                output.mux(packet)
        for packet in video.encode():
            output.mux(packet)


@unittest.skipUnless(zxingcpp, "recording test needs Pillow, zxing-cpp and av")
class OpticalRecordingTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.symbols = (FIXTURES / "ftqr1-repair-symbols.txt").read_text("ascii").splitlines()
        cls.frames = [qr_frame(text) for text in cls.symbols]
        vectors = json.loads((FIXTURES / "ftag-v1-code-vectors.json").read_text())["vectors"]
        cls.vector = next(v for v in vectors if v["name"] == "code-v1-codec-0")

    def run_cli(self, *args, ok=True):
        result = subprocess.run(["node", REPO / "scripts/recover-qr-checkpoints.mjs", *args],
                                capture_output=True, text=True, timeout=30)
        self.assertEqual(result.returncode, 0 if ok else 1, result.stderr)
        return result.stderr

    def test_combine_still_animation_and_compressed_video_with_a_saved_checkpoint(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            self.frames[0].save(root / "still.png")
            # The code image is separate from ciphertext. It must never become
            # an equation or an unlock credential in saved progress.
            save_animation(root / "first.apng", [qr_frame("FTCODE1:unrelated:private")] + self.frames[1::2])
            save_movie(root / "second.mp4", self.frames[2::2])
            self.run_cli("--save-progress", root / "partial.ftqrprogress",
                         "--recording", root / "still.png", "--recording", root / "first.apng")
            partial = (root / "partial.ftqrprogress").read_bytes()
            self.assertTrue(partial.startswith(b"FTDC"))
            self.assertNotIn(b"private", partial)
            self.run_cli("--output", root / "result.ftairgap", "--recording", root / "second.mp4",
                         root / "partial.ftqrprogress")
            result = (root / "result.ftairgap").read_bytes()
            self.assertEqual(len(result), self.vector["envelope_length"])
            self.assertEqual(hashlib.sha256(result).hexdigest(), self.vector["envelope_sha256"])

    def test_sender_repair_animation_completes_an_interrupted_scan(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            original = root / "reference.ftairgap"
            partial = root / "camera.ftqrprogress"
            animation = root / "repair.apng"
            self.run_cli("--output", original, "--frames", FIXTURES / "ftqr1-repair-symbols.txt")
            save_animation(root / "first.apng", self.frames[:8])
            self.run_cli("--save-progress", partial, "--recording", root / "first.apng")
            self.run_cli("--repair-apng", animation, "--source", original, partial)
            with Image.open(animation) as image:
                self.assertEqual(image.n_frames, 9)
            expected_animation = animation.read_bytes()
            self.run_cli("--repair-apng", animation, "--source", original, partial, ok=False)
            self.assertEqual(animation.read_bytes(), expected_animation)
            self.run_cli("--output", root / "repaired.ftairgap", partial, "--recording", animation)
            self.assertEqual((root / "repaired.ftairgap").read_bytes(), original.read_bytes())

    def test_late_foreign_symbol_and_non_ciphertext_recordings_never_publish(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            fields = self.symbols[0].split("/")
            fields[1] = "EE" * 16
            save_animation(root / "mixed.apng", self.frames + [qr_frame("/".join(fields))])
            target = root / "result.ftairgap"
            error = self.run_cli("--output", target, "--recording", root / "mixed.apng", ok=False)
            self.assertIn("different transfers", error)
            self.assertFalse(target.exists())
            qr_frame("FTCODE1:unrelated:private").save(root / "other.jpg")
            error = self.run_cli("--save-progress", target, "--recording", root / "other.jpg", ok=False)
            self.assertNotIn("private", error)
            self.assertIn("no FTQR1", error)
            self.assertFalse(target.exists())


if __name__ == "__main__":
    unittest.main()
