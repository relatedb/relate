// RelateDb.cloneBundleToMemory (ADR-0952): the synchronous, worker-free clone
// of a .rl bundle's bytes into a writable in-memory store. Needs the built
// bundle: node --test surfaces/relate-wasm/tests/clone-bundle-memory.test.mjs
// (env RELATE_WASM_PKG overrides the bundle directory).
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { test } from "node:test";
import { fileURLToPath, pathToFileURL } from "node:url";

const repo = resolve(dirname(fileURLToPath(import.meta.url)), "../../..");
const pkg = resolve(process.env.RELATE_WASM_PKG ?? join(repo, "surfaces/relate-wasm/pkg"));
const wasm = await import(pathToFileURL(join(pkg, "relate.js")).href);
wasm.initSync({ module: readFileSync(join(pkg, "relate_bg.wasm")) });
const { parseEnvelope } = await import(pathToFileURL(join(pkg, "envelope.js")).href);
const { RelateDb } = wasm;

// The surface's own arity: statement, parameters, per-call options.
const run = (db, q, params = null, options = undefined) => parseEnvelope(db.execute(q, params, options));
const ok = (db, q) => {
  const e = run(db, q);
  assert.equal(e.error, null, `${q}: ${e.error}`);
  return e;
};

// A persona-shaped bundle: a uniqueness constraint, an index, and a few
// nodes with a relationship, exported as .rl bytes (JSON codec, which a
// wasm32 build decodes).
function personaBytes() {
  const db = new RelateDb();
  ok(db, "CREATE CONSTRAINT belief_key FOR (b:Belief) REQUIRE b.key IS UNIQUE");
  ok(db, "CREATE INDEX belief_conf FOR (b:Belief) ON (b.conf)");
  ok(db, "CREATE (:Self {id: 'ada'})-[:HOLDS]->(:Belief {key: 'ice@r13:s42:l4', conf: 0.8})");
  ok(db, "CREATE (:Belief {key: 'wax@r13', conf: 0.4})");
  const bytes = db.exportBundle();
  db.free();
  return bytes;
}

// The message of the refusal `open` throws.
const messageOf = (open) => {
  try {
    open();
  } catch (e) {
    return e.message;
  }
  assert.fail("expected a refusal");
};

const beliefs = (db) => ok(db, "MATCH (b:Belief) RETURN b.key AS key, b.conf AS conf ORDER BY key").rows;

test("a clone serves the bundle and accepts writes", () => {
  const bytes = personaBytes();
  const db = RelateDb.cloneBundleToMemory(bytes);
  assert.deepEqual(beliefs(db), [
    { key: "ice@r13:s42:l4", conf: 0.8 },
    { key: "wax@r13", conf: 0.4 },
  ]);
  ok(db, "MATCH (b:Belief {key: 'wax@r13'}) SET b.conf = 0.9");
  assert.equal(beliefs(db)[1].conf, 0.9);
});

test("handles cloned from one buffer are independent and the bytes are never written", () => {
  const bytes = personaBytes();
  const before = bytes.slice();
  const a = RelateDb.cloneBundleToMemory(bytes);
  const b = RelateDb.cloneBundleToMemory(bytes);
  ok(a, "CREATE (:Belief {key: 'only-in-a', conf: 0.1})");
  assert.equal(beliefs(a).length, 3);
  assert.equal(beliefs(b).length, 2, "b does not see a's write");
  assert.deepEqual(bytes, before, "the source buffer is unchanged");
  // A handle opened from the same bytes afterwards still sees the original.
  assert.equal(beliefs(RelateDb.openBundle(bytes)).length, 2);
});

test("the bundle's constraint and index stay live on the writable handle", () => {
  const db = RelateDb.cloneBundleToMemory(personaBytes());
  const dup = run(db, "CREATE (:Belief {key: 'wax@r13', conf: 0.1})");
  assert.match(dup.error, /constraint|unique|already exists/i);
  assert.equal(beliefs(db).length, 2, "the refused write left no node");
  const constraints = ok(db, "SHOW CONSTRAINTS").rows;
  assert.ok(constraints.length >= 1, "the constraint is listed");
  const indexes = ok(db, "SHOW INDEXES").rows;
  assert.ok(indexes.some((r) => JSON.stringify(r).includes("belief_conf")), "the index is listed");
});

