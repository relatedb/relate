"use strict";

// The error channel (ADR-0502 §2): the ABI's one error shape, parsed once
// into a typed exception, and the one policy for a closed vocabulary. Pure
// over the FFI — the koffi decode/free of the error out-array stays in
// index.js — so the parsing contract is testable on its own (a malformed
// shape never needs a library to reproduce).

/// The error shape's field table (ADR-0502 §2, ADR-0745): the ABI key,
/// the exception's property (a null jsKey — the message — rides the
/// constructor's first argument, Error's own channel, never assigned from
/// facts), the required type, and the value the client-side refusal
/// carries for the field (the no-classification shape: null for every
/// classified field but the boolean `retryable`, which is a real
/// `false`). One vocabulary drives every half: errorFromJson validates
/// through it, the constructor assigns through it, and
/// clientRefusalError builds its facts from it — so a new wire field is
/// exactly one edit, never a second hand-maintained spelling of the key
/// set.
const ERROR_FIELDS = [
  ["message", null, "string", null],
  ["code", "code", "string", null],
  ["gql_status", "gqlStatus", "string", null],
  ["stage", "stage", "string", null],
  ["retryable", "retryable", "boolean", false],
  ["kind", "kind", "string", null],
];

/// The typed form of the ABI's error shape: the classification (code,
/// gql_status, stage, retryable) and the binding kind come straight from
/// the engine's single tables (ADR-0745) — never re-derived from message
/// text. `retryable` is the drivers'
/// transient test: re-run the work only when it is true. `stage ===
/// "internal"` means a boundary failure (a poisoned handle, a caught
/// panic, an argument that failed to decode): close the handle and open a
/// new one instead of retrying.
///
/// `facts` is the complete shape, with no defaults: errorFromJson has
/// validated every field before constructing, and clientRefusalError
/// below is the one non-ABI construction.
class RelateError extends Error {
  constructor(message, facts) {
    super(message);
    this.name = "RelateError";
    for (const [abiKey, jsKey] of ERROR_FIELDS) {
      if (jsKey !== null) this[jsKey] = facts[abiKey];
    }
  }

  /// The drivers' retriable spelling, like Neo4j's Neo4jError.isRetriable().
  get isRetriable() {
    return this.retryable === true;
  }
}

/// The one spelling of an ABI-contract violation on the error path: a
/// plain Error naming the problem (the same prefix values.js's walker
/// refusals use), never a RelateError with fabricated fields.
function abiViolation(detail) {
  return new Error(`ABI contract violated: ${detail}`);
}

/// The one policy for a closed vocabulary: a listed value passes through,
/// anything else is an ABI contract violation naming `what` and listing the
/// vocabulary it must be one of. The lowest module's copy — metadata.js's
/// query-type and namespace decoders call it too, so no surface keeps a
/// second Set/.has() policy beside it.
function decodeClosed(vocabulary, what, raw) {
  if (!vocabulary.includes(raw)) {
    throw abiViolation(`${what} ${JSON.stringify(raw)} is not one of ${vocabulary.join(", ")}`);
  }
  return raw;
}

/// The one non-ABI construction: the sync-call refusal while an async
/// query is in flight (index.js) — a client-side refusal that carries no
/// engine classification. The no-classification value of every field
/// comes from the one field table (its fourth column), so the refusal
/// cannot drift from the shape it mirrors; only the site where the
/// shape is written is here. Every other RelateError comes from a
/// validated ABI shape.
function clientRefusalError(message) {
  const facts = {};
  for (const [abiKey, jsKey, , refusal] of ERROR_FIELDS) {
    if (jsKey !== null) facts[abiKey] = refusal;
  }
  return new RelateError(message, facts);
}

/// The stage vocabulary of the ABI's error shape (ADR-0502 §2). The prose
/// definition of the three stages lives on the `ErrorStage` d.ts union;
/// test.js pins this array to it so the two cannot drift.
const ERROR_STAGES = Object.freeze(["compile", "runtime", "internal"]);

/// The stage check through the one closed-vocabulary policy.
const decodeStage = (raw) => decodeClosed(ERROR_STAGES, "error stage", raw);

/// Parse the error shape once into the typed exception. Input is the ABI's
/// JSON text (the one JSON that remains on the error path — metadata, not
/// cell payloads). Every field is required and correctly typed, and the
/// stage must be one of the vocabulary: a malformed or partial shape is an
/// ABI contract violation naming the problem — never a fabricated default
/// (a missing "retryable" would silently decode as false and a retry loop
/// would decline to retry). The Go and Swift clients hold the same
/// contract.
function errorFromJson(json) {
  let facts;
  try {
    facts = JSON.parse(json);
  } catch (e) {
    throw abiViolation(`the error shape is not JSON (${e.message})`);
  }
  if (facts === null || typeof facts !== "object" || Array.isArray(facts)) {
    throw abiViolation(`the error shape is not an object: ${json}`);
  }
  for (const [field, , type] of ERROR_FIELDS) {
    if (facts[field] === undefined) {
      throw abiViolation(`the error shape is missing "${field}"`);
    }
    if (typeof facts[field] !== type) {
      throw abiViolation(`error shape field "${field}" must be a ${type}, got ${typeof facts[field]}`);
    }
  }
  decodeStage(facts.stage);
  return new RelateError(facts.message, facts);
}

module.exports = {
  RelateError,
  abiViolation,
  clientRefusalError,
  decodeClosed,
  ERROR_STAGES,
  errorFromJson,
};
