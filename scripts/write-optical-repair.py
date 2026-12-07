"""Render FTQR1 ciphertext repair symbols as an APNG or verified H.264 movie."""
from math import isqrt
from itertools import groupby
import re
import struct
import sys
import zlib

# Match the native FixedQRCodeProfile.ftqr1 geometry, including error correction.
VERSION = 22
MODULES = 17 + 4 * VERSION
CANVAS = 1024
SCALE = CANVAS // (MODULES + 8)
MARGIN = (CANVAS - MODULES * SCALE) // 2
MAX_FRAMES = 256
MAX_LINE = 2048
SYMBOLS_PER_SECOND = 5
VIDEO_FPS = 30
FRAMES_PER_SLOT = VIDEO_FPS // SYMBOLS_PER_SECOND

# The planner owns CBOR, Bytewords checksums and transfer identity. Admit only
# the ciphertext presentation syntax here, never an arbitrary string or FTCODE1.
FRAME = re.compile(
    rb"FTQR1/[0-9A-F]{32}/[1-9][0-9]{3,6}/(?:0|[1-9][0-9]{0,2})-[1-9][0-9]{0,2}/"
    rb"[0-9A-F]{64}/[0-9A-F]{64}/UR:BYTES/(?:[1-9][0-9]{0,9}-[1-9][0-9]{0,2}/)?(?:[A-Z]{2}){5,}"
)


def symbol_lines(source):
    while line := source.readline(MAX_LINE + 3):
        text = line.removesuffix(b"\n").removesuffix(b"\r")
        if len(text) > MAX_LINE or not FRAME.fullmatch(text):
            raise ValueError("Expected one FTQR1 ciphertext symbol per line.")
        # 767 bytes is the maximum valid frame of this wire format and the
        # capacity guaranteed by the fixed native presentation profile.
        if len(text) > 767:
            raise ValueError("Ciphertext symbol exceeds the FTQR1 presentation profile.")
        yield text.decode("ascii")


def read_symbols(source):
    symbols = []
    for text in symbol_lines(source):
        if len(symbols) == MAX_FRAMES:
            raise ValueError("A repair animation holds at most 256 symbols.")
        symbols.append(text)
    if not symbols:
        raise ValueError("A repair animation needs at least one ciphertext symbol.")
    return symbols


def read_requests(source, limit):
    requests = []
    while line := source.readline(183):
        wire = line.removesuffix(b"\n").removesuffix(b"\r")
        if (len(requests) >= limit or len(wire) > 180 or
                not re.fullmatch(rb"FTREPAIR1/(?:[A-Z]{2}){1,85}", wire)):
            raise ValueError("Invalid or excessive compact repair requests.")
        requests.append(wire.decode("ascii"))
    if not requests:
        raise ValueError("Expected a compact repair request.")
    return requests


def write_request(source, output):
    import zxingcpp
    from PIL import Image

    # Requests are short public metadata. Use larger modules for a phone-sized
    # display and reject extra input before creating a still image.
    wire, = read_requests(source, 1)
    code = zxingcpp.create_barcode(wire, zxingcpp.BarcodeFormat.QRCode, ec_level="Q")
    raster = zxingcpp.write_barcode_to_image(code, scale=10, add_quiet_zones=True)
    pixels = memoryview(raster)
    height, width = pixels.shape
    Image.frombytes("L", (width, height), pixels.tobytes()).save(output, format="PNG")


def qr_matrix(symbol):
    import zxingcpp

    code = zxingcpp.create_barcode(symbol, zxingcpp.BarcodeFormat.QRCode, version=VERSION, ec_level="Q")
    matrix = memoryview(zxingcpp.write_barcode_to_image(code, scale=1, add_quiet_zones=False))
    if matrix.shape != (MODULES, MODULES) or code.ec_level != "Q":
        raise ValueError("QR encoder did not produce the FTQR1 presentation profile.")
    return matrix.tobytes()


