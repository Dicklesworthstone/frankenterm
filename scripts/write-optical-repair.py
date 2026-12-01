"""Render the repair planner's FTQR1 ciphertext symbols as a looping PNG on stdout."""
from math import isqrt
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

# The planner owns CBOR, Bytewords checksums and transfer identity. Admit only
# the ciphertext presentation syntax here, never an arbitrary string or FTCODE1.
FRAME = re.compile(
    rb"FTQR1/[0-9A-F]{32}/[1-9][0-9]{3,6}/(?:0|[1-9][0-9]{0,2})-[1-9][0-9]{0,2}/"
    rb"[0-9A-F]{64}/[0-9A-F]{64}/UR:BYTES/(?:[1-9][0-9]{0,9}-[1-9][0-9]{0,2}/)?(?:[A-Z]{2}){5,}"
)


def read_symbols(source):
    symbols = []
    while line := source.readline(MAX_LINE + 3):
        text = line.removesuffix(b"\n").removesuffix(b"\r")
        if len(symbols) == MAX_FRAMES:
            raise ValueError("A repair animation holds at most 256 symbols.")
        if len(text) > MAX_LINE or not FRAME.fullmatch(text):
            raise ValueError("Expected one FTQR1 ciphertext symbol per line.")
        # 767 bytes is the maximum valid frame of this wire format and the
        # capacity guaranteed by the fixed native presentation profile.
        if len(text) > 767:
            raise ValueError("Ciphertext symbol exceeds the FTQR1 presentation profile.")
        symbols.append(text.decode("ascii"))
    if not symbols:
        raise ValueError("A repair animation needs at least one ciphertext symbol.")
    return symbols


def write_request(source, output):
    import zxingcpp
    from PIL import Image

    # Requests are short public metadata. Use larger modules for a phone-sized
    # display and reject extra input before creating a still image.
    wire = source.read(183)
    if not re.fullmatch(rb"FTREPAIR1/(?:[A-Z]{2}){1,85}\r?\n?", wire):
        raise ValueError("Expected a single compact repair request.")
    code = zxingcpp.create_barcode(wire.rstrip().decode("ascii"), zxingcpp.BarcodeFormat.QRCode, ec_level="Q")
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


def image_data(matrix):
    from PIL import Image

    qr = Image.frombytes("L", (MODULES, MODULES), matrix)
    qr = qr.resize((MODULES * SCALE, MODULES * SCALE), Image.Resampling.NEAREST)
    canvas = Image.new("1", (CANVAS, CANVAS), 1)
    canvas.paste(qr.convert("1", dither=Image.Dither.NONE), (MARGIN, MARGIN))
    # Grayscale, 1 bit per pixel, PNG filter 0. Each APNG frame has its own
    # zlib stream, so no full-resolution raster survives into the next frame.
    packed = canvas.tobytes()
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


def write_animation(symbols, output):
    # Finish admission before emitting any PNG, keeping at most 256 * 105²
    # module bytes plus one full-size frame in memory. The first IDAT is a
    # complete ordinary PNG image for still-image readers.
    matrices = [qr_matrix(text) for text in symbols]
    output.write(b"\x89PNG\r\n\x1a\n")
    chunk(output, b"IHDR", struct.pack(">IIBBBBB", CANVAS, CANVAS, 1, 0, 0, 0, 0))
    chunk(output, b"acTL", struct.pack(">II", len(matrices), 0))
    sequence = 0
    slots = cycle_slots(len(matrices))
    for index, matrix in enumerate(matrices):
        # Spread the extra fifth-second slots across the original symbols.
        # A camera reading every 2..10 slots visits the entire prime loop.
        count = len(matrices)
        dwell = (index + 1) * slots // count - index * slots // count
        control = struct.pack(">IIIIIHHBB", sequence, CANVAS, CANVAS, 0, 0, dwell, 5, 0, 0)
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


if __name__ == "__main__":
    try:
        if sys.argv[1:] == ["--request-image"]:
            write_request(sys.stdin.buffer, sys.stdout.buffer)
        elif not sys.argv[1:]:
            write_animation(read_symbols(sys.stdin.buffer), sys.stdout.buffer)
        else:
            raise ValueError("Unknown output mode.")
    except BrokenPipeError:
        sys.exit(1)
    except ImportError:
        sys.exit("Repair animation output needs Python packages Pillow and zxing-cpp.")
    except ValueError as error:
        sys.exit(str(error))
    except Exception:
        sys.exit("Unable to render the selected ciphertext symbols.")
