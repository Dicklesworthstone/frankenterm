import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { createHash } from "node:crypto";
import test from "node:test";
import { mergeCheckpoints, recoverCheckpoints } from "../scripts/recover-qr-checkpoints.mjs";

const sha256 = (bytes) => createHash("sha256").update(bytes).digest();
const checksumDomain = Buffer.from("FrankenTerm/FTDC/v1/checksum\0");

// Build a valid FTAG v1 code-mode header. Recovery treats the ciphertext as
// opaque: neither these tests nor the checkpoint merger decrypt it.
function envelope(seed = 1, ciphertextLength = 4112) {
  const header = Buffer.alloc(58);
  header.write("FTAG", 0, "ascii");
  header[4] = 1;
  header[5] = 1;
  header.fill(seed, 8, 24);
  header.writeUInt32BE(ciphertextLength, 24);
  header.writeUInt16BE(28, 28);
  header.fill(0x32, 30, 46);
  header.fill(0x43, 46);
  const ciphertext = Buffer.alloc(ciphertextLength);
  for (let i = 0; i < ciphertext.length; i++) ciphertext[i] = (i * 29 + seed) & 255;
  return Buffer.concat([header, ciphertext]);
}

// Only the three definite-length CBOR types emitted by the Swift producer.
function head(major, n) {
  if (n < 24) return Buffer.from([(major << 5) | n]);
  const bytes = n < 256 ? 1 : n < 65536 ? 2 : 4;
  const tag = bytes === 1 ? 24 : bytes === 2 ? 25 : 26;
  const result = Buffer.alloc(1 + bytes);
  result[0] = (major << 5) | tag;
  result.writeUIntBE(n, 1, bytes);
  return result;
}

function encode(value) {
  if (typeof value === "number") return head(0, value);
  if (Buffer.isBuffer(value)) return Buffer.concat([head(2, value.length), value]);
  return Buffer.concat([head(4, value.length), ...value.map(encode)]);
}

function crc32(bytes) {
  let crc = 0xffffffff;
  for (const byte of bytes) {
    crc ^= byte;
    for (let i = 0; i < 8; i++) crc = (crc >>> 1) ^ ((crc & 1) ? 0xedb88320 : 0);
  }
  return (~crc) >>> 0;
}

function wrap(source, entries) {
  const data = Buffer.concat([Buffer.from("FTDC"), encode([
    1, source.subarray(8, 24), sha256(source), source.length, entries,
  ])]);
  return Buffer.concat([data, sha256(Buffer.concat([checksumDomain, data]))]);
}

// The native fountain message contains a CBOR byte string. Its length and CRC
// include the CBOR prefix. Padding applies to the last fragment only.
function fixture(source = envelope(), pageIndex = 0) {
  const page = source.subarray(pageIndex * 32768, (pageIndex + 1) * 32768);
  const message = encode(page);
  const count = Math.ceil(message.length / 256);
  const width = Math.ceil(message.length / count);
  const padded = Buffer.alloc(width * count);
  message.copy(padded);
  function row(indices) {
    let bits = 0n;
    const payload = Buffer.alloc(width);
    for (const column of indices) {
      bits |= 1n << BigInt(column);
      for (let i = 0; i < width; i++) payload[i] ^= padded[column * width + i];
    }
    const mask = Buffer.alloc(8 * Math.ceil(count / 64));
    for (let offset = 0; offset < mask.length; offset += 8) {
      mask.writeBigUInt64BE(BigInt.asUintN(64, bits), offset);
      bits >>= 64n;
    }
    return [indices[0], mask, payload];
  }
  function partial(rows) {
    return wrap(source, [[pageIndex, sha256(page), 1, [count, message.length, crc32(message), rows]]]);
  }
  // First input has every pivot except the last. Second has no singleton
  // equation for the last fragment: solving requires XOR across checkpoints.
  const left = partial(Array.from({ length: count - 1 }, (_, i) => row([i])));
  const right = partial([row([0, count - 1])]);
  return { source, count, left, right, row, partial };
}

test("complementary native FTDC equations recover exact FTAG bytes in either order", () => {
  const { source, left, right } = fixture();
  assert.equal(source.length, 4170);
  assert.throws(() => recoverCheckpoints([left]));
  assert.throws(() => recoverCheckpoints([right]));
  const originals = [Buffer.from(left), Buffer.from(right)];
  for (const checkpoints of [[left, right], [right, left]]) {
    assert.deepEqual(Buffer.from(recoverCheckpoints(checkpoints)), source);
  }
  assert.deepEqual([left, right], originals);
});

test("duplicate and linearly dependent observations add no rank", () => {
  const { source, left, right, row, partial } = fixture();
  const dependent = partial([row([0, 1])]);
  assert.throws(() => recoverCheckpoints([left, left, dependent]));
  assert.deepEqual(Buffer.from(recoverCheckpoints([dependent, left, left, right])), source);
});

test("conflicting equations with intact checkpoint checksums are rejected", () => {
  const { left, right, row, partial } = fixture();
  const inconsistent = row([0, 1]);
  inconsistent[2][1] ^= 0x80;
  const conflict = partial([inconsistent]);
  const original = Buffer.from(left);
  assert.throws(() => recoverCheckpoints([left, conflict, right]));
  assert.throws(() => recoverCheckpoints([left, right, conflict]));
  assert.deepEqual(left, original);
});

