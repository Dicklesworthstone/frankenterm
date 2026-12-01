export function requireValue(condition, message) {
    if (!condition) throw new Error(message);
}

// FTDC and FTQR contain only definite, canonical CBOR arrays, byte strings and unsigned
// integers up to UInt32.max. Check sizes before reading or allocating.
export class Reader {
    constructor(bytes) {
        this.bytes = bytes;
        this.offset = 0;
    }

    take(length) {
        requireValue(length <= this.bytes.length - this.offset, "Truncated checkpoint");
        const start = this.offset;
        this.offset += length;
        return this.bytes.subarray(start, this.offset);
    }

    head(major) {
        const tag = this.take(1)[0];
        requireValue(tag >> 5 === major, "Unexpected CBOR type");
        const info = tag & 31;
        if (info < 24) return info;
        requireValue(info <= 26, "Unsupported CBOR length");
        const width = 1 << (info - 24);
        let value = 0;
        for (const octet of this.take(width)) value = value * 256 + octet;
        requireValue(value >= [24, 256, 65536][info - 24], "Noncanonical CBOR integer");
        return value;
    }

    tuple(size) {
        requireValue(this.head(4) === size, "Incorrect checkpoint tuple length");
    }

    bytesOf(size) {
        requireValue(this.head(2) === size, "Incorrect checkpoint byte string length");
        return this.take(size);
    }

    finish() {
        requireValue(this.offset === this.bytes.length, "Trailing checkpoint bytes");
    }
}

const CRC_TABLE = Uint32Array.from({ length: 256 }, (_, i) => {
    let value = i;
    for (let bit = 0; bit < 8; bit++) value = (value >>> 1) ^ (value & 1 ? 0xedb88320 : 0);
    return value >>> 0;
});

export function crc32(data) {
    let value = 0xffffffff;
    for (const byte of data) value = CRC_TABLE[(value ^ byte) & 255] ^ (value >>> 8);
    return (value ^ 0xffffffff) >>> 0;
}

export function cborHead(major, value) {
    const tag = major << 5;
    if (value < 24) return Buffer.from([tag | value]);
    if (value <= 255) return Buffer.from([tag | 24, value]);
    if (value <= 65535) return Buffer.from([tag | 25, value >>> 8, value & 255]);
    return Buffer.from([tag | 26, value >>> 24, value >>> 16 & 255, value >>> 8 & 255, value & 255]);
}
