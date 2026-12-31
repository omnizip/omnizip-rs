// Node helper for scripts/determinism_matrix.py: encode stdin with the npm WASM package.
import { readFileSync } from "node:fs";
import path from "node:path";
import { pathToFileURL } from "node:url";

const [moduleDir, codec, levelText] = process.argv.slice(2);
const mod = await import(pathToFileURL(path.join(moduleDir, "index.js")).href);
mod.initSync({ module: readFileSync(path.join(moduleDir, "omnizip_wasm_bg.wasm")) });
const data = readFileSync(0);
const level = levelText === "" ? undefined : Number(levelText);
const out = mod.compress(new Uint8Array(data), codec, level);
process.stdout.write(Buffer.from(out));