test("foreign transfers, truncated checkpoints and damaged trailers cannot supply missing rank", () => {
  const { source, left, right } = fixture();
  const foreign = fixture(envelope(2));
  const damaged = Buffer.from(right);
  damaged[damaged.length - 1] ^= 1;
  for (const bad of [foreign.right, right.subarray(0, -1), damaged]) {
    assert.throws(() => recoverCheckpoints([left, bad]));
    assert.throws(() => recoverCheckpoints([left, right, bad]));
  }
  assert.deepEqual(Buffer.from(recoverCheckpoints([left, right])), source);
});

function verifiedPage(source, pageIndex) {
  const page = source.subarray(pageIndex * 32768, (pageIndex + 1) * 32768);
  return [pageIndex, sha256(page), 0, page];
}

test("one already-verified checkpoint returns the exact envelope", () => {
  const source = envelope();
  const checkpoint = wrap(source, [verifiedPage(source, 0)]);
  assert.deepEqual(Buffer.from(recoverCheckpoints([checkpoint])), source);
  const bad = wrap(source, [[0, Buffer.alloc(32), 0, source]]);
  assert.throws(() => recoverCheckpoints([checkpoint, bad]));
});

test("multiword equations and out-of-order verified pages preserve their original offsets", () => {
  const source = envelope(7, 32784);
  const { count, row, partial } = fixture(source);
  assert.equal(count, 129);
  const left = partial(Array.from({ length: count }, (_, i) => i)
    .filter((i) => i !== 64).map((i) => row([i])));
  const right = partial([row([63, 64])]);
  const tail = wrap(source, [verifiedPage(source, 1)]);
  assert.throws(() => recoverCheckpoints([right, left]));
  assert.throws(() => recoverCheckpoints([tail, left]));
  assert.deepEqual(Buffer.from(recoverCheckpoints([tail, right, left])), source);
  assert.deepEqual(Buffer.from(recoverCheckpoints([left, tail, right])), source);
});

test("CLI publishes exact bytes once and leaves insufficient output unpublished", () => {
  const directory = mkdtempSync(join(tmpdir(), "ft-checkpoint-test-"));
  try {
    const { source, left, right } = fixture();
    const a = join(directory, "left.ftqrprogress");
    const b = join(directory, "right.ftqrprogress");
    const destination = join(directory, "restored.ftairgap");
    const incomplete = join(directory, "incomplete.ftairgap");
    writeFileSync(a, left);
    writeFileSync(b, right);
    const script = fileURLToPath(new URL("../scripts/recover-qr-checkpoints.mjs", import.meta.url));
    function run(output, inputs) {
      const result = spawnSync(process.execPath, [script, "--output", output, ...inputs], { encoding: "utf8" });
      assert.ifError(result.error);
      assert.equal(result.signal, null);
      return result;
    }

    const first = run(destination, [a, b]);
    assert.equal(first.status, 0, first.stderr);
    assert.deepEqual(readFileSync(destination), source);

    const sentinel = Buffer.from("operator's existing workspace");
    writeFileSync(destination, sentinel);
    assert.notEqual(run(destination, [b, a]).status, 0);
    assert.deepEqual(readFileSync(destination), sentinel);
    assert.notEqual(run(incomplete, [a]).status, 0);
    assert.equal(existsSync(incomplete), false);
  } finally {
    rmSync(directory, { recursive: true, force: true });
  }
});

test("merged FTDC preserves unfinished equations for another scan", () => {
  const { source, count, row, partial } = fixture();
  const a = partial([row([0, 1])]);
  const b = partial([row([1])]);
  const merged = Buffer.from(mergeCheckpoints([a, a, b]));
  assert.deepEqual(merged, partial([row([0, 1]), row([1])]));
  assert.throws(() => recoverCheckpoints([merged]));
  const remaining = partial(Array.from({length: count - 2}, (_, i) => row([i + 2])));
  assert.deepEqual(Buffer.from(recoverCheckpoints([merged, remaining])), source);
  const completed = Buffer.from(mergeCheckpoints([remaining, merged]));
  assert.deepEqual(completed, wrap(source, [verifiedPage(source, 0)]));
});

test("--save-progress publishes a checkpoint that --output can finish", () => {
  const directory = mkdtempSync(join(tmpdir(), "ftqr-progress-"));
  try {
    const { left, right, source } = fixture();
    const script = fileURLToPath(new URL("../scripts/recover-qr-checkpoints.mjs", import.meta.url));
    const file = name => join(directory, name);
    writeFileSync(file("left"), left);
    writeFileSync(file("right"), right);
    const save = spawnSync(process.execPath, [script, "--save-progress", file("merged.ftqrprogress"), file("left")]);
    assert.equal(save.status, 0, save.stderr.toString());
    const finish = spawnSync(process.execPath, [script, "--output", file("result.ftairgap"), file("merged.ftqrprogress"), file("right")]);
    assert.equal(finish.status, 0, finish.stderr.toString());
    assert.deepEqual(readFileSync(file("result.ftairgap")), source);
  } finally {
    rmSync(directory, { recursive: true, force: true });
  }
});
