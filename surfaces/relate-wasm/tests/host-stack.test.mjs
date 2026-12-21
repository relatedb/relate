// The joint host-stack budget (ADR-0982) holds under HALF of the default host
// stack: each construct nested at the parser's documented cap of 500, and a
// few mixes of two construct kinds, either run or are refused with the typed
// nesting error, and never overflow the host call stack. A statement that
// overflows poisons the whole module, so each probe runs in its own child
// process under `--stack-size`; a weight that is now too low (a deeper compiled
// frame, a new wasm-opt) fails here instead of silently eating the headroom.
// Needs the built bundle: node --test surfaces/relate-wasm/tests/host-stack.test.mjs
// (env RELATE_WASM_PKG overrides the bundle directory). The probe machinery is
// `probe-runner.mjs`, shared with the other host-stack tests.
import assert from "node:assert/strict";
import { test } from "node:test";
import { probe } from "./probe-runner.mjs";

test("every construct at the parser cap is refused by the budget, never a syntax error or a trap, under half the host stack", () => {
  for (const name of ["paren", "fn", "case", "map", "foreach", "when", "callsub", "exists", "count", "collect"]) {
    assert.equal(probe(name, [499]), "budget", name);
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
    assert.match(probe(name, [bodies, expressions]), /^(ran|budget)$/, `${name} ${bodies}/${expressions}`);
  }
});
