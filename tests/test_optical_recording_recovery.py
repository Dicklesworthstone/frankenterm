"""Real local QR raster/movie tests. Run with Python, Pillow, zxing-cpp, av and Node."""
import hashlib
import importlib.util
import json
from pathlib import Path
import subprocess
import sys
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

    def test_request_photo_to_verified_mp4_recovers_only_the_missing_symbols(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            source, partial = root / "source.ftairgap", root / "scan.ftqrprogress"
            photo, movie, expected = root / "request.png", root / "response.mp4", root / "missing.txt"
            self.run_cli("--output", source, "--frames", FIXTURES / "ftqr1-repair-symbols.txt")
            (root / "first.txt").write_text("\n".join(self.symbols[:8]))
            self.run_cli("--save-progress", partial, "--frames", root / "first.txt")
            self.run_cli("--request-qr", photo, partial)
            self.run_cli("--repair-frames", expected, "--source", source, "--request-image", photo)
            self.run_cli("--repair-mp4", movie, "--source", source, "--request-image", photo)

            missing = expected.read_bytes().splitlines()
            self.assertEqual(len(missing), 9)
            # Nine missing pieces play over eleven fifth-second slots. Check
            # the actual encoded track and independently read each QR change.
            with av.open(str(movie)) as recording:
                self.assertEqual(len(recording.streams), 1)
                track, = recording.streams.video
                self.assertEqual((track.codec_context.name, track.width, track.height), ("h264", 1024, 1024))
                self.assertEqual(track.average_rate, 30)
                self.assertEqual(track.frames, 66)
            decoded = subprocess.run([sys.executable, REPO / "scripts/read-optical-recording.py", movie],
                                     capture_output=True, check=True, timeout=30)
            self.assertEqual(decoded.stdout.splitlines(), missing)
            self.run_cli("--output", root / "recovered.ftairgap", "--recording", movie, partial)
            self.assertEqual((root / "recovered.ftairgap").read_bytes(), source.read_bytes())

            spec = importlib.util.spec_from_file_location("repair_writer", REPO / "scripts/write-optical-repair.py")
            writer = importlib.util.module_from_spec(spec)
            spec.loader.exec_module(writer)
            pieces = [line.decode("ascii") for line in missing]
            holds = writer.symbol_holds(len(pieces))
            with movie.open("rb") as candidate:
                with self.assertRaisesRegex(ValueError, "symbol verification"):
                    writer.verify_movie(candidate, list(reversed(pieces)), holds)
                with self.assertRaisesRegex(ValueError, "extra frames"):
                    writer.verify_movie(candidate, pieces[:-1], holds[:-1])

    def test_one_animated_request_repairs_multiple_pages_without_a_shared_checkpoint(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            source = root / "original.ftairgap"
            # A two-page envelope with a single-part tail. Leave one systematic
            # symbol missing on each page so this exercises real media cheaply.
            data = bytearray(b"\xa5" * 32842)
            data[:8] = b"FTAG\x01\x01\x00\x00"
            data[24:28] = (len(data) - 58).to_bytes(4, "big")
            data[28:30] = (28).to_bytes(2, "big")
            source.write_bytes(data)
            frames, checkpoint = root / "frames.txt", root / "scan.ftqrprogress"
            request, response = root / "request.apng", root / "response.apng"
            self.run_cli("--repair-frames", frames, "--source", source)
            all_frames = frames.read_text("ascii").splitlines()
            self.assertEqual(len(all_frames), 130)
            frames.write_text("\n".join(all_frames[1:-1]), "ascii")
            self.run_cli("--save-progress", checkpoint, "--frames", frames)
            self.run_cli("--request-apng", request, checkpoint)
            with Image.open(request) as animation:
                self.assertEqual(animation.n_frames, 2)
                images = []
                for index in range(2):
                    animation.seek(index)
                    images.append(animation.convert("L"))
                    codes = zxingcpp.read_barcodes(images[-1], formats=zxingcpp.BarcodeFormat.QRCode)
                    self.assertEqual(len(codes), 1)
                    self.assertTrue(codes[0].bytes.startswith(b"FTREPAIR1/"))
            self.run_cli("--repair-apng", response, "--source", source, "--request-animation", request)
            self.run_cli("--output", root / "result.ftairgap", checkpoint, "--recording", response)
            self.assertEqual((root / "result.ftairgap").read_bytes(), data)

            # A late unreadable frame invalidates the entire request. Reading
            # an animation through the single-still option also fails closed.
            damaged, refused = root / "damaged.apng", root / "refused.apng"
            save_animation(damaged, [images[0], Image.new("L", images[0].size, 255)])
            self.run_cli("--repair-apng", refused, "--source", source, "--request-animation", damaged, ok=False)
            self.run_cli("--repair-apng", refused, "--source", source, "--request-image", request, ok=False)
            self.assertFalse(refused.exists())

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
