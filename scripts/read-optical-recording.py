"""Emit FTQR1 ciphertext symbols from one explicitly selected local recording."""
import os
from pathlib import Path
import stat
import sys

MAX_BYTES = 256 * 1024 * 1024
MAX_SIDE = 4096
MAX_PIXELS = 8_388_608
MAX_SECONDS = 300


class RecordingView:
    """Give lazy image/video decoders a seekable view capped at the admitted extent."""

    def __init__(self, source, size):
        self.source = source
        self.size = size

    def read(self, count=-1):
        remaining = self.size - self.tell()
        return self.source.read(remaining if count < 0 else min(remaining, count))

    def tell(self):
        return self.source.tell()

    def seek(self, offset, whence=os.SEEK_SET):
        if whence == os.SEEK_END:
            offset += self.size
        elif whence == os.SEEK_CUR:
            offset += self.tell()
        elif whence != os.SEEK_SET:
            raise ValueError("Invalid recording seek")
        if not 0 <= offset <= self.size:
            raise ValueError("Recording seek outside the selected file")
        return self.source.seek(offset)

    def seekable(self):
        return True


def dimensions(width, height):
    if not (0 < width <= MAX_SIDE and 0 < height <= MAX_SIDE and width * height <= MAX_PIXELS):
        raise ValueError("QR recording exceeds the permitted image dimensions")


def image_frames(source, extension, still_only=False, max_frames=4096):
    from PIL import Image

    formats = ["JPEG"] if extension in (".jpeg", ".jpg") else ["PNG"]
    with Image.open(source, formats=formats) as image:
        dimensions(*image.size)
        count = getattr(image, "n_frames", 1)
        if still_only and count != 1:
            raise ValueError("Select a still image of one repair request")
        if not 1 <= count <= max_frames:
            raise ValueError("QR animation exceeds the frame limit")
        for index in range(count):
            image.seek(index)
            dimensions(*image.size)
            yield image.convert("L")


def video_frames(source):
    import av

    def reject_external(*_args):
        raise ValueError("External media references are disabled")

    # Supply our open file as custom IO. Force the self-contained container
    # family and disallow both external URLs and local sidecars.
    with av.open(source, mode="r", format="mov", io_open=reject_external,
                 options={"enable_drefs": "0", "use_absolute_path": "0",
                          "protocol_whitelist": "pipe"}) as movie:
        if len(movie.streams) > 8 or len(movie.streams.video) != 1:
            raise ValueError("Expected one video track in the selected movie")
        if movie.duration is None or not 0 < movie.duration <= MAX_SECONDS * av.time_base:
            raise ValueError("Invalid or excessive QR recording duration")
        video = movie.streams.video[0]
        codec = video.codec_context
        dimensions(codec.width, codec.height)
        if video.frames > 9000:
            raise ValueError("QR recording exceeds the frame limit")
        codec.options = {**codec.options, "max_pixels": str(MAX_PIXELS), "threads": "1"}
        first_time = None
        for index, frame in enumerate(movie.decode(video)):
            if index >= 9000:
                raise ValueError("QR recording exceeds the frame limit")
            dimensions(frame.width, frame.height)
            if frame.pts is None or frame.time_base is None:
                raise ValueError("Frame lacks a presentation timestamp")
            current = frame.pts * frame.time_base
            if first_time is None:
                first_time = current
            if not 0 <= current - first_time <= MAX_SECONDS:
                raise ValueError("QR recording exceeds the permitted duration")
            yield frame.to_image().convert("L")


def page_set_frames(source):
    import io
    import re
    import struct
    from zipfile import ZIP_STORED, ZipFile

    # ZipFile loads the central directory before returning an entry count.
    # Admit the bounded, single-disk page-set profile before giving it the file.
    if source.size < 22:
        raise ValueError("Truncated QR page set")
    source.seek(-22, os.SEEK_END)
    marker, disk, start_disk, local, total, length, offset, comment = struct.unpack("<4s4H2LH", source.read(22))
    if (marker != b"PK\x05\x06" or disk or start_disk or comment or not 1 <= local == total <= 128
            or length > 256 * total or offset + length + 22 != source.size):
        raise ValueError("Expected a ZIP containing up to 128 QR page animations")
    if source.size >= 42:
        source.seek(-42, os.SEEK_END)
        if source.read(4) == b"PK\x06\x07":
            raise ValueError("ZIP64 is not a QR page set")
    with ZipFile(source) as archive:
        entries = archive.infolist()
        if len(entries) != total or sum(item.file_size for item in entries) > source.size:
            raise ValueError("Invalid QR page set directory")
        seen = set()
        for item in entries:
            match = re.fullmatch(r"Page-(\d{3})\.apng", item.orig_filename, flags=re.ASCII)
            page = int(match[1]) if match else 0
            if (not 1 <= page <= 128 or page in seen or item.compress_type != ZIP_STORED
                    or item.flag_bits & ~0x808 or item.compress_size != item.file_size
                    or not 0 < item.file_size <= 24 * 1024 * 1024):
                raise ValueError("Invalid or repeated page in QR recording set")
            seen.add(page)
        for item in entries:
            page = int(item.filename[5:8])
            # Read one bounded member to its CRC before emitting frames. Never
            # extract archive paths or open files named by their contents.
            with io.BytesIO(archive.read(item)) as data:
                for frame in image_frames(data, ".apng", max_frames=129):
                    yield page, frame


