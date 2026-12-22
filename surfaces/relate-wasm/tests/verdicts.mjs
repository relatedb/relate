// The verdict vocabulary of the wasm host-stack probes (ADR-0982): what one
// nested statement's error text means. Kept apart from `probe-runner.mjs`,
// which reads the parser's recursion inventory at import and spawns children,
// so the pure judges (`judges.mjs`) and their bundle-free seeded proofs import
// the vocabulary without either.

/** No error: the statement ran. */
export const RAN = "ran";

/** The statement parsed and then failed a semantic or type check. */
export const PARSED = "parsed";

/** The host-stack budget's own refusal. */
export const BUDGET = "budget";

/** A verdict that means the host-stack budget refused the statement. */
export const refusedByBudget = (v) => v === BUDGET;

/** A verdict that means the statement parsed under the budget. */
export const isAccepted = (v) => v === RAN || v === PARSED;

/**
 * The verdict of one statement's error text: `ran` (no error), `parsed` (the
 * statement parsed and then failed a semantic or type check), `budget` (the
 * host-stack budget's own refusal) or `error: <text>` (any other error: an
 * invalid template, the native depth cap, a storage error).
 */
export function verdict(error) {
  if (error === "") return RAN;
  if (error.includes("host stack budget")) return BUDGET;
  // An error after parsing finished (a type or semantic error of a template
  // that is valid syntax) still proves the nest parsed; every other text
  // (a parse error, the native depth cap, a storage or memory-limit error) is
  // reported as itself and fails the test that expected a clean parse.
  return /^(syntax error: (?!parse error)|type error: |IndexDoesNotExist)/.test(error)
    ? PARSED
    : `error: ${error}`;
}
