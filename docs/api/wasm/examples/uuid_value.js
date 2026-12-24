// A UUID result renders as its canonical lowercase hyphenated string and its
// column type is UUID. A JSON parameter is ordinary JSON: the string stays
// STRING, and uuid($p) builds the UUID kind from it (ADR-0747).
import init, { RelateDb } from "./relate.js";

await init();
const db = new RelateDb();

// Every query result in this example goes through one policy: an envelope
// carrying an `error` has no `rows`, so it is thrown, never read.
function run(query, params = null) {
  const envelope = JSON.parse(db.execute(query, params));
  if (envelope.error !== null) {
    throw new Error(`"${query}" failed: ` + envelope.error);
  }
  return envelope;
}

const uuidText = "550e8400-e29b-41d4-a716-446655440000";

function expectEqual(actual, expected, what) {
  if (actual !== expected) {
    throw new Error(`unexpected ${what}: ` + JSON.stringify(actual));
  }
}

function expectUuid(envelope, column, what) {
  expectEqual(envelope.rows[0].id, uuidText, `${what} id`);
  expectEqual(envelope.columnTypes[column], "UUID", `${what} column type`);
}

const direct = run(`RETURN uuid('${uuidText}') AS id`);
expectUuid(direct, 0, "uuid() result");

run("CREATE (:Doc {id: uuid($id)})", JSON.stringify({ id: uuidText }));
const stored = run("MATCH (d:Doc) RETURN d.id AS id");
expectUuid(stored, 0, "stored UUID");

const param = run("RETURN $p AS string, uuid($p) AS id", JSON.stringify({ p: uuidText }));
expectEqual(param.rows[0].string, uuidText, "parameter string value");
expectEqual(param.columnTypes[0], "STRING", "parameter string column type");
expectUuid(param, 1, "uuid($p)");