test("exportBundle after writes returns bytes that reopen with the new state", () => {
  const db = RelateDb.cloneBundleToMemory(personaBytes());
  ok(db, "CREATE (:Belief {key: 'new', conf: 0.5})");
  const bytes = db.exportBundle();
  assert.equal(beliefs(RelateDb.openBundle(bytes)).length, 3);
  assert.equal(beliefs(RelateDb.cloneBundleToMemory(bytes)).length, 3);
});

test("a Parquet-checkpoint bundle refuses with the same codec error as openBundle", () => {
  const parquet = new Uint8Array(readFileSync(join(repo, "testdata/bundles/tracked-parquet.rl")));
  const viaOpen = messageOf(() => RelateDb.openBundle(parquet));
  const viaClone = messageOf(() => RelateDb.cloneBundleToMemory(parquet));
  assert.equal(viaClone, viaOpen);
  assert.match(viaClone, /parquet snapshot codec is not compiled into this build/);
});

test("bytes that are not a bundle refuse like openBundle", () => {
  assert.equal(
    messageOf(() => RelateDb.cloneBundleToMemory(new Uint8Array())),
    messageOf(() => RelateDb.openBundle(new Uint8Array())),
  );
});

test("reset() leaves an empty store and the handle stays writable", () => {
  const db = RelateDb.cloneBundleToMemory(personaBytes());
  db.reset();
  assert.deepEqual(ok(db, "MATCH (n) RETURN count(n) AS c").rows, [{ c: 0 }]);
  ok(db, "CREATE (:Belief {key: 'after-reset'})");
  assert.equal(beliefs(db).length, 1);
});

test("it behaves as new RelateDb(): transactions, statement timeout, options", () => {
  const db = RelateDb.cloneBundleToMemory(personaBytes(), undefined, { expressionMemoryLimit: 64 * 1024 * 1024 });
  db.setStatementTimeout(5000);
  db.begin();
  ok(db, "CREATE (:Belief {key: 'rolled-back'})");
  db.rollback();
  assert.equal(beliefs(db).length, 2);
  db.begin();
  ok(db, "CREATE (:Belief {key: 'committed'})");
  db.commit();
  assert.equal(beliefs(db).length, 3);
  // A readOnly call still refuses a write on a writable handle.
  const refused = run(db, "CREATE (:Belief {key: 'x'})", null, { readOnly: true });
  assert.match(refused.error, /read access mode|read-only/i);
});

test("unknown options refuse like the constructor's", () => {
  assert.throws(() => RelateDb.cloneBundleToMemory(personaBytes(), undefined, { nope: 1 }), /unknown field/);
});

test("the loaded graph counts toward logicalGraphSizeLimit: the load is not refused, a write past it is", () => {
  const seed = new RelateDb();
  ok(seed, "UNWIND range(1, 2000) AS i CREATE (:N {id: i, pad: 'xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx'})");
  const bytes = seed.exportBundle();
  // The bundle's graph (~260 KB) is over a 64 KiB limit: the open still
  // serves it, and the next write is refused with the typed capacity error.
  const tight = RelateDb.cloneBundleToMemory(bytes, undefined, { logicalGraphSizeLimit: 65536 });
  assert.deepEqual(ok(tight, "MATCH (n:N) RETURN count(n) AS c").rows, [{ c: 2000 }]);
  assert.match(run(tight, "CREATE (:N {id: 9999})").error, /capacity exceeded: used=\d+ limit=65536/);
  // Room under the limit: the same write succeeds.
  const roomy = RelateDb.cloneBundleToMemory(bytes, undefined, { logicalGraphSizeLimit: 8 * 1024 * 1024 });
  assert.equal(run(roomy, "CREATE (:N {id: 9999})").error, null);
});
