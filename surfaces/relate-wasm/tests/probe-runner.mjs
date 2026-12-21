// The probe runner shared by the wasm host-stack tests (ADR-0982): one nested
// statement per child process, because a statement that overflows the host
// call stack poisons the whole module. The child entry is this same file
// (`node [--stack-size=KB] probe-runner.mjs child NAME ARG...`); the parent
// side is `probe`. Needs the built bundle (env RELATE_WASM_PKG overrides the
// bundle directory).
import { spawnSync } from "node:child_process";
import { readFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const here = fileURLToPath(import.meta.url);
const repo = resolve(dirname(here), "../../..");
export const pkg = resolve(process.env.RELATE_WASM_PKG ?? join(repo, "surfaces/relate-wasm/pkg"));

/** Half of V8's default ~984 KB stack: the budget's stated headroom. */
export const HALF_STACK_KB = 480;

const r = (s, n) => s.repeat(n);
/** name -> statement builder over the nest depths (a, b). */
export const NESTS = {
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


/**
 * Run `NESTS[name](...args)` in a fresh child under `--stack-size=stackKb` and
 * return its verdict: `ran` (no error), `budget` (the host-stack budget's own
 * refusal), `error: <text>` (any other engine error) or `THROW <text>` (the
 * call threw: a trap or a host overflow).
 */
export function probe(name, args = [], { stackKb = HALF_STACK_KB } = {}) {
  return spawnSync(
    process.execPath,
    [`--stack-size=${stackKb}`, here, "child", name, ...args.map(String)],
    { encoding: "utf8", env: { ...process.env, RELATE_WASM_PKG: pkg } },
  ).stdout.trim();
}

if (process.argv[1] === here && process.argv[2] === "child") {
  const [, , , name, ...args] = process.argv;
  const wasm = await import(pathToFileURL(join(pkg, "relate.js")).href);
  wasm.initSync({ module: readFileSync(join(pkg, "relate_bg.wasm")) });
  try {
    const db = new wasm.RelateDb(false, "hybrid-search,local-callables");
    const envelope = JSON.parse(db.execute(NESTS[name](...args.map(Number))));
    const error = envelope.error ?? "";
    console.log(error === "" ? "ran" : error.includes("host stack budget") ? "budget" : `error: ${error}`);
  } catch (e) {
    console.log(`THROW ${String(e).slice(0, 80)}`);
  }
}
