// A large `paramsJson` decodes in one pass (REL8-1358): a 5M-integer list
// binds and answers (the tree route held three trees and reached 2.1 GiB of
// linear memory before refusing), and one twice that size is refused with the
// engine's typed resource-limit envelope, not a trap — the handle, and the
// module, stay usable. Needs the built bundle:
// node --test surfaces/relate-wasm/tests/large-param.test.mjs
// (env RELATE_WASM_PKG overrides the bundle directory).
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { test } from "node:test";
import { fileURLToPath, pathToFileURL } from "node:url";

const repo = resolve(dirname(fileURLToPath(import.meta.url)), "../../..");
const pkg = resolve(process.env.RELATE_WASM_PKG ?? join(repo, "surfaces/relate-wasm/pkg"));
const wasm = await import(pathToFileURL(join(pkg, "relate.js")).href);
const exports = wasm.initSync({ module: readFileSync(join(pkg, "relate_bg.wasm")) });
const { parseEnvelope } = await import(pathToFileURL(join(pkg, "envelope.js")).href);
const { isWasmTrap } = await import(pathToFileURL(join(pkg, "trap.js")).href);

const params = (n) => JSON.stringify({ rows: Array.from({ length: n }, (_, i) => i) });
const MIB = 1024 * 1024;
const mib = () => exports.memory.buffer.byteLength / MIB;

test("a 5M-integer parameter binds and stays well under the linear-memory backstop", () => {
  const db = new wasm.RelateDb();
  const out = parseEnvelope(db.execute("RETURN size($rows) AS n", params(5_000_000)));
  assert.equal(out.error, null);
  assert.deepEqual(out.rows, [{ n: 5_000_000 }]);
  // The tree route reached 2168 MiB; one pass stays under 1 GiB.
  assert.ok(mib() < 1024, `linear memory is ${mib()} MiB`);
});

test("a 10M-integer parameter is refused with a typed error and the module survives", () => {
  const db = new wasm.RelateDb();
  let text;
  try {
    text = db.execute("RETURN size($rows) AS n", params(10_000_000));
  } catch (e) {
    assert.fail(`threw (trap=${isWasmTrap(e)}): ${e.message}`);
  }
  assert.match(parseEnvelope(text).error, /resource limit exceeded: wasm-default-memory-limit/);
  assert.deepEqual(parseEnvelope(db.execute("RETURN 1 AS one")).rows, [{ one: 1 }]);
  db.free();
});
