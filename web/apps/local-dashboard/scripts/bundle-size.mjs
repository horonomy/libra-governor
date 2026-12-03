// Reports the gzipped size of everything a browser downloads for the app
// (ADR-0028 D3: at most 250 KB gzip in total). Run after `pnpm build`.
import { readdir, readFile, stat } from "node:fs/promises";
import { join, dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { gzipSync } from "node:zlib";

const dist = resolve(dirname(fileURLToPath(import.meta.url)), "../dist");
const BUDGET = 250 * 1000; // 250 KB, decimal, the stricter reading

async function walk(dir) {
  const out = [];
  for (const name of await readdir(dir)) {
    const p = join(dir, name);
    if ((await stat(p)).isDirectory()) out.push(...(await walk(p)));
    else out.push(p);
  }
  return out;
}

let total = 0;
for (const file of (await walk(dist)).sort()) {
  const gz = gzipSync(await readFile(file), { level: 9 }).length;
  total += gz;
  console.log(`${String(gz).padStart(8)} B gzip  ${file.slice(dist.length + 1)}`);
}
console.log(`${String(total).padStart(8)} B gzip  TOTAL (budget ${BUDGET} B)`);
if (total > BUDGET) {
  console.error("bundle:size FAILED: over budget");
  process.exit(1);
}