def scan(path, request_image=False, request_animation=False):
    import zxingcpp

    extension = Path(path).suffix.lower()
    if request_animation and extension not in (".apng", ".png"):
        raise ValueError("Select a PNG animation of the repair requests")
    if request_image and extension not in (".png", ".jpg", ".jpeg"):
        raise ValueError("Select a PNG or JPEG still of the repair request")
    if extension not in (".mp4", ".mov", ".m4v", ".apng", ".png", ".jpg", ".jpeg", ".zip"):
        raise ValueError("Choose a PNG, APNG, JPEG, MP4, MOV, M4V or QR page-set ZIP")
    flags = os.O_RDONLY | getattr(os, "O_NONBLOCK", 0) | getattr(os, "O_BINARY", 0)
    with os.fdopen(os.open(path, flags), "rb") as source:
        before = os.fstat(source.fileno())
        if not stat.S_ISREG(before.st_mode) or not 0 < before.st_size <= MAX_BYTES:
            raise ValueError("Choose a regular, nonempty recording of at most 256 MiB")
        view = RecordingView(source, before.st_size)
        if extension == ".zip":
            frames = page_set_frames(view)
        else:
            single = (video_frames(view) if extension in (".mp4", ".mov", ".m4v")
                      else image_frames(view, extension, request_image, 128 if request_animation else 4096))
            frames = ((None, frame) for frame in single)
        previous = ()
        for page, frame in frames:
            codes = zxingcpp.read_barcodes(frame, formats=zxingcpp.BarcodeFormat.QRCode)
            if len(codes) > 8:
                raise ValueError("Too many QR codes in a single frame")
            if request_image or request_animation:
                requests = [code.bytes for code in codes if code.bytes.startswith(b"FTREPAIR1/")]
                if len(requests) != 1 or len(requests[0]) > 180:
                    raise ValueError("Expected exactly one compact FTREPAIR1 request in the image")
                symbols = tuple(requests)
            else:
                symbols = tuple(code.bytes for code in codes if code.bytes.startswith(b"FTQR1/"))
                if page is not None:
                    if len(symbols) != 1:
                        raise ValueError(f"Expected one readable QR symbol in page {page}")
                    fields = symbols[0].split(b"/", 4)
                    if len(fields) != 5 or fields[3].split(b"-", 1)[0] != str(page - 1).encode("ascii"):
                        raise ValueError(f"QR symbol does not belong to page {page}")
            # Each declared request frame must reach the planner, including
            # repeats, so a damaged or ambiguous request set cannot pass silently.
            if request_animation or symbols != previous:
                for symbol in symbols:
                    if len(symbol) > 2048 or any(byte < 33 or byte > 126 for byte in symbol):
                        raise ValueError("Invalid QR symbol text in recording")
                    sys.stdout.buffer.write(symbol + b"\n")
                sys.stdout.buffer.flush()
            previous = symbols
        after = os.fstat(source.fileno())
        if (before.st_size, before.st_mtime_ns) != (after.st_size, after.st_mtime_ns):
            raise ValueError("Selected recording changed while being scanned")


if __name__ == "__main__":
    try:
        if len(sys.argv) == 3 and sys.argv[1] == "--request-image":
            scan(sys.argv[2], request_image=True)
        elif len(sys.argv) == 3 and sys.argv[1] == "--request-animation":
            scan(sys.argv[2], request_animation=True)
        elif len(sys.argv) == 2:
            scan(sys.argv[1])
        else:
            raise ValueError("Choose a recording, --request-image FILE, or --request-animation FILE")
    except BrokenPipeError:
        sys.exit(1)
    except ImportError:
        sys.exit("Recording input needs Python packages Pillow and zxing-cpp, plus av for movies.")
    except ValueError as error:
        sys.exit(str(error))
    except Exception:
        sys.exit("Unable to read the selected local recording.")
