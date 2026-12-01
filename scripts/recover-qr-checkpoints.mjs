// Combine independent optical equations saved by FrankenTerm's Mac or iOS app.
// Run: node scripts/recover-qr-checkpoints.mjs --output restored.ftairgap scan1.ftqrprogress scan2.ftqrprogress
// Format owners: FrankenTermKit/OpticalTransfer.swift (FTDC v1) and AirGap.swift (FTAG v1).
// The result is encrypted. Source review, authentication and import still take place in FrankenTerm.
import { createHash } from "node:crypto";
import { constants } from "node:fs";
import { link, mkdtemp, open, rmdir, unlink } from "node:fs/promises";
import { dirname, join, resolve } from "node:path";
import { pathToFileURL } from "node:url";

const PAGE_BYTES = 32768;
const MAX_ENVELOPE = 4 * 1024 * 1024;
const MAX_CHECKPOINT = 6 * 1024 * 1024;
const MAX_INPUTS = 128;
const DOMAIN = "FrankenTerm/FTDC/v1/checksum\0";

function requireValue(condition, message) {
    if (!condition) throw new Error(message);
}

function equal(a, b) {
    return a.length === b.length && a.every((value, i) => value === b[i]);
}

function digest(bytes, domain = "") {
    return createHash("sha256").update(domain).update(bytes).digest();
}

