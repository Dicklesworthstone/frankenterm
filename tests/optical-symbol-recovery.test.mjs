import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import { existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { fountainMask, parseOpticalSymbol } from "../scripts/optical-symbol.mjs";
import { crc32 } from "../scripts/optical-wire.mjs";

const script = fileURLToPath(new URL("../scripts/recover-qr-checkpoints.mjs", import.meta.url));
const fixtureDir = new URL("../fixtures/ios-airgap/", import.meta.url);
const vector = JSON.parse(readFileSync(new URL("ftag-v1-code-vectors.json", fixtureDir))).vectors
  .find(entry => entry.name === "code-v1-codec-0");

// Independently sealed the existing FTAG vector with Node's ChaCha20-Poly1305,
// then sampled the first full-rank set of repair parts from @ngraveio/bc-ur 1.1.13
// UREncoder(UR.fromBuffer(envelope), 256, 17). No systematic parts are present.
const capture = fileURLToPath(new URL("ftqr1-repair-symbols.txt", fixtureDir));
const symbols = readFileSync(capture, "ascii").trimEnd().split("\n");

function workspace(t) {
  const dir = mkdtempSync(join(tmpdir(), "ftqr-symbol-test-"));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  return dir;
}

function run(args, input) {
  const result = spawnSync(process.execPath, [script, ...args], { input, encoding: "utf8", timeout: 10000 });
  assert.ifError(result.error);
  assert.equal(result.signal, null);
  return result;
}

function succeed(args, input) {
  const result = run(args, input);
  assert.equal(result.status, 0, result.stderr);
}

function reject(args, input, reason) {
  const result = run(args, input);
  assert.equal(result.status, 1, result.stdout + result.stderr);
  assert.match(result.stderr, reason);
}

function verifyEnvelope(path) {
  const bytes = readFileSync(path);
  assert.equal(bytes.length, vector.envelope_length);
  assert.equal(createHash("sha256").update(bytes).digest("hex"), vector.envelope_sha256);
  assert.equal(bytes.subarray(-16).toString("hex"), vector.tag_hex);
}

test("matches published CRC and fountain choices used in the native Swift consensus vectors", () => {
  assert.equal(crc32(Buffer.from("Wolf")), 0x598c84dc);
  // CRC-32 of 1024 bytes produced by the reference Xoshiro256 seeded with "Wolf".
  const checksum = 0x2f19f3bb;
  const columns = [
    [9], [2, 5, 6, 8, 9, 10], [8], [1, 5], [1],
    [0, 2, 4, 5, 8, 10], [5], [2], [2], [0, 1, 3, 4, 5, 7, 9, 10],
  ];
  for (const [offset, selected] of columns.entries()) {
    const expected = selected.reduce((mask, i) => mask | (1n << BigInt(i)), 0n);
    assert.equal(fountainMask(12 + offset, 11, checksum), expected);
  }
  // Independent BC-UR chooseFragments vectors crossing 64-bit mask words.
  assert.equal(fountainMask(129, 129, 0x12345678), 1n << 128n);
  assert.equal(fountainMask(0xf1234567, 129, 0x12345678), 0x17edfddf5ffffafb9effeaeff97fbecf7n);
});

test("reads a BC-UR single-part tail page and rejects damaged or noncanonical symbols", () => {
  const page = Buffer.alloc(74, 0xa5);
  const digest = createHash("sha256").update(page).digest("hex").toUpperCase();
  // BC-UR single-part encoding of a 74-byte CBOR byte string filled with 0xa5.
  const uri = "UR:BYTES/HDGE" + "ON".repeat(74) + "FRKTVDTE";
  const symbol = ["FTQR1", "A3".repeat(16), "32842", "1-2", "0F".repeat(32), digest, uri].join("/");
  const parsed = parseOpticalSymbol(symbol);
  assert.equal(parsed.index, 1);
  assert.equal(parsed.length, 32842);
  assert.deepEqual(Buffer.from(parsed.page), page);
  const bad = [
    symbol.slice(0, -2) + "ON", symbol + " ", symbol.toLowerCase(),
    symbol.replace("/1-2/", "/2-2/"), symbol.replace("/32842/", "/032842/"),
    symbols[0].replace("/18-17/", "/19-17/"),
  ];
  for (const malformed of bad) assert.throws(() => parseOpticalSymbol(malformed));
});

test("recovers the golden FTAG using only repair symbols from an independent encoder", t => {
  assert.deepEqual(symbols.map(s => s.split("/")[7]), [
    "18-17", "19-17", "20-17", "21-17", "22-17", "23-17", "24-17", "25-17",
    "26-17", "29-17", "30-17", "31-17", "32-17", "33-17", "34-17", "35-17", "40-17",
  ]);
  const dir = workspace(t);
  const output = join(dir, "archive.ftairgap");
  succeed(["--output", output, "--frames", capture]);
  verifyEnvelope(output);
  const reversed = join(dir, "reordered.ftairgap");
  // Multiple duplicates, blank lines, CRLF and a final unterminated line.
  const stream = ["", ...symbols.slice().reverse(), "", symbols[0], symbols[0]].join("\r\n");
  succeed(["--output", reversed, "--frames", "-"], stream);
  assert.deepEqual(readFileSync(reversed), readFileSync(output));
});

test("checkpoints an interrupted QR capture and resumes with complementary frames in either order", t => {
  const dir = workspace(t);
  const progress = join(dir, "camera.ftqrprogress");
  const output = join(dir, "archive.ftairgap");
  const first = symbols.slice(0, 8).join("\n");
  const rest = symbols.slice(8).join("\n");
  succeed(["--save-progress", progress, "--frames", "-"], first);
  assert.equal(readFileSync(progress).subarray(0, 4).toString("ascii"), "FTDC");
  reject(["--output", output, progress], undefined, /independent pieces needed/i);
  assert.equal(existsSync(output), false);
  succeed(["--output", output, progress, "--frames", "-"], rest);
  verifyEnvelope(output);
  const reversed = join(dir, "frames-first.ftairgap");
  succeed(["--output", reversed, "--frames", "-", progress], rest);
  verifyEnvelope(reversed);
});

test("foreign or contradictory frames still fail after a full-rank capture", t => {
  const dir = workspace(t);
  const output = join(dir, "archive.ftairgap");
  const fields = symbols[0].split("/");
  fields[1] = "00".repeat(16);
  reject(["--output", output, "--frames", capture, "--frames", "-"], fields.join("/"), /different transfers/i);
  assert.equal(existsSync(output), false);

  // BC-UR independently re-encoded the first part after flipping one payload bit.
  // The outer Bytewords CRC is valid. The equation contradicts both partial and verified state.
  assert.equal(symbols[0].slice(-10), "PTDAPLMUSP");
  const contradiction = symbols[0].slice(0, -10) + "PDGMPTOTHY";
  for (const prefix of [[symbols[0]], symbols]) {
    reject(["--save-progress", output, "--frames", "-"], [...prefix, contradiction].join("\n"),
      /contradictory.*equation/i);
    assert.equal(existsSync(output), false);
  }
});

test("bounded line input and exclusive publication preserve an existing destination", t => {
  const dir = workspace(t);
  const output = join(dir, "existing.ftairgap");
  writeFileSync(output, "prior file");
  reject(["--output", output, "--frames", "-"], "A".repeat(2049) + "\r\n", /line too long/i);
  reject(["--output", output, "--frames", capture], undefined, /EEXIST/i);
  assert.equal(readFileSync(output, "utf8"), "prior file");
});

test("sender repairs exactly the missing rank of a partially recovered encrypted workspace", t => {
  const dir = workspace(t);
  const original = join(dir, "original.ftairgap");
  const partial = join(dir, "scan.ftqrprogress");
  const repaired = join(dir, "recovered.ftairgap");
  const repair = join(dir, "repair.txt");
  succeed(["--output", original, "--frames", capture]);
  succeed(["--save-progress", partial, "--frames", "-"], symbols.slice(0, 8).join("\n"));
  succeed(["--repair-frames", repair, "--source", original, partial]);
  const lines = readFileSync(repair, "ascii").trimEnd().split("\n");
  assert.equal(lines.length, 17 - 8);
  const masks = lines.map(line => parseOpticalSymbol(line).mask);
  assert.equal(new Set(masks).size, masks.length);
  assert.ok(masks.every(mask => mask > 0n && (mask & (mask - 1n)) === 0n));
  reject(["--output", repaired, partial, "--frames", "-"], lines.slice(1).join("\n"), /independent pieces/);
  succeed(["--output", repaired, partial, "--frames", repair]);
  verifyEnvelope(repaired);
  reject(["--repair-frames", join(dir, "redundant.txt"), "--source", original, partial,
    "--frames", repair], undefined, /no missing/i);

  // This intact-CRC observation is independent by itself. The original
  // encrypted envelope is the oracle that rejects its incorrect payload.
  const poisoned = symbols[0].slice(0, -10) + "PDGMPTOTHY";
  const refused = join(dir, "bad.txt");
  reject(["--repair-frames", refused, "--source", original, "--frames", "-"], poisoned, /contradictory/i);
  assert.equal(existsSync(refused), false);
});

test("one-based page repair emits the short final page and checks its source", t => {
  const dir = workspace(t);
  const source = Buffer.alloc(32842, 0xa5);
  source.write("FTAG");
  source[4] = 1; source[5] = 1; source.writeUInt16BE(0, 6);
  source.writeUInt32BE(8 * 4096 + 16, 24);
  source.writeUInt16BE(28, 28);
  const original = join(dir, "large.ftairgap");
  const repair = join(dir, "tail.txt");
  writeFileSync(original, source);
  succeed(["--repair-frames", repair, "--source", original, "--page", "2"]);
  const tail = parseOpticalSymbol(readFileSync(repair, "ascii").trimEnd());
  assert.equal(tail.index, 1);
  assert.deepEqual(Buffer.from(tail.page), source.subarray(32768));
  const refused = join(dir, "wrong.txt");
  reject(["--repair-frames", refused, "--source", original, "--page", "3"], undefined, /page number/i);
  reject(["--repair-frames", refused, "--source", original, "--frames", capture], undefined, /different transfers/i);
  assert.equal(existsSync(refused), false);
});

test("one receiver request repairs a partial page without giving the sender the checkpoint", t => {
  const dir = workspace(t);
  const request = join(dir, "request.txt"), original = join(dir, "original.ftairgap");
  const answer = join(dir, "answer.txt"), output = join(dir, "received.ftairgap");
  const partial = symbols.slice(0, 8).join("\n");
  succeed(["--request-text", request, "--frames", "-"], partial);
  const wire = readFileSync(request, "ascii");
  assert.equal(wire.trimEnd(), "FTREPAIR1/LNADGDDYEHEYEOEEECENEMETESFTFRFNFSFMFHHDCXIOFLNTGEYAWFWYCPBWAEWMCMPMSKPMDKFWWDTNWPSFHFCXAASTEOSWDKJOJPZCEECFBEGEAEFXETTEADJTKKFEPY");
  succeed(["--output", original, "--frames", capture]);
  succeed(["--repair-frames", answer, "--source", original, "--request-file", request]);
  assert.equal(readFileSync(answer, "ascii").trimEnd().split("\n").length, 9);
  succeed(["--output", output, "--frames", "-", "--frames", answer], partial);
  verifyEnvelope(output);

  const bad = join(dir, "refused.txt"), other = join(dir, "other.ftairgap");
  const bytes = readFileSync(original);
  bytes[bytes.length - 1] ^= 1;
  writeFileSync(other, bytes);
  reject(["--repair-frames", bad, "--source", other, "--request-file", request], undefined, /different transfers/);
  reject(["--repair-frames", bad, "--source", original, "--page", "1", "--request-file", request], undefined, /own page/);
  writeFileSync(request, wire.trimEnd().slice(0, -2) + "AE\n");
  reject(["--repair-frames", bad, "--source", original, "--request-file", request], undefined, /checksum mismatch/);
  assert.equal(existsSync(bad), false);
});

test("repair requests cover every bit of a 129-part page and a single-part tail", async () => {
  const { encodeRepairRequest, parseRepairRequest } = await import("../scripts/optical-symbol.mjs");
  const identity = { id: Buffer.alloc(16), hash: Buffer.alloc(32), length: 32842 };
  for (const [index, columns] of [[0, [0, 7, 8, 63, 64, 127, 128]], [1, [0]]]) {
    const wire = encodeRepairRequest(identity, index, columns);
    const parsed = parseRepairRequest(wire);
    assert.deepEqual(parsed, { ...identity, index, columns });
    for (const bad of [wire + "AE", wire.toLowerCase(), "FTCODE1:wrong", wire.repeat(2)]) {
      assert.throws(() => parseRepairRequest(bad));
    }
  }
  for (const [index, columns] of [[1, [1]], [0, [129]], [2, [0]], [0, []]]) {
    assert.throws(() => encodeRepairRequest(identity, index, columns));
  }
});

test("one request set repairs partial and unseen pages while skipping complete pages", t => {
  const dir = workspace(t);
  const path = name => join(dir, name);
  const source = Buffer.alloc(3 * 32768 + 74, 0xa5);
  source.write("FTAG");
  source[4] = 1; source[5] = 1; source.writeUInt16BE(0, 6);
  source.writeUInt32BE(source.length - 58, 24);
  source.writeUInt16BE(28, 28);
  writeFileSync(path("original"), source);
  succeed(["--repair-frames", path("all"), "--source", path("original")]);
  const lines = readFileSync(path("all"), "ascii").trimEnd().split("\n");
  // Keep the middle 127 pieces of page 1 and all of page 3. Pages 2 and 4
  // have never been seen. Page 4 is a single-part UR.
  const kept = [...lines.slice(1, 128), ...lines.slice(258, 387)].join("\n");
  succeed(["--save-progress", path("progress"), "--frames", "-"], kept);
  succeed(["--request-all-text", path("request"), path("progress")]);
  const requests = readFileSync(path("request"), "ascii").trimEnd().split("\n");
  assert.equal(requests.length, 3);
  writeFileSync(path("unordered"), requests.slice().reverse().join("\r\n"));
  succeed(["--repair-frames", path("answer"), "--source", path("original"), "--request-file", path("unordered")]);
  const answer = readFileSync(path("answer"), "ascii").trimEnd().split("\n");
  assert.deepEqual(answer, [lines[0], lines[128], ...lines.slice(129, 258), lines[387]]);
  succeed(["--output", path("recovered"), path("progress"), "--frames", path("answer")]);
  assert.deepEqual(readFileSync(path("recovered")), source);

  const refused = path("refused");
  reject(["--request-all-text", refused, "--page", "2", path("progress")], undefined, /all incomplete pages/);
  reject(["--request-all-text", refused, "--frames", path("all")], undefined, /already complete/);
  writeFileSync(path("repeated"), [requests[0], requests[0]].join("\n"));
  reject(["--repair-frames", refused, "--source", path("original"), "--request-file", path("repeated")],
    undefined, /repeated page/i);
  succeed(["--request-text", path("foreign"), "--frames", "-"], symbols[0]);
  writeFileSync(path("mixed"), requests[0] + "\n" + readFileSync(path("foreign"), "ascii"));
  reject(["--repair-frames", refused, "--source", path("original"), "--request-file", path("mixed")],
    undefined, /different transfers/);
  assert.equal(existsSync(refused), false);
});
