// bun web/wasm/term/sizes.ts <file.wasm> [depth]
// Code bytes per crate (or per path prefix of `depth` segments), from the
// name section of an unstripped build (cargo build --profile release-names).
const [path, depthArg] = process.argv.slice(2);
if (!path) throw new Error("usage: bun sizes.ts <file.wasm> [depth]");
const depth = Number(depthArg ?? 1);
const b = new Uint8Array(await Bun.file(path).arrayBuffer());
let p = 8;
const leb = () => {
  let r = 0, s = 0, x: number;
  do { x = b[p++]; r += (x & 0x7f) * 2 ** s; s += 7; } while (x & 0x80);
  return r;
};
const str = () => { const n = leb(); const t = new TextDecoder().decode(b.subarray(p, p + n)); p += n; return t; };

let imported = 0;
const bodies: number[] = [];
const names = new Map<number, string>();
const sections: [string, number][] = [];
while (p < b.length) {
  const id = b[p++];
  const size = leb();
  const end = p + size;
  if (id === 0) {
    const name = str();
    sections.push([`custom:${name}`, size]);
    if (name === "name") {
      while (p < end) {
        const sub = b[p++];
        const len = leb();
        const subEnd = p + len;
        if (sub === 1) {
          const count = leb();
          for (let i = 0; i < count; i++) { const idx = leb(); names.set(idx, str()); }
        }
        p = subEnd;
      }
    }
  } else {
    sections.push([["custom", "type", "import", "function", "table", "memory", "global", "export", "start", "element", "code", "data", "datacount"][id] ?? `id${id}`, size]);
    if (id === 2) {
      const count = leb();
      for (let i = 0; i < count; i++) {
        str(); str();
        const kind = b[p++];
        if (kind === 0) { leb(); imported++; }
        else if (kind === 1) { p++; const f = leb(); leb(); if (f & 1) leb(); }
        else if (kind === 2) { const f = leb(); leb(); if (f & 1) leb(); }
        else if (kind === 3) { p += 2; }
      }
    } else if (id === 10) {
      const count = leb();
      for (let i = 0; i < count; i++) { const n = leb(); bodies.push(n); p += n; }
    }
  }
  p = end;
}

console.log("sections:");
for (const [n, s] of sections) console.log(`  ${n.padEnd(24)} ${s}`);

// Demangled legacy names look like `crate::module::item::h0123...`; v0 and
// generic impls start with `<`. Attribute to the first path segment(s).
const crateOf = (name: string) => {
  // v0 mangling (`NvMs9_NtNtCs<hash>_16frankenterm_term13terminalstate...`):
  // the first crate root `C[s<hash>_]<len><name>` is the defining crate.
  const v0 = /C(?:s[0-9A-Za-z]*_)?(\d+)/.exec(name);
  if (v0 && depth === 1) {
    const len = Number(v0[1]);
    const start = v0.index + v0[0].length;
    return name.slice(start, start + len);
  }
  let n = name.replace(/^_ZN|^_R/, "");
  n = n.replace(/^<+/, "");
  const parts = n.split("::").map((s) => s.replace(/[<>&* ].*$/, ""));
  return parts.slice(0, depth).join("::") || name.slice(0, 40);
};
const per = new Map<string, number>();
let total = 0;
bodies.forEach((size, i) => {
  const key = crateOf(names.get(imported + i) ?? "?");
  per.set(key, (per.get(key) ?? 0) + size);
  total += size;
});
console.log(`code bytes: ${total} in ${bodies.length} functions`);
for (const [k, v] of [...per].sort((a, c) => c[1] - a[1]).slice(0, 40)) {
  console.log(`  ${String(v).padStart(8)}  ${(100 * v / total).toFixed(1).padStart(5)}%  ${k}`);
}
