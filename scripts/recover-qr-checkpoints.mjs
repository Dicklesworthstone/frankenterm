// Combine independent optical equations saved by FrankenTerm's Mac or iOS app.
// Run: node scripts/recover-qr-checkpoints.mjs --output restored.ftairgap scan1.ftqrprogress scan2.ftqrprogress
// Format owners: FrankenTermKit/OpticalTransfer.swift (FTDC v1) and AirGap.swift (FTAG v1).
// The result is encrypted. Source review, authentication and import still take place in FrankenTerm.
import { spawn } from "node:child_process";
import { createHash } from "node:crypto";
import { constants } from "node:fs";
import { link, mkdtemp, open, rmdir, unlink } from "node:fs/promises";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

import { Reader, cborHead, crc32, requireValue } from "./optical-wire.mjs";
import { MAX_ENVELOPE, MAX_QR_TEXT, PAGE_BYTES, encodeRepairRequest, encodeSystematicSymbol, parseOpticalSymbol, parseRepairRequest, repairPartCount } from "./optical-symbol.mjs";

const MAX_CHECKPOINT = 6 * 1024 * 1024;
const MAX_INPUTS = 128;
const DOMAIN = "FrankenTerm/FTDC/v1/checksum\0";

function equal(a, b) {
    return a.length === b.length && a.every((value, i) => value === b[i]);
}

function digest(bytes, domain = "") {
    return createHash("sha256").update(domain).update(bytes).digest();
}

function xorInto(target, source) {
    for (let i = 0; i < target.length; i++) target[i] ^= source[i];
}

