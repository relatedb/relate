using Relate.Net;

using var db = RelateDatabase.OpenInMemory();
using var conn = db.Connect();
using (var tx = conn.BeginTransaction())
{
    tx.Query("CREATE (:Person {name: $name, born: $born})",
        new { name = "Ada", born = new DateOnly(1815, 12, 10) });
    if (tx.Commit() is null) throw new Exception("A write commit must have a bookmark.");
}
var result = await conn.QueryAsync("MATCH (p:Person) RETURN p");
var person = result[0].Get<Node>("p");
if (person is null || person.Get<string>("name") != "Ada" || !person.HasLabel("Person"))
    throw new Exception("Graph values did not round-trip.");
if (result.QueryType != QueryType.Read || result.Namespace != "neo4j")
    throw new Exception("Unexpected statement metadata.");
// Classify (ADR-0773): plans the statement as sent, never executes it.
var classified = conn.Classify("PROFILE CREATE (n:Ghost)");
if (classified.QueryType != QueryType.Write || classified.PlanJson is null || classified.Count != 0)
    throw new Exception("Unexpected classification.");
if (conn.Query("MATCH (n:Ghost) RETURN count(n)").Scalar<long>() != 0)
    throw new Exception("Classification must not execute.");
try
{
    conn.Classify("MATCH (n RETURN n");
    throw new Exception("Expected a syntax error.");
}
catch (RelateException error) when (!error.Message.Contains("EXPLAIN"))
{
    // The caller's own statement echoed, no EXPLAIN prefix injected.
}
using (var rollback = conn.BeginTransaction())
    rollback.Query("CREATE (:Discarded)");
if (conn.Query("MATCH (n:Discarded) RETURN count(n)").Scalar<long>() != 0)
    throw new Exception("Disposal must roll back.");
conn.ChangeNamespace("system");
if (conn.Query("SHOW DATABASES").Namespace != "system")
    throw new Exception("Namespace did not change.");
conn.ChangeNamespace("neo4j");
try
{
    conn.Query("RETRN 1");
    throw new Exception("Expected a syntax error.");
}
catch (RelateException error) when (error.Stage == ErrorStage.Compile && !error.IsRetryable)
{
    Console.WriteLine(error.Code);
}
// Read-only scope (ADR-0887): a stored user statement runs read-only on the connection the
// application also writes with. The write is refused at admission with the AccessMode code, and the
// mode is restored afterwards.
try
{
    conn.ReadOnly(() => conn.Query("CREATE (:Probe {k: 1})"));
    throw new Exception("Expected the AccessMode refusal.");
}
catch (RelateException error) when (error.Code == "Neo.ClientError.Statement.AccessMode")
{
    // Refused before any work.
}
if (conn.ReadOnly(() => conn.Query("RETURN 1 AS n").Scalar<long>()) != 1)
    throw new Exception("A read must run in the read-only scope.");
conn.Query("CREATE (:Probe {k: 1})");
conn.Dispose();
if (person.Get<DateOnly>("born") != new DateOnly(1815, 12, 10))
    throw new Exception("Result did not survive connection disposal.");
// The bundle-bytes grammars (ADR-0835): a .rl bundle's bytes with no host file.
string bundlePath = Path.Combine(Path.GetTempPath(), $"relate-net-example-{Guid.NewGuid():N}.rl");
using (var bundle = RelateDatabase.Open(bundlePath))
using (var writer = bundle.Connect())
    writer.Query("CREATE (:Seed {name: 'ada'})");
byte[] bytes = File.ReadAllBytes(bundlePath);
using (var view = RelateDatabase.OpenBytes(bytes))
using (var reader = view.Connect())
{
    if (!view.IsReadOnly || view.Location != "<bundle bytes>"
        || reader.Query("MATCH (n:Seed) RETURN count(n)").Scalar<long>() != 1)
        throw new Exception("The bytes view must read the bundle read-only.");
    try
    {
        reader.Query("CREATE (:Nope)");
        throw new Exception("Expected the read-only refusal.");
    }
    catch (RelateException refused) when (refused.Message.Contains("read-only"))
    {
    }
}
string clonePath = Path.Combine(Path.GetTempPath(), $"relate-net-example-{Guid.NewGuid():N}.rl");
RelateDatabase.CloneFromBytes(bytes, clonePath);
File.Delete(bundlePath);
using (var cloned = RelateDatabase.Open(clonePath))
using (var grower = cloned.Connect())
{
    if (cloned.IsReadOnly || grower.Query("MATCH (n:Seed) RETURN count(n)").Scalar<long>() != 1)
        throw new Exception("The clone must carry the bundle's rows and stay writable.");
    grower.Query("CREATE (:Grown)");
}
File.Delete(clonePath);
Console.WriteLine("Ada — .NET client example passed");
