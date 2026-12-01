// FTQR1 framing follows FrankenTermKit/OpticalTransfer.swift. Bytewords and
// fountain selection are adapted from Blockchain Commons URKit / BCR-2024-001.
// Copyright © 2020 Blockchain Commons, LLC. SPDX-License-Identifier: BSD-2-Clause-Patent.
// See apps/apple/FrankenTermKit/THIRD_PARTY_NOTICES.md for the license and revision.
import { createHash } from "node:crypto";
import { Reader, cborHead, crc32, requireValue } from "./optical-wire.mjs";

export const MAX_QR_TEXT = 2048;
export const PAGE_BYTES = 32768;
export const MAX_ENVELOPE = 4 * 1024 * 1024;

const words = `able acid also apex aqua arch atom aunt away axis back bald barn belt beta bias
blue body brag brew bulb buzz calm cash cats chef city claw code cola cook cost
crux curl cusp cyan dark data days deli dice diet door down draw drop drum dull
duty each easy echo edge epic even exam exit eyes fact fair fern figs film fish
fizz flap flew flux foxy free frog fuel fund gala game gear gems gift girl glow
good gray grim guru gush gyro half hang hard hawk heat help high hill holy hope
horn huts iced idea idle inch inky into iris iron item jade jazz join jolt jowl
judo jugs jump junk jury keep keno kept keys kick kiln king kite kiwi knob lamb
lava lazy leaf legs liar limp lion list logo loud love luau luck lung main many
math maze memo menu meow mild mint miss monk nail navy need news next noon note
numb obey oboe omit onyx open oval owls paid part peck play plus poem pool pose
puff puma purr quad quiz race ramp real redo rich road rock roof ruby ruin runs
rust safe saga scar sets silk skew slot soap solo song stub surf swan taco task
taxi tent tied time tiny toil tomb toys trip tuna twin ugly undo unit urge user
vast very veto vial vibe view visa void vows wall wand warm wasp wave waxy webs
what when whiz wolf work yank yawn yell yoga yurt zaps zero zest zinc zone zoom`.split(/\s+/);
const alphabet = new Map(words.map((word, byte) => [(word[0] + word[3]).toUpperCase(), byte]));

function decodeBytewords(text) {
    requireValue(text.length >= 10 && text.length % 2 === 0, "Invalid Bytewords length");
    const bytes = Buffer.alloc(text.length / 2);
    for (let i = 0; i < bytes.length; i++) {
        const byte = alphabet.get(text.slice(2 * i, 2 * i + 2));
        requireValue(byte !== undefined, "Invalid Bytewords character");
        bytes[i] = byte;
    }
    const payload = bytes.subarray(0, -4);
    requireValue(crc32(payload) === bytes.readUInt32BE(bytes.length - 4), "Bytewords checksum mismatch");
    return payload;
}

function encodeBytewords(data) {
    const trailer = Buffer.alloc(4);
    trailer.writeUInt32BE(crc32(data));
    return Array.from(Buffer.concat([data, trailer]), byte => {
        const word = words[byte];
        return word[0] + word[3];
    }).join("").toUpperCase();
}

// A one-page receiver-to-sender QR. Its Bytewords CRC covers a canonical CBOR
// tuple [1, transferID, envelopeDigest, envelopeLength, pageIndex, missingBits].
// Bit 0 in each byte names the lowest numbered column in that group of eight.
const REPAIR_PREFIX = "FTREPAIR1/";
export function repairPartCount(length, index) {
    requireValue(Number.isInteger(length) && length >= 4170 && length <= MAX_ENVELOPE &&
        Number.isInteger(index) && index >= 0 && index < Math.ceil(length / PAGE_BYTES), "Invalid repair request page");
    const size = Math.min(PAGE_BYTES, length - index * PAGE_BYTES);
    return Math.ceil((size + cborHead(2, size).length) / 256);
}

