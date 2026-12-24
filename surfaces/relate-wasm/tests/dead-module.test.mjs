// The module's liveness latch (ADR-0982): after a trap or panic every later
// call is refused with the typed `engine poisoned` message, never run — on
// the handle that trapped, on another handle, and on a new open. A trap kills
// the whole instance, so each case runs in its own child process.
//
// Needs a bundle built with the test-only `trap-probe` feature (it exports
// `RelateDb.trapForTest`), never a shipped one:
//   RELATE_WASM_CARGO_FEATURES=trap-probe BUILD_WASM_OUT_DIR=/tmp/pkg-probe \
//     bash scripts/build-wasm.sh --mode release
//   RELATE_WASM_PKG=/tmp/pkg-probe node --test surfaces/relate-wasm/tests/dead-module.test.mjs
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { readFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { test } from "node:test";
import { fileURLToPath, pathToFileURL } from "node:url";
import { isWasmTrap } from "../js/trap.js";
import { ENVELOPE_SLOTS, LATCH_BLOCK, POISONED, THROWING_SLOTS, assertRefusals } from "./judges.mjs";

const here = fileURLToPath(import.meta.url);
const repo = resolve(dirname(here), "../../..");
const pkg = resolve(process.env.RELATE_WASM_PKG ?? join(repo, "surfaces/relate-wasm/pkg"));

/** How the child kills (or re-enters) the module: the one vocabulary both sides use. */
const FORCED = ["panic", "trap"];
const REENTRY = "reentry";
const MODES = [...FORCED, REENTRY];

if (process.argv[2] === "child") {
  const how = process.argv[3];
  const wasm = await import(pathToFileURL(join(pkg, "relate.js")).href);
  wasm.initSync({ module: readFileSync(join(pkg, "relate_bg.wasm")) });
  const db = new wasm.RelateDb();
  const other = new wasm.RelateDb();
  // Bundle bytes taken while the module is healthy: the dead module then
  // refuses to clone them, as every constructor refuses.
  const bundle = db.exportBundle();
  const out = {};
  const attempt = (f) => {
    try {
      return { value: f() };
    } catch (e) {
      // Every refusal and every forced trap is an Error; anything else is a bug in the module.
      if (!(e instanceof Error)) throw new TypeError(`thrown value is not an Error: ${String(e)}`);
      return {
        threw: e.message,
        code: e.code,
        // The JS mirror of the refusal's code and prefix: the shipped
        // classifier must treat the thrown refusal, and its real structured
        // clone (which keeps the message and loses `code`), as a trap.
        trap: isWasmTrap(e),
        clonedTrap: isWasmTrap(structuredClone(e)),
      };
    }
  };
  const envelope = (text) => {
    const parsed = JSON.parse(text);
    return { error: parsed.error, code: parsed.code };
  };
  out.healthy = JSON.parse(db.execute("RETURN 1 AS n")).rows;
  if (!MODES.includes(how)) throw new RangeError(`unknown mode ${how}`);
  if (how === REENTRY) {
    // Host code running inside a call (a patched clock) calls back into the
    // module: the inner call is refused as a typed error, never a RefCell
    // panic, and the module is dead afterwards (a call that is still on the
    // stack looks the same as one that never returned).
    const now = globalThis.performance.now.bind(globalThis.performance);
    let inner;
    globalThis.performance.now = () => {
      if (inner === undefined) inner = attempt(() => envelope(db.execute("RETURN 2 AS n")));
      return now();
    };
    out.trap = attempt(() => db.execute("RETURN 1 AS n"));
    globalThis.performance.now = now;
    out.inner = inner;
  } else {
    out.trap = attempt(() => db.trapForTest(how));
  }
  const afterwards = {
    sameHandle: () => envelope(db.execute("RETURN 1 AS n")),
    otherHandle: () => envelope(other.execute("RETURN 1 AS n")),
    classify: () => envelope(db.classify("RETURN 1")),
    script: () => envelope(db.executeScript("RETURN 1")[0]),
    begin: () => db.begin(),
    reopen: () => new wasm.RelateDb(),
    cloneBundleToMemory: () => wasm.RelateDb.cloneBundleToMemory(bundle),
  };
  for (const slot of [...ENVELOPE_SLOTS, ...THROWING_SLOTS]) out[slot] = attempt(afterwards[slot]);
  console.log(JSON.stringify(out));
} else {
  const run = (how) => {
    const res = spawnSync(process.execPath, [here, "child", how], {
      encoding: "utf8",
      env: { ...process.env, RELATE_WASM_PKG: pkg },
    });
    assert.equal(res.status, 0, `${res.stderr}${LATCH_BLOCK}`);
    return JSON.parse(res.stdout.trim().split("\n").pop());
  };
  for (const how of FORCED) {
    test(`after a ${how}, every later call is refused as engine poisoned`, () => {
      const out = run(how);
      assert.deepEqual(out.healthy, [{ n: 1 }], `the module was not healthy before the trap${LATCH_BLOCK}`);
      // The forcing call itself traps: the host sees the throw once.
      assert.ok(out.trap.threw, `the forced trap did not throw${LATCH_BLOCK}`);
      assertRefusals(out);
    });
  }
  test("a re-entrant call from host code inside a call is a typed refusal, not a panic", () => {
    const out = run(REENTRY);
    assert.ok(out.trap.value, `the outer call did not complete${LATCH_BLOCK}`);
    assert.equal(JSON.parse(out.trap.value).error, null, `the outer call errored${LATCH_BLOCK}`);
    assert.match(out.inner.value.error, POISONED, `the re-entrant call was not a typed refusal${LATCH_BLOCK}`);
    assert.equal(out.inner.value.code, "ENGINE_POISONED", `re-entrant code${LATCH_BLOCK}`);
    assertRefusals(out);
  });
}