def qr_image(matrix):
    from PIL import Image

    qr = Image.frombytes("L", (MODULES, MODULES), matrix)
    qr = qr.resize((MODULES * SCALE, MODULES * SCALE), Image.Resampling.NEAREST)
    canvas = Image.new("1", (CANVAS, CANVAS), 1)
    canvas.paste(qr.convert("1", dither=Image.Dither.NONE), (MARGIN, MARGIN))
    return canvas


def image_data(matrix):
    # Grayscale, 1 bit per pixel, PNG filter 0. Each APNG frame has its own
    # zlib stream, so no full-resolution raster survives into the next frame.
    packed = qr_image(matrix).tobytes()
    stride = CANVAS // 8
    scanlines = b"".join(b"\0" + packed[i:i + stride] for i in range(0, len(packed), stride))
    return zlib.compress(scanlines)


def chunk(output, tag, data):
    output.write(struct.pack(">I", len(data)))
    output.write(tag)
    output.write(data)
    output.write(struct.pack(">I", zlib.crc32(data, zlib.crc32(tag))))


def cycle_slots(count):
    if count == 1:
        return 1
    minimum = max(11, count)
    return next(period for period in range(minimum, 2 * minimum + 1)
                if all(period % divisor for divisor in range(2, isqrt(period) + 1)))