export function encodeRepairRequest(identity, index, missing) {
    const count = repairPartCount(identity.length, index);
    const bits = Buffer.alloc(Math.ceil(count / 8));
    requireValue(missing.length > 0 && identity.id.length === 16 && identity.hash.length === 32,
        "Expected an incomplete page and transfer identity");
    for (const column of missing) {
        requireValue(Number.isInteger(column) && column >= 0 && column < count, "Invalid repair column");
        bits[column >> 3] |= 1 << (column & 7);
    }
    const body = Buffer.concat([cborHead(4, 6), cborHead(0, 1), cborHead(2, 16), identity.id,
        cborHead(2, 32), identity.hash, cborHead(0, identity.length), cborHead(0, index), cborHead(2, bits.length), bits]);
    return REPAIR_PREFIX + encodeBytewords(body);
}

export function parseRepairRequest(text) {
    requireValue(text.length <= 180 && text.startsWith(REPAIR_PREFIX), "Expected one FTREPAIR1 request");
    const reader = new Reader(decodeBytewords(text.slice(REPAIR_PREFIX.length)));
    reader.tuple(6);
    requireValue(reader.head(0) === 1, "Unsupported repair request version");
    const id = reader.bytesOf(16), hash = reader.bytesOf(32), length = reader.head(0), index = reader.head(0);
    const count = repairPartCount(length, index);
    const bits = reader.bytesOf(Math.ceil(count / 8));
    reader.finish();
    const columns = [];
    for (let i = 0; i < bits.length * 8; i++) {
        if (!(bits[i >> 3] & (1 << (i & 7)))) continue;
        requireValue(i < count, "Repair request contains a nonexistent column");
        columns.push(i);
    }
    requireValue(columns.length > 0, "Empty repair request");
    return { id, hash, length, index, columns };
}

// Systematic UR symbols use sequence = source column + 1. Sending a unit
// vector for each missing pivot complements the receiver's existing basis.
export function encodeSystematicSymbol(prefix, message, checksum, column) {
    if (message.length <= 256) return prefix + encodeBytewords(message);
    const count = Math.ceil(message.length / 256);
    const width = Math.ceil(message.length / count);
    const payload = Buffer.alloc(width);
    payload.set(message.subarray(column * width, (column + 1) * width));
    const sequence = column + 1;
    const part = Buffer.concat([cborHead(4, 5), cborHead(0, sequence), cborHead(0, count),
        cborHead(0, message.length), cborHead(0, checksum), cborHead(2, width), payload]);
    return prefix + sequence + "-" + count + "/" + encodeBytewords(part);
}

function decimal(text, maximum) {
    requireValue(/^(0|[1-9][0-9]{0,9})$/.test(text) && Number(text) <= maximum, "Invalid FTQR1 integer");
    return Number(text);
}

function hex(text, length) {
    requireValue(text.length === length * 2 && /^[0-9A-F]+$/.test(text), "Invalid FTQR1 identity or digest");
    return Buffer.from(text, "hex");
}

// Xoshiro256** is used only to reproduce the sender's public fragment indexes.
function fountainRandom(sequence, checksum) {
    const seed = Buffer.alloc(8);
    seed.writeUInt32BE(sequence);
    seed.writeUInt32BE(checksum, 4);
    const digest = createHash("sha256").update(seed).digest();
    const s = [0, 8, 16, 24].map(offset => digest.readBigUInt64BE(offset));
    function rotate(value, count) {
        return BigInt.asUintN(64, value << count) | (value >> (64n - count));
    }
    return () => {
        const result = BigInt.asUintN(64, rotate(BigInt.asUintN(64, s[1] * 5n), 7n) * 9n);
        const shift = BigInt.asUintN(64, s[1] << 17n);
        s[2] ^= s[0]; s[3] ^= s[1]; s[1] ^= s[2]; s[0] ^= s[3];
        s[2] ^= shift; s[3] = rotate(s[3], 45n);
        return Number(result) / 2 ** 64;
    };
}