// FTDC contains only definite, canonical CBOR arrays, byte strings and unsigned
// integers up to UInt32.max. Check sizes before reading or allocating.
class Reader {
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

function crc32(data) {
    let value = 0xffffffff;
    for (const byte of data) value = CRC_TABLE[(value ^ byte) & 255] ^ (value >>> 8);
    return (value ^ 0xffffffff) >>> 0;
}

function xorInto(target, source) {
    for (let i = 0; i < target.length; i++) target[i] ^= source[i];
}

function encodedPage(bytes) {
    const n = bytes.length;
    let prefix;
    if (n < 24) prefix = [0x40 + n];
    else if (n <= 255) prefix = [0x58, n];
    else prefix = [0x59, n >>> 8, n & 255];
    const message = new Uint8Array(prefix.length + n);
    message.set(prefix);
    message.set(bytes, prefix.length);
    return message;
}

function verifyEquation(message, width, mask, payload) {
    const expected = new Uint8Array(width);
    for (let offset = 0; mask; offset += width, mask >>= 1n) {
        if (mask & 1n) {
            const chunk = message.subarray(offset, offset + width);
            for (let i = 0; i < chunk.length; i++) expected[i] ^= chunk[i];
        }
    }
    requireValue(equal(payload, expected), "Contradictory checkpoint equations");
}

function checkPage(page, bytes) {
    requireValue(equal(digest(bytes), page.hash), "Recovered page digest mismatch");
    if (page.bytes) return;
    page.message = encodedPage(bytes);
    page.checksum = crc32(page.message);
    if (page.basis && page.basis.rank < page.basis.count) {
        requireValue(page.basis.checksum === page.checksum, "Conflicting fountain messages for one page");
        for (const row of page.basis.rows) {
            if (row) verifyEquation(page.message, page.basis.width, row.mask, row.value);
        }
    }
    page.bytes = page.message.subarray(page.message.length - page.length);
    page.basis = null;
}

function readMask(bytes) {
    const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
    let mask = 0n;
    for (let pos = bytes.length - 8; pos >= 0; pos -= 8) {
        mask = (mask << 64n) | view.getBigUint64(pos, false);
    }
    return mask;
}

function addEquation(basis, mask, payload, pivot) {
    // Own the row before reduction; the caller's checkpoint must stay intact.
    const value = Uint8Array.from(payload);
    for (let i = pivot; i < basis.count; i++) {
        if (!(mask & (1n << BigInt(i)))) continue;
        const prior = basis.rows[i];
        if (!prior) {
            basis.rows[i] = { mask, value };
            basis.rank++;
            return;
        }
        mask ^= prior.mask;
        xorInto(value, prior.value);
    }
    requireValue(value.every(byte => byte === 0), "Contradictory checkpoint equations");
}

function solvePage(page) {
    const basis = page.basis;
    const message = new Uint8Array(basis.count * basis.width);
    for (let pivot = basis.count - 1; pivot >= 0; pivot--) {
        const row = basis.rows[pivot];
        const dest = message.subarray(pivot * basis.width, (pivot + 1) * basis.width);
        dest.set(row.value);
        for (let j = pivot + 1; j < basis.count; j++) {
            if (row.mask & (1n << BigInt(j))) {
                xorInto(dest, message.subarray(j * basis.width, (j + 1) * basis.width));
            }
        }
    }
    requireValue(message.subarray(basis.length).every(x => x === 0), "Invalid fountain padding");
    const unpadded = message.subarray(0, basis.length);
    requireValue(crc32(unpadded) === basis.checksum, "Recovered fountain message checksum mismatch");
    const encoded = new Reader(unpadded);
    const bytes = encoded.bytesOf(page.length);
    encoded.finish();
    checkPage(page, bytes);
}

function readPartial(reader, page) {
    reader.tuple(4);
    const count = reader.head(0), length = reader.head(0), checksum = reader.head(0);
    const expectedLength = page.length + (page.length < 24 ? 1 : page.length <= 255 ? 2 : 3);
    requireValue(length === expectedLength && count === Math.ceil(length / 256) && count >= 2,
        "Invalid fountain geometry");
    const width = Math.ceil(length / count);
    const rank = reader.head(4);
    requireValue(rank > 0 && rank < count, "Invalid checkpoint rank");
    if (!page.bytes && !page.basis) {
        page.basis = { count, length, width, checksum, rows: Array(count), rank: 0 };
    }
    const basis = page.basis;
    requireValue((basis ? basis.checksum : page.checksum) === checksum, "Conflicting fountain messages for one page");
    let previous = -1;
    for (let i = 0; i < rank; i++) {
        reader.tuple(3);
        const pivot = reader.head(0);
        requireValue(pivot > previous && pivot < count, "Invalid checkpoint pivot");
        const mask = readMask(reader.bytesOf(Math.ceil(count / 64) * 8));
        const bit = 1n << BigInt(pivot);
        requireValue((mask & bit) !== 0n && !(mask & (bit - 1n)) && !(mask >> BigInt(count)),
            "Invalid checkpoint equation mask");
        const payload = reader.bytesOf(width);
        if (basis) addEquation(basis, mask, payload, pivot);
        else verifyEquation(page.message, width, mask, payload);
        previous = pivot;
    }
    if (basis && basis.rank === count) solvePage(page);
}

function absorb(state, input) {
    requireValue(input instanceof Uint8Array && input.length >= 92 && input.length <= MAX_CHECKPOINT,
        "Invalid FTDC checkpoint size");
    const bytes = new Uint8Array(input.buffer, input.byteOffset, input.byteLength);
    const body = bytes.subarray(0, -32);
    requireValue(equal(body.subarray(0, 4), [70, 84, 68, 67]), "Expected an FTDC checkpoint");
    requireValue(equal(digest(body, DOMAIN), bytes.subarray(-32)), "Checkpoint checksum mismatch");
    const reader = new Reader(body.subarray(4));
    reader.tuple(5);
    requireValue(reader.head(0) === 1, "Unsupported FTDC version");
    const id = reader.bytesOf(16), hash = reader.bytesOf(32), length = reader.head(0);
    requireValue(length >= 4170 && length <= MAX_ENVELOPE, "Invalid envelope length");
    if (state.identity) {
        requireValue(length === state.identity.length && equal(id, state.identity.id) && equal(hash, state.identity.hash),
            "Checkpoints refer to different transfers");
    } else {
        state.identity = { id: Uint8Array.from(id), hash: Uint8Array.from(hash), length };
        state.pages = Array(Math.ceil(length / PAGE_BYTES)).fill(null);
    }
    const pages = reader.head(4);
    requireValue(pages <= state.pages.length, "Too many pages in checkpoint");
    let previous = -1;
    for (let i = 0; i < pages; i++) {
        reader.tuple(4);
        const index = reader.head(0);
        requireValue(index > previous && index < state.pages.length, "Invalid checkpoint page order");
        const pageHash = reader.bytesOf(32);
        const page = state.pages[index] ??= {
            hash: Uint8Array.from(pageHash), length: Math.min(PAGE_BYTES, length - index * PAGE_BYTES),
            basis: null, bytes: null,
        };
        requireValue(equal(pageHash, page.hash), "Conflicting digests for one transfer page");
        const kind = reader.head(0);
        if (kind === 0) checkPage(page, reader.bytesOf(page.length));
        else if (kind === 1) readPartial(reader, page);
        else throw new Error("Unsupported checkpoint page kind");
        previous = index;
    }
    reader.finish();
}

function finish(state) {
    requireValue(state.identity, "No checkpoints supplied");
    const missing = [];
    for (const [i, page] of state.pages.entries()) if (!page?.bytes) missing.push(i + 1);
    requireValue(!missing.length, "More independent pieces needed for page(s) " + missing.join(", "));
    const output = new Uint8Array(state.identity.length);
    for (const [i, page] of state.pages.entries()) output.set(page.bytes, i * PAGE_BYTES);
    requireValue(equal(digest(output), state.identity.hash), "Whole-envelope checksum mismatch");
    const header = new DataView(output.buffer);
    const mode = output[5], modeLength = header.getUint16(28), cipherLength = header.getUint32(24);
    requireValue(equal(output.subarray(0, 5), [70, 84, 65, 71, 1]) && header.getUint16(6) === 0 &&
        equal(output.subarray(8, 24), state.identity.id) &&
        ((mode === 1 && modeLength === 28) || (mode === 2 && modeLength === 80)) &&
        cipherLength >= 4112 && (cipherLength - 16) % 4096 === 0 &&
        30 + modeLength + cipherLength === output.length, "Invalid FTAG envelope header");
    return output;
}

// Re-emit the same bounded FTDC format used by OpticalReceiver. Rows are
// serialized in increasing pivot order, retaining only independent equations.
function savedCheckpoint(state) {
    requireValue(state.identity, "No checkpoints supplied");
    const pages = state.pages.flatMap((page, index) => page ? [{ page, index }] : []);
    requireValue(pages.length, "No recovered pages or independent equations to save");
    if (state.pages.every(page => page?.bytes)) finish(state);

    let length = 0;
    const chunks = [];
    function append(bytes) {
        length += bytes.length;
        requireValue(length <= MAX_CHECKPOINT - 32, "Merged checkpoint exceeds FTDC limit");
        chunks.push(bytes);
    }
    function head(major, value) {
        const tag = major << 5;
        if (value < 24) append([tag | value]);
        else if (value <= 255) append([tag | 24, value]);
        else if (value <= 65535) append([tag | 25, value >>> 8, value & 255]);
        else append([tag | 26, value >>> 24, (value >>> 16) & 255, (value >>> 8) & 255, value & 255]);
    }
    function byteString(bytes) {
        head(2, bytes.length);
        append(bytes);
    }
    append([70, 84, 68, 67]); head(4, 5); head(0, 1);
    byteString(state.identity.id); byteString(state.identity.hash); head(0, state.identity.length);
    head(4, pages.length);
    for (const { page, index } of pages) {
        head(4, 4); head(0, index); byteString(page.hash);
        if (page.bytes) {
            head(0, 0); byteString(page.bytes);
            continue;
        }
        const basis = page.basis;
        head(0, 1); head(4, 4); head(0, basis.count); head(0, basis.length); head(0, basis.checksum);
        head(4, basis.rank);
        for (let i = 0; i < basis.count; i++) {
            const row = basis.rows[i];
            if (!row) continue;
            const mask = new Uint8Array(Math.ceil(basis.count / 64) * 8);
            const view = new DataView(mask.buffer);
            for (let start = 0; start < mask.length; start += 8) {
                view.setBigUint64(start, row.mask >> BigInt(8 * start), false);
            }
            head(4, 3); head(0, i); byteString(mask); byteString(row.value);
        }
    }
    const data = new Uint8Array(length + 32);
    let offset = 0;
    for (const chunk of chunks) {
        data.set(chunk, offset);
        offset += chunk.length;
    }
    data.set(digest(data.subarray(0, length), DOMAIN), length);
    return data;
}

function readInputs(checkpoints) {
    const state = {};
    let count = 0;
    for (const checkpoint of checkpoints) {
        requireValue(++count <= MAX_INPUTS, "Too many checkpoints");
        absorb(state, checkpoint);
    }
    return state;
}

export function recoverCheckpoints(checkpoints) {
    return finish(readInputs(checkpoints));
}

export function mergeCheckpoints(checkpoints) {
    return savedCheckpoint(readInputs(checkpoints));
}

async function readCheckpoint(path) {
    const file = await open(path, constants.O_RDONLY | (constants.O_NONBLOCK ?? 0) | (constants.O_NOFOLLOW ?? 0));
    try {
        const stat = await file.stat();
        requireValue(stat.isFile() && stat.size >= 92 && stat.size <= MAX_CHECKPOINT, "Invalid checkpoint file size or type");
        const data = new Uint8Array(stat.size);
        let offset = 0;
        while (offset < data.length) {
            const { bytesRead } = await file.read(data, offset, data.length - offset, null);
            requireValue(bytesRead > 0, "Checkpoint was truncated while reading");
            offset += bytesRead;
        }
        requireValue((await file.read(new Uint8Array(1), 0, 1, null)).bytesRead === 0,
            "Checkpoint grew while reading");
        return data;
    } finally {
        await file.close();
    }
}

async function publish(output, data) {
    const parent = dirname(resolve(output));
    const staging = await mkdtemp(join(parent, ".ftqr-recover-"));
    const path = join(staging, "recovered.ftairgap");
    try {
        const file = await open(path, "wx", 0o600);
        try {
            await file.writeFile(data);
            await file.sync();
        } finally {
            await file.close();
        }
        // Atomic, exclusive publication. An existing destination always wins.
        await link(path, output);
        if (process.platform !== "win32") {
            try {
                const directory = await open(parent, constants.O_RDONLY);
                try { await directory.sync(); } finally { await directory.close(); }
            } catch (error) {
                throw new Error("Output was published, but directory synchronization failed: " + error.message);
            }
        }
    } finally {
        try { await unlink(path); } catch (error) { if (error.code !== "ENOENT") throw error; }
        await rmdir(staging);
    }
}

const usage = `Usage: node scripts/recover-qr-checkpoints.mjs --output restored.ftairgap SCAN.ftqrprogress [MORE.ftqrprogress ...]
   or: node scripts/recover-qr-checkpoints.mjs --save-progress merged.ftqrprogress SCAN.ftqrprogress [MORE.ftqrprogress ...]
Combine saved Mac or iPhone FTDC v1 checkpoints for the same transfer, including unfinished pages.
Use --save-progress to resume the combined equations in FrankenTerm when more pieces are needed.
With --output, the new file contains the original encrypted FTAG envelope. Open it in FrankenTerm with the original
transfer code or recipient key to authenticate and review the workspace. Existing files are preserved.`;

async function main(args) {
    if (args.length === 1 && (args[0] === "--help" || args[0] === "-h")) {
        console.log(usage);
        return;
    }
    const progress = args[0] === "--save-progress";
    requireValue((args[0] === "--output" || progress) && args[1] && args.length >= 3 && args.length <= MAX_INPUTS + 2, usage);
    const state = {};
    for (const path of args.slice(2)) {
        try {
            absorb(state, await readCheckpoint(path));
        } catch (error) {
            throw new Error(path + ": " + error.message);
        }
    }
    const output = progress ? savedCheckpoint(state) : finish(state);
    await publish(args[1], output);
    if (progress) {
        const verified = state.pages.filter(page => page?.bytes).length;
        console.log("Saved combined progress (" + verified + "/" + state.pages.length + " pages verified) in " + args[1]);
    } else {
        console.log("Recovered " + output.length + " encrypted bytes in " + args[1]);
    }
}

if (process.argv[1] && import.meta.url === pathToFileURL(resolve(process.argv[1])).href) {
    main(process.argv.slice(2)).catch(error => {
        console.error(error.message);
        process.exitCode = 1;
    });
}