def symbol_holds(count):
    slots = cycle_slots(count)
    return [(i + 1) * slots // count - i * slots // count for i in range(count)]


def verify_movie(candidate, symbols, holds):
    import av
    import zxingcpp

    candidate.seek(0)
    with av.open(candidate, mode="r", format="mp4") as movie:
        if len(movie.streams) != 1 or not movie.streams.video:
            raise ValueError("Expected a silent, single-track QR repair movie.")
        stream = movie.streams.video[0]
        if stream.codec_context.name != "h264" or (stream.width, stream.height) != (CANVAS, CANVAS):
            raise ValueError("Incorrect QR repair movie profile.")
        frames = movie.decode(stream)
        tick = 0
        for symbol, hold in zip(symbols, holds):
            expected = symbol.encode("ascii")
            for _ in range(hold * FRAMES_PER_SLOT):
                frame = next(frames, None)
                if (frame is None or frame.pts is None or frame.time_base is None
                        or frame.pts * frame.time_base * VIDEO_FPS != tick
                        or frame.duration * frame.time_base * VIDEO_FPS != 1):
                    raise ValueError("QR repair movie lost a frame or changed its timing.")
                codes = zxingcpp.read_barcodes(frame.to_image().convert("L"), formats=zxingcpp.BarcodeFormat.QRCode)
                if len(codes) != 1 or codes[0].bytes != expected:
                    raise ValueError("QR repair movie failed symbol verification.")
                tick += 1
        if next(frames, None) is not None:
            raise ValueError("QR repair movie contains extra frames.")


def write_movie(symbols, output):
    import av
    from fractions import Fraction
    from shutil import copyfileobj
    from tempfile import TemporaryFile

    # MP4 finalization and verification both require seekable storage. Nothing
    # reaches the caller until the compressed movie has been decoded in full.
    holds = symbol_holds(len(symbols))
    with TemporaryFile() as candidate:
        with av.open(candidate, mode="w", format="mp4") as movie:
            stream = movie.add_stream("libx264", rate=VIDEO_FPS)
            stream.width = stream.height = CANVAS
            stream.pix_fmt = "yuv420p"
            stream.options = {"preset": "veryfast", "crf": "16", "tune": "stillimage"}
            stream.codec_context.thread_count = 2
            tick = 0
            for symbol, hold in zip(symbols, holds):
                source = qr_image(qr_matrix(symbol)).convert("L")
                for _ in range(hold * FRAMES_PER_SLOT):
                    frame = av.VideoFrame.from_image(source)
                    frame.pts, frame.time_base = tick, Fraction(1, VIDEO_FPS)
                    for packet in stream.encode(frame):
                        movie.mux(packet)
                    tick += 1
            for packet in stream.encode():
                movie.mux(packet)
        verify_movie(candidate, symbols, holds)
        candidate.seek(0)
        copyfileobj(candidate, output, length=128 * 1024)


def write_animation(symbols, output):
    # Finish admission before emitting any PNG, keeping at most 256 * 105²
    # module bytes plus one full-size frame in memory. The first IDAT is a
    # complete ordinary PNG image for still-image readers.
    matrices = [qr_matrix(text) for text in symbols]
    output.write(b"\x89PNG\r\n\x1a\n")
    chunk(output, b"IHDR", struct.pack(">IIBBBBB", CANVAS, CANVAS, 1, 0, 0, 0, 0))
    chunk(output, b"acTL", struct.pack(">II", len(matrices), 0))
    sequence = 0
    holds = symbol_holds(len(matrices))
    for index, matrix in enumerate(matrices):
        # Spread the extra fifth-second slots across the original symbols.
        # A camera reading every 2..10 slots visits the entire prime loop.
        dwell = holds[index]
        control = struct.pack(">IIIIIHHBB", sequence, CANVAS, CANVAS, 0, 0, dwell, SYMBOLS_PER_SECOND, 0, 0)
        chunk(output, b"fcTL", control)
        sequence += 1
        data = image_data(matrix)
        if index == 0:
            chunk(output, b"IDAT", data)
        else:
            chunk(output, b"fdAT", struct.pack(">I", sequence) + data)
            sequence += 1
    chunk(output, b"IEND", b"")
    output.flush()


def write_page_set(source, output):
    from zipfile import ZIP_STORED, ZipFile

    # The planner emits requested columns in page order. Keep just one page
    # in the encoder at a time. Finder and Files can open the resulting ZIP.
    last_page = -1
    identity = None
    with ZipFile(output, "w", compression=ZIP_STORED, allowZip64=False) as archive:
        for extent, group in groupby(symbol_lines(source), key=lambda text: text.split("/", 4)[3]):
            page, count = map(int, extent.split("-"))
            if not last_page < page < count <= 128:
                raise ValueError("Expected distinct repair pages in ascending order.")
            symbols = []
            for text in group:
                _, transfer, length, _, digest, _, _ = text.split("/", 6)
                current = (transfer, length, count, digest)
                if identity is None:
                    identity = current
                if current != identity or len(symbols) >= 129:
                    raise ValueError("Invalid transfer or too many symbols in a repair page.")
                symbols.append(text)
            with archive.open(f"Page-{page + 1:03d}.apng", "w") as member:
                write_animation(symbols, member)
            last_page = page
        if last_page < 0:
            raise ValueError("A repair set needs at least one incomplete page.")


if __name__ == "__main__":
    try:
        if sys.argv[1:] == ["--request-image"]:
            write_request(sys.stdin.buffer, sys.stdout.buffer)
        elif sys.argv[1:] == ["--request-animation"]:
            write_animation(read_requests(sys.stdin.buffer, 128), sys.stdout.buffer)
        elif sys.argv[1:] == ["--mp4"]:
            write_movie(read_symbols(sys.stdin.buffer), sys.stdout.buffer)
        elif sys.argv[1:] == ["--apng-set"]:
            write_page_set(sys.stdin.buffer, sys.stdout.buffer)
        elif not sys.argv[1:]:
            write_animation(read_symbols(sys.stdin.buffer), sys.stdout.buffer)
        else:
            raise ValueError("Unknown output mode.")
    except BrokenPipeError:
        sys.exit(1)
    except ImportError:
        sys.exit("Optical output needs Pillow and zxing-cpp, plus av with libx264 for movies.")
    except ValueError as error:
        sys.exit(str(error))
    except Exception:
        sys.exit("Unable to render the selected ciphertext symbols.")