// Sampling order and double-precision rounding are part of the wire format.
const degreeTables = new Map();
function degreeTable(count) {
    if (degreeTables.has(count)) return degreeTables.get(count);
    const weights = Array.from({ length: count }, (_, i) => 1 / (i + 1));
    const total = weights.reduce((a, b) => a + b);
    const scaled = weights.map(weight => weight * count / total);
    const small = [], large = [], probability = Array(count).fill(1), alias = Array(count).fill(0);
    for (let i = count - 1; i >= 0; i--) (scaled[i] < 1 ? small : large).push(i);
    while (small.length && large.length) {
        const low = small.pop(), high = large.pop();
        probability[low] = scaled[low];
        alias[low] = high;
        scaled[high] += scaled[low] - 1;
        (scaled[high] < 1 ? small : large).push(high);
    }
    const table = { probability, alias };
    degreeTables.set(count, table);
    return table;
}

export function fountainMask(sequence, count, checksum) {
    requireValue(Number.isInteger(count) && count >= 2 && count <= 129 &&
        Number.isInteger(sequence) && sequence >= 1 && sequence <= 0xffffffff &&
        Number.isInteger(checksum) && checksum >= 0 && checksum <= 0xffffffff, "Invalid fountain sequence");
    if (sequence <= count) return 1n << BigInt(sequence - 1);
    const random = fountainRandom(sequence, checksum);
    function index(length) {
        const i = Math.floor(random() * length);
        requireValue(i < length, "Invalid fountain random endpoint");
        return i;
    }
    const { probability, alias } = degreeTable(count);
    const slot = index(count);
    const degree = (random() < probability[slot] ? slot : alias[slot]) + 1;
    const remaining = Array.from({ length: count }, (_, i) => i);
    let mask = 0n;
    for (let i = 0; i < degree; i++) {
        const [column] = remaining.splice(index(remaining.length), 1);
        mask |= 1n << BigInt(column);
    }
    return mask;
}

export function parseOpticalSymbol(text) {
    requireValue(typeof text === "string" && text.length <= MAX_QR_TEXT && !/[^\x21-\x7e]/.test(text),
        "Invalid FTQR1 symbol");
    const fields = text.split("/");
    requireValue((fields.length === 8 || fields.length === 9) && fields[0] === "FTQR1" && fields[6] === "UR:BYTES",
        "Expected an FTQR1 ciphertext symbol");
    const id = hex(fields[1], 16), length = decimal(fields[2], MAX_ENVELOPE);
    const pages = fields[3].split("-");
    requireValue(length >= 4170 && pages.length === 2, "Invalid FTQR1 page extent");
    const index = decimal(pages[0], 127), pageCount = decimal(pages[1], 128);
    requireValue(index < pageCount && pageCount === Math.ceil(length / PAGE_BYTES), "Invalid FTQR1 page extent");
    const source = { id, length, hash: hex(fields[4], 32), index, pageHash: hex(fields[5], 32) };
    const pageLength = Math.min(PAGE_BYTES, length - index * PAGE_BYTES);
    const data = decodeBytewords(fields.at(-1)), reader = new Reader(data);
    if (fields.length === 8) {
        requireValue(data.length <= 256, "Invalid single-part page");
        const page = reader.bytesOf(pageLength);
        reader.finish();
        return { ...source, page };
    }
    const position = fields[7].split("-");
    requireValue(position.length === 2, "Invalid multipart sequence");
    reader.tuple(5);
    const sequence = reader.head(0), count = reader.head(0), messageLength = reader.head(0), checksum = reader.head(0);
    requireValue(sequence === decimal(position[0], 0xffffffff) && count === decimal(position[1], 129) &&
        messageLength === pageLength + (pageLength < 24 ? 1 : pageLength <= 255 ? 2 : 3) &&
        count === Math.ceil(messageLength / 256) && count >= 2, "Invalid multipart geometry or sequence");
    const payload = reader.bytesOf(Math.ceil(messageLength / count));
    reader.finish();
    return { ...source, count, messageLength, checksum, payload, mask: fountainMask(sequence, count, checksum) };
}