function encodedPage(bytes) {
    return Buffer.concat([cborHead(2, bytes.length), bytes]);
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

function basisFor(page, count, length, width, checksum) {
    if (!page.bytes && !page.basis) {
        page.basis = { count, length, width, checksum, rows: Array(count), rank: 0 };
    }
    const basis = page.basis;
    requireValue((basis ? basis.checksum : page.checksum) === checksum, "Conflicting fountain messages for one page");
    return basis;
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
    const basis = basisFor(page, count, length, width, checksum);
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

function selectTransfer(state, id, hash, length) {
    requireValue(length >= 4170 && length <= MAX_ENVELOPE, "Invalid envelope length");
    if (state.identity) {
        requireValue(length === state.identity.length && equal(id, state.identity.id) && equal(hash, state.identity.hash),
            "Inputs refer to different transfers");
    } else {
        state.identity = { id: Uint8Array.from(id), hash: Uint8Array.from(hash), length };
        state.pages = Array(Math.ceil(length / PAGE_BYTES)).fill(null);
    }
}

function selectPage(state, index, pageHash) {
    const page = state.pages[index] ??= {
        hash: Uint8Array.from(pageHash), length: Math.min(PAGE_BYTES, state.identity.length - index * PAGE_BYTES),
        basis: null, bytes: null,
    };
    requireValue(equal(pageHash, page.hash), "Conflicting digests for one transfer page");
    return page;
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
    selectTransfer(state, id, hash, length);
    const pages = reader.head(4);
    requireValue(pages <= state.pages.length, "Too many pages in checkpoint");
    let previous = -1;
    for (let i = 0; i < pages; i++) {
        reader.tuple(4);
        const index = reader.head(0);
        requireValue(index > previous && index < state.pages.length, "Invalid checkpoint page order");
        const pageHash = reader.bytesOf(32);
        const page = selectPage(state, index, pageHash);
        const kind = reader.head(0);
        if (kind === 0) checkPage(page, reader.bytesOf(page.length));
        else if (kind === 1) readPartial(reader, page);
        else throw new Error("Unsupported checkpoint page kind");
        previous = index;
    }
    reader.finish();
}

// Admit the same equations whether they came from a camera symbol or an FTDC file.
function absorbSymbol(state, text) {
    const frame = parseOpticalSymbol(text);
    selectTransfer(state, frame.id, frame.hash, frame.length);
    const page = selectPage(state, frame.index, frame.pageHash);
    if (frame.page) {
        checkPage(page, frame.page);
        return;
    }
    const width = frame.payload.length;
    const basis = basisFor(page, frame.count, frame.messageLength, width, frame.checksum);
    if (basis) {
        addEquation(basis, frame.mask, frame.payload, 0);
        if (basis.rank === basis.count) solvePage(page);
    } else {
        verifyEquation(page.message, width, frame.mask, frame.payload);
    }
}

function finish(state) {
    requireValue(state.identity, "No checkpoints supplied");
    const missing = [];
    for (const [i, page] of state.pages.entries()) if (!page?.bytes) missing.push(i + 1);
    requireValue(!missing.length, "More independent pieces needed for page(s) " + missing.join(", "));
    const output = new Uint8Array(state.identity.length);
    for (const [i, page] of state.pages.entries()) output.set(page.bytes, i * PAGE_BYTES);
    requireValue(equal(digest(output), state.identity.hash), "Whole-envelope checksum mismatch");
    checkEnvelopeHeader(output, state.identity.id);
    return output;
}

function checkEnvelopeHeader(output, id) {
    const header = new DataView(output.buffer, output.byteOffset, output.byteLength);
    const mode = output[5], modeLength = header.getUint16(28), cipherLength = header.getUint32(24);
    requireValue(equal(output.subarray(0, 5), [70, 84, 65, 71, 1]) && header.getUint16(6) === 0 &&
        equal(output.subarray(8, 24), id) &&
        ((mode === 1 && modeLength === 28) || (mode === 2 && modeLength === 80)) &&
        cipherLength >= 4112 && (cipherLength - 16) % 4096 === 0 &&
        30 + modeLength + cipherLength === output.length, "Invalid FTAG envelope header");
}

function missingColumns(count, basis) {
    const missing = [];
    for (let i = 0; i < count; i++) if (!basis?.rows[i]) missing.push(i);
    return missing;
}

function requestForPage(state, pageNumber) {
    requireValue(state.identity, "Select a partial capture before requesting repair");
    const index = pageNumber === null ? state.pages.findIndex(page => !page?.bytes) : pageNumber - 1;
    requireValue(index >= 0, "All transfer pages are already complete");
    const count = repairPartCount(state.identity.length, index);
    const page = state.pages[index];
    requireValue(!page?.bytes, "Selected page is already complete");
    return encodeRepairRequest(state.identity, index, missingColumns(count, page?.basis));
}

function allPageRequests(state) {
    requireValue(state.identity, "Select a partial capture before requesting repair");
    const requests = state.pages.flatMap((page, index) =>
        page?.bytes ? [] : [requestForPage(state, index + 1)]);
    requireValue(requests.length > 0, "All transfer pages are already complete");
    return requests;
}

// A set is one ordinary FTREPAIR1 symbol per incomplete page. Identity and
// duplicate-page checks run before the sender opens an output file.
function parseRequestSet(text) {
    const lines = text.replace(/\r?\n$/, "").split(/\r?\n/);
    requireValue(lines.length <= 128, "Too many pages in repair request");
    const requests = new Map();
    const state = {};
    for (const line of lines) {
        const request = parseRepairRequest(line);
        selectTransfer(state, request.id, request.hash, request.length);
        requireValue(!requests.has(request.index), "Repeated page in repair request");
        requests.set(request.index, request);
    }
    return requests;
}

// The original encrypted file is the sender's reference. Every supplied
// equation, including ones for unselected pages, must agree with that file.
function repairSymbols(state, envelope, pageNumber, limit, requests) {
    const id = envelope.subarray(8, 24), hash = digest(envelope);
    checkEnvelopeHeader(envelope, id);
    if (requests) {
        for (const request of requests.values()) selectTransfer(state, request.id, request.hash, request.length);
    }
    selectTransfer(state, id, hash, envelope.length);
    requireValue(pageNumber === null || pageNumber <= state.pages.length, "Page number exceeds transfer length");
    const fields = ["FTQR1", Buffer.from(id).toString("hex").toUpperCase(), envelope.length];
    const globalHash = hash.toString("hex").toUpperCase();
    let missing = 0;
    const selected = [];
    for (let i = 0; i < state.pages.length; i++) {
        const bytes = envelope.subarray(i * PAGE_BYTES, (i + 1) * PAGE_BYTES);
        const pageHash = digest(bytes);
        const page = selectPage(state, i, pageHash);
        const existing = page.basis, complete = Boolean(page.bytes);
        checkPage(page, bytes);
        if (complete || (pageNumber !== null && pageNumber !== i + 1)) continue;
        const request = requests?.get(i);
        if (requests && !request) continue;
        const count = Math.ceil(page.message.length / 256);
        const columns = request ? request.columns : missingColumns(count, existing);
        missing += columns.length;
        const prefix = [...fields, i + "-" + state.pages.length, globalHash,
            pageHash.toString("hex").toUpperCase(), "UR:BYTES", ""].join("/");
        selected.push({ page, columns, prefix });
    }
    requireValue(missing > 0, "No missing QR symbols for the selected transfer or page");
    requireValue(missing <= limit, missing + " symbols exceed this recording's limit; use --repair-apng-set for playable pages or --repair-frames for text");
    return selected.flatMap(({ page, columns, prefix }) => columns.map(column =>
        encodeSystematicSymbol(prefix, page.message, page.checksum, column)));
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
        append(cborHead(major, value));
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

async function readBoundedFile(path, minimum, maximum) {
    const file = await open(path, constants.O_RDONLY | (constants.O_NONBLOCK ?? 0) | (constants.O_NOFOLLOW ?? 0));
    try {
        const stat = await file.stat();
        requireValue(stat.isFile() && stat.size >= minimum && stat.size <= maximum, "Invalid input file size or type");
        const data = new Uint8Array(stat.size);
        let offset = 0;
        while (offset < data.length) {
            const { bytesRead } = await file.read(data, offset, data.length - offset, null);
            requireValue(bytesRead > 0, "Input was truncated while reading");
            offset += bytesRead;
        }
        requireValue((await file.read(new Uint8Array(1), 0, 1, null)).bytesRead === 0,
            "Input grew while reading");
        return data;
    } finally {
        await file.close();
    }
}

// A capture can exceed a checkpoint in size because scanners report duplicate
// symbols. Bound total work and line length independently of file or pipe chunks.
async function readFrameLines(stream, state, budget) {
    const line = Buffer.alloc(MAX_QR_TEXT + 1); // also accept CRLF
    let length = 0, number = 0, seen = false;
    function finishLine() {
        number++;
        requireValue(++budget.lines <= 262144, "Too many QR capture lines");
        if (length && line[length - 1] === 13) length--;
        if (length) {
            try {
                absorbSymbol(state, line.toString("latin1", 0, length));
            } catch (error) {
                throw new Error("Line " + number + ": " + error.message);
            }
            seen = true;
        }
        length = 0;
    }
    for await (const bytes of stream) {
        budget.bytes += bytes.length;
        requireValue(budget.bytes <= 128 * 1024 * 1024, "QR capture exceeds 128 MiB");
        let start = 0;
        while (start < bytes.length) {
            const lf = bytes.indexOf(10, start);
            const end = lf < 0 ? bytes.length : lf;
            requireValue(end - start <= line.length - length, "QR capture line too long");
            bytes.copy(line, length, start, end);
            length += end - start;
            if (lf < 0) break;
            finishLine();
            start = lf + 1;
        }
    }
    if (length) finishLine();
    return seen;
}

async function readFrameFile(path, state, budget) {
    if (path === "-") return readFrameLines(process.stdin, state, budget);
    const file = await open(path, constants.O_RDONLY | constants.O_NONBLOCK);
    try {
        requireValue((await file.stat()).isFile(), "Expected a regular QR capture file");
        return await readFrameLines(file.createReadStream({ autoClose: false }), state, budget);
    } finally {
        await file.close();
    }
}

function startRecordingWorker(filename, args, stdio) {
    const python = process.platform === "win32" ? "python" : "python3";
    const worker = fileURLToPath(new URL(filename, import.meta.url));
    const child = spawn(python, [worker, ...args], {
        stdio, windowsHide: true, timeout: 600_000, killSignal: "SIGKILL",
    });
    const settled = new Promise(resolve => {
        child.once("error", error => resolve({ error }));
        child.once("close", (code, signal) => resolve({ code, signal }));
    });
    let diagnostic = "";
    child.stderr.on("data", bytes => { diagnostic = (diagnostic + bytes.toString()).slice(-1024); });
    async function wait() {
        const { code, signal, error } = await settled;
        if (error) throw new Error("Cannot start the local Python QR helper: " + error.message);
        requireValue(code === 0, signal ? "QR helper was interrupted or timed out" :
            (diagnostic.trim() || "QR helper failed"));
    }
    return { child, wait };
}

async function readRecording(path, state, budget) {
    const { child, wait } = startRecordingWorker("./read-optical-recording.py", [path], ["ignore", "pipe", "pipe"]);
    let seen;
    try {
        seen = await readFrameLines(child.stdout, state, budget);
    } catch (error) {
        child.kill("SIGKILL");
        await wait().catch(() => {});
        throw error;
    }
    await wait();
    return seen;
}

async function readRequest(path, kind) {
    if (kind === "--request-file") {
        const bytes = await readBoundedFile(path, 1, 128 * 182);
        return parseRequestSet(Buffer.from(bytes).toString("latin1"));
    }
    const { child, wait } = startRecordingWorker("./read-optical-recording.py", [kind, path],
        ["ignore", "pipe", "pipe"]);
    const maxBytes = (kind === "--request-image" ? 1 : 128) * 181;
    let text = "";
    try {
        for await (const chunk of child.stdout) {
            requireValue(text.length + chunk.length <= maxBytes, "Too many repair requests in image");
            text += chunk.toString("latin1");
        }
        await wait();
    } catch (error) {
        child.kill("SIGKILL");
        await wait().catch(() => {});
        throw error;
    }
    return parseRequestSet(text);
}

async function writeRepairRecording(file, symbols, args = []) {
    // The child writes into the private staging file. Only the parent can
    // publish the animation, after the encoder closes successfully.
    const { child, wait } = startRecordingWorker("./write-optical-repair.py", args, ["pipe", file.fd, "pipe"]);
    let pipeError;
    child.stdin.on("error", error => { pipeError = error; });
    child.stdin.end(symbols.join("\n") + "\n", "ascii");
    await wait();
    if (pipeError) throw pipeError;
    requireValue((await file.stat()).size > 0, "QR helper produced an empty animation");
}

async function publish(output, write) {
    const parent = dirname(resolve(output));
    const staging = await mkdtemp(join(parent, ".ftqr-recover-"));
    const path = join(staging, "recovered.ftairgap");
    try {
        const file = await open(path, "wx", 0o600);
        try {
            await write(file);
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

const usage = `Usage: node scripts/recover-qr-checkpoints.mjs --output restored.ftairgap INPUT...
   or: node scripts/recover-qr-checkpoints.mjs --save-progress merged.ftqrprogress INPUT...
   or: node scripts/recover-qr-checkpoints.mjs --repair-apng repair.apng --source original.ftairgap [--page N] [INPUT...]
   or: node scripts/recover-qr-checkpoints.mjs --request-qr request.png [--page N] INPUT...
   or: node scripts/recover-qr-checkpoints.mjs --repair-apng repair.apng --source original.ftairgap --request-image request.png
Use --request-text OUT for one page or --request-all-text OUT for every incomplete page.
Use --request-file IN to answer either text format in one transfer.
Use --request-apng OUT to display every incomplete page request in one animation.
Answer that animation with --request-animation IN. Each frame must contain one readable page request.
Use --repair-mp4 repair.mp4 for a verified H.264 movie, or --repair-frames repair.txt for scanner text.
Use --repair-apng-set pages.zip for any number of missing pieces. Play its numbered animations, or use --recording pages.zip to read the entire reply.
APNG and MP4 repairs hold up to 256 symbols. MP4 output requires av with libx264.
Repair output contains one systematic symbol for each missing independent piece. Page numbers start at 1.
Inputs: a Mac/iPhone .ftqrprogress file, --frames FILE (or --frames - for stdin), or --recording FILE.
Recordings: PNG, APNG, JPEG, MP4, MOV and M4V. Install Python packages Pillow and zxing-cpp, plus av for movies.
A frame stream contains one decoded FTQR1 ciphertext symbol per line, from the same transfer.
Combine checkpoints and captures in any order. Use --save-progress to resume a partial scan.
Open the recovered encrypted FTAG in FrankenTerm with its original code or recipient key.
Existing destination files are preserved.`;

async function main(args) {
    if (args.length === 1 && (args[0] === "--help" || args[0] === "-h")) {
        console.log(usage);
        return;
    }
    const progress = args[0] === "--save-progress";
    const movieRepair = args[0] === "--repair-mp4";
    const animatedRepair = movieRepair || args[0] === "--repair-apng";
    const pageSet = args[0] === "--repair-apng-set";
    const repair = pageSet || animatedRepair || args[0] === "--repair-frames";
    const requestQR = args[0] === "--request-qr";
    const requestAnimation = args[0] === "--request-apng";
    const requestAll = requestAnimation || args[0] === "--request-all-text";
    const makeRequest = requestQR || requestAll || args[0] === "--request-text";
    requireValue((args[0] === "--output" || progress || repair || makeRequest) && args[1] && args.length >= 3, usage);
    let source = null, pageNumber = null, requestInput = null;
    const inputs = [];
    let usesStdin = false;
    for (let i = 2; i < args.length; i++) {
        if (repair && args[i] === "--source") {
            requireValue(source === null && args[i + 1], usage);
            source = args[++i];
            continue;
        }
        if (repair && ["--request-file", "--request-image", "--request-animation"].includes(args[i])) {
            requireValue(requestInput === null && args[i + 1], usage);
            requestInput = { kind: args[i], path: args[++i] };
            continue;
        }
        if ((repair || makeRequest) && args[i] === "--page") {
            requireValue(!requestAll, "Choose either all incomplete pages or a single page");
            const page = args[++i];
            requireValue(pageNumber === null && /^[1-9][0-9]{0,2}$/.test(page) && Number(page) <= 128,
                "Choose a page number from 1 to 128");
            pageNumber = Number(page);
            continue;
        }
        const kind = ["--frames", "--recording"].includes(args[i]) ? args[i] : "checkpoint";
        const path = kind === "checkpoint" ? args[i] : args[++i];
        requireValue(path && inputs.length < MAX_INPUTS, usage);
        if (kind === "--frames" && path === "-") {
            requireValue(!usesStdin, "Standard input can be read only once");
            usesStdin = true;
        }
        inputs.push({ path, kind });
    }
    requireValue(!repair || source !== null, usage);
    requireValue(!requestInput || (!inputs.length && pageNumber === null),
        "A repair request selects its own page and must be used without additional capture inputs");
    const state = {}, budget = { bytes: 0, lines: 0 };
    for (const { path, kind } of inputs) {
        try {
            if (kind === "--recording") {
                requireValue(await readRecording(path, state, budget), "Recording contained no FTQR1 ciphertext symbols");
            } else if (kind === "--frames") {
                requireValue(await readFrameFile(path, state, budget), "QR capture contained no symbols");
            } else {
                absorb(state, await readBoundedFile(path, 92, MAX_CHECKPOINT));
            }
        } catch (error) {
            throw new Error(path + ": " + error.message);
        }
    }
    if (makeRequest) {
        const texts = requestAll ? allPageRequests(state) : [requestForPage(state, pageNumber)];
        if (requestAnimation || requestQR) {
            const mode = requestAnimation ? "--request-animation" : "--request-image";
            await publish(args[1], file => writeRepairRecording(file, texts, [mode]));
        } else {
            await publish(args[1], file => file.writeFile(texts.join("\n") + "\n", "ascii"));
        }
        console.log("Saved repair request in " + args[1]);
        return;
    }
    if (repair) {
        const requests = requestInput ? await readRequest(requestInput.path, requestInput.kind) : null;
        const original = await readBoundedFile(source, 4170, MAX_ENVELOPE);
        const symbols = repairSymbols(state, original, pageNumber, animatedRepair ? 256 : Infinity, requests);
        await publish(args[1], async file => {
            if (pageSet) {
                await writeRepairRecording(file, symbols, ["--apng-set"]);
                requireValue((await file.stat()).size <= 256 * 1024 * 1024, "Repair set exceeds 256 MiB");
            } else if (animatedRepair) {
                await writeRepairRecording(file, symbols, movieRepair ? ["--mp4"] : []);
            } else {
                await file.writeFile(symbols.join("\n") + "\n", "ascii");
            }
        });
        console.log("Saved " + symbols.length + " QR repair symbols in " + args[1]);
        return;
    }
    const output = progress ? savedCheckpoint(state) : finish(state);
    await publish(args[1], file => file.writeFile(output));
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
