// bun web/wasm/term/inspect.ts <file.wasm>: list a module's imports and exports.
const path = process.argv[2];
if (!path) throw new Error("usage: bun inspect.ts <file.wasm>");
const mod = new WebAssembly.Module(await Bun.file(path).arrayBuffer());
console.log("imports:");
for (const i of WebAssembly.Module.imports(mod)) console.log(`  ${i.module}.${i.name} (${i.kind})`);
console.log("exports:");
for (const e of WebAssembly.Module.exports(mod)) console.log(`  ${e.name} (${e.kind})`);
