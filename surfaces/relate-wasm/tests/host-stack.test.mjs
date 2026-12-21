// The joint host-stack budget (ADR-0982) holds under HALF of the default host
// stack: each construct nested at the parser's documented cap of 500, and a
// few mixes of two construct kinds, either run or are refused with the typed
// nesting error, and never overflow the host call stack. A statement that
// overflows poisons the whole module, so each probe runs in its own child
// process under `--stack-size`; a weight that is now too low (a deeper compiled
// frame, a new wasm-opt) fails here instead of silently eating the headroom.
// Needs the built bundle: node --test surfaces/relate-wasm/tests/host-stack.test.mjs
// (env RELATE_WASM_PKG overrides the bundle directory).
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { readFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { test } from "node:test";
import { fileURLToPath, pathToFileURL } from "node:url";

const here = fileURLToPath(import.meta.url);
const repo = resolve(dirname(here), "../../..");
const pkg = resolve(process.env.RELATE_WASM_PKG ?? join(repo, "surfaces/relate-wasm/pkg"));

const r = (s, n) => s.repeat(n);
// name -> statement builder over the nest depths (a, b).
const NESTS = {
  paren: (n) => `RETURN ${r("(", n)}1${r(")", n)}`,
  fn: (n) => `RETURN ${r("abs(", n)}1${r(")", n)}`,
  case: (n) => `RETURN ${r("CASE WHEN true THEN ", n)}1${r(" END", n)}`,
  map: (n) => `RETURN ${r("{a:", n)}1${r("}", n)}`,
  foreach: (n) => `${r("FOREACH (x IN [1] | ", n)}CREATE (:A)${r(")", n)}`,
  when: (n) => `${r("WHEN true THEN { ", n)}RETURN 1 AS x${r(" }", n)}`,
  callsub: (n) => `${r("CALL { ", n)}RETURN 1 AS x${r(" }", n)} RETURN x`,
  exists: (n) => `RETURN ${r("EXISTS { RETURN ", n)}1${r(" }", n)}`,
  count: (n) => `RETURN ${r("COUNT { RETURN ", n)}1${r(" }", n)}`,
  collect: (n) => `RETURN ${r("COLLECT { RETURN ", n)}1${r(" }", n)}`,
  existsInParens: (n, m) =>
    `RETURN ${r("EXISTS { RETURN ", n)}${r("(", m)}1${r(")", m)}${r(" }", n)}`,
  foreachInParens: (n, m) =>
    `${r("FOREACH (x IN [1] | ", n)}CREATE (:A {p: ${r("(", m)}1${r(")", m)}})${r(")", n)}`,
  callInCase: (n, m) =>
    `${r("CALL { ", n)}RETURN ${r("CASE WHEN true THEN ", m)}1${r(" END", m)} AS x${r(" }", n)} RETURN x`,
};

// Half of V8's default ~984 KB stack: the budget's stated headroom.
const HALF_STACK_KB = 480;

if (process.argv[2] === "child") {
  const [, , , name, a, b] = process.argv;
  const wasm = await import(pathToFileURL(join(pkg, "relate.js")).href);
  wasm.initSync({ module: readFileSync(join(pkg, "relate_bg.wasm")) });
  try {
    const db = new wasm.RelateDb(false, "hybrid-search,local-callables");
    const envelope = JSON.parse(db.execute(NESTS[name](Number(a), Number(b ?? 0))));
    const error = envelope.error ?? "";
    // `ran`: no error; `budget`: the host-stack budget's own nesting refusal.
    console.log(error === "" ? "ran" : error.includes("host stack budget") ? "budget" : `error: ${error}`);
  } catch (e) {
    console.log(`THROW ${String(e).slice(0, 80)}`);
  }
} else {
  const probe = (name, a, b) =>
    spawnSync(process.execPath, [`--stack-size=${HALF_STACK_KB}`, here, "child", name, a, b ?? 0], {
      encoding: "utf8",
      env: { ...process.env, RELATE_WASM_PKG: pkg },
    }).stdout.trim();

  test("every construct at the parser cap is refused by the budget, never a syntax error or a trap, under half the host stack", () => {
    for (const name of ["paren", "fn", "case", "map", "foreach", "when", "callsub", "exists", "count", "collect"]) {
      assert.equal(probe(name, 499), "budget", name);
    }
  });

  test("mixes of expression and body nesting at the budget edge hold, under half the host stack", () => {
    for (const [name, bodies, expressions] of [
      ["existsInParens", 40, 150],
      ["existsInParens", 60, 100],
      ["foreachInParens", 60, 150],
      ["foreachInParens", 100, 100],
      ["callInCase", 60, 150],
      ["callInCase", 90, 100],
    ]) {
      assert.match(probe(name, bodies, expressions), /^(ran|budget)$/, `${name} ${bodies}/${expressions}`);
    }
  });
}
