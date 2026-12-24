// Clone a .rl bundle's bytes into a writable in-memory store (ADR-0952):
// synchronous, no OPFS, no worker, the bytes only read. Assumes relate.js
// and relate_bg.wasm are next to this file (see docs/api/wasm/spec.md).
import init, { RelateDb } from "./relate.js";

await init();

// Every query result in this example goes through one of two accessors: `run`
// returns the envelope, and `ok` throws unless it carries no `error` (an
// envelope with an `error` has no `rows`, so it is never read).
function run(db, query) {
  return JSON.parse(db.execute(query, null));
}
function ok(db, query) {
  const envelope = run(db, query);
  if (envelope.error !== null) {
    throw new Error(`"${query}" failed: ` + envelope.error);
  }
  return envelope;
}

// A prebuilt bundle: a graph with a uniqueness constraint, exported as bytes.
// A host would `fetch()` these from a file instead.
const seed = new RelateDb();
ok(seed, "CREATE CONSTRAINT belief_key FOR (b:Belief) REQUIRE b.key IS UNIQUE");
ok(seed, "CREATE (:Belief {key: 'ice', conf: 0.8})");
const bytes = seed.exportBundle();
const before = bytes.slice();

// Two independent, writable copies from the same buffer.
const a = RelateDb.cloneBundleToMemory(bytes);
const b = RelateDb.cloneBundleToMemory(bytes);
ok(a, "MATCH (n:Belief {key: 'ice'}) SET n.conf = 0.9");

const inA = ok(a, "MATCH (n:Belief) RETURN n.conf AS conf").rows[0].conf;
const inB = ok(b, "MATCH (n:Belief) RETURN n.conf AS conf").rows[0].conf;
if (inA !== 0.9 || inB !== 0.8) {
  throw new Error("the copies are not independent: " + JSON.stringify({ inA, inB }));
}

// The bundle's constraint is live on the writable handle.
const duplicate = run(a, "CREATE (:Belief {key: 'ice'})");
if (duplicate.error === null) {
  throw new Error("the bundle's uniqueness constraint was not enforced");
}

// The source bytes were only read.
if (bytes.length !== before.length || bytes.some((v, i) => v !== before[i])) {
  throw new Error("cloneBundleToMemory wrote to the source bytes");
}
