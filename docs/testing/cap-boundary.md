# Cap-boundary tables

Every declared resource cap is pinned at exactly `N` (accepted) and `N + 1`
(refused with the cap's typed error), one table per layer. A cap that is only
tested far over its limit, or only at the limit, can drift by one without a
test noticing.

| Layer | Where | Runs in |
| --- | --- | --- |
| Query text size and every nesting construct (ADR-0257) | `relate/relate/src/tests/stack_caps.rs` over the shared table `testing/relate-test-support/src/input_caps.rs` | `test` (debug) and `stack-release` (the lane runs `cargo test -p relate --release --lib tests::stack`, which matches the module) |
| The same table through the C ABI: the accepted statement returns its value through the value accessors, the refusal is the error result's typed shape | `surfaces/relate-ffi/src/tests/input_caps.rs` | `relate-ffi` |
| MCP: request JSON depth, tool statement bytes, `write_cypher` rows, `batch_cypher` statements, `search_tools` query bytes, HTTP body | `surfaces/relate-mcp/src/cap_boundary_tests.rs` | `relate-mcp` |
| Traversal depth, value depth, WAL payload, graph size, expression allocation | `relate/relate/tests/integration/cap_boundary.rs` | `test` |
| Bolt: query size, PackStream depth, message size | `surfaces/relate-bolt/src/cap_boundary_tests.rs` | `relate-bolt` |
| HTTP: body, head, header count, request JSON depth | `surfaces/relate-http/src/cap_boundary_tests.rs` | `test` |
| Wire shape of the four text-payload refusals (value depth, traversal depth, query size, nesting depth): message, Neo4j code, GQLSTATUS, stage, binding kind | `relate/relate/tests/integration/cap_wire_golden.rs`, `surfaces/relate-bolt/src/cap_wire_golden_tests.rs`, `surfaces/relate-http/src/cap_wire_golden_tests.rs` | `test`, `relate-bolt` |
| CLI limit flags: `--load-csv-max-bytes` (range and file size), `--max-traversal-depth` (range and hop bound), `--concurrent-logical-workspace-limit`, `--logical-graph-size-limit`, `--expression-memory-limit`, `--max-rows` | `surfaces/relate-cli/tests/integration/e2e_cap_boundary.rs` | `relate-cli` (the `full`, `agent`, `minimal` and `serve` lanes: no flag-gated rows) |
| CLI `serve --max-connections`: N held connections admitted, the N+1th closed | `surfaces/relate-cli/tests/integration/e2e_cap_boundary_serve.rs` | `relate-cli` (`full`; needs both `http` and `mcp`) |
| Extension mount (host side): rows per call, statements per call, request record cap | `surfaces/relate-cli/src/extensions/mcp/tests/tools.rs` (the accepted-at-N tests beside the existing refused-at-N+1 ones) | `relate-cli` |

Not yet covered, tracked as follow-ups: wasm (REL8-3921); the nested-evaluation
budget and the `LOAD CSV` byte cap (REL8-3923); typed (not text-prefixed) refusals for value depth, traversal
depth and the size and nesting `Syntax` errors (REL8-3928, parked).

Every nesting row executes the statement at `N` through `Database` and the
`EXISTS`, `COUNT`, `COLLECT`, `DEFINE PROCEDURE` and `COMBINE` rows also check
the returned value (a nested `EXISTS` returns `true`, a nested `COUNT` returns
`1`, a nested `COLLECT` returns the list wrapped once per level, the `DEFINE`
statement returns the query that follows its definitions, the `COMBINE` search
finds its one node). The table opens its store with the `hybrid-search` and
`local-callables` preview features through the typed `OpenOptions.preview`
field, never through the process environment.

The MCP table runs the request line cap-by-cap through `McpServer::handle_message`
(the JSON-RPC code), the tool bodies through `Tools::call` (the `ToolError`
variant, with the statement cap run at a small `Limits` so the accepted
statement executes; the shipped 8 MiB figure is pinned by
`the_shipped_limits_are_the_kit_numbers`), and the HTTP body cap over a
loopback socket (the status). The stdio transport has no request-size cap (a
line is read to its newline), so it has no row: REL8-3964.

The CLI table reads each row's outcome as the exit code plus, for a refused
statement, the `kind` of the `--jsonl` error envelope (the closed vocabulary
of the CLI spec's query-run errors table): a refused flag value is exit 2, a
capacity refusal exit 1 kind `capacity`, an admission rejection exit 6 kind
`syntax`. A floor row reads the other way (`N` is the smallest accepted value,
the refused one is below it). The `LOAD CSV` byte cap is a known gap
(REL8-3923): it answers kind `execution`, not a capacity kind. The graph-size
and expression rows price the statement with the engine first (the method
above) and run the CLI at exactly that limit and one byte below. `--timeout`,
`--checkpoint-interval-secs` and the serve deadlines are durations, not
size caps, and have no row.

The two helpers every table shares live in
`testing/relate-test-support/src/cap_table.rs`: `judge` (the verdict of one
row) and `assert_table_well_formed` (unique row keys, ticket ids of the form
`REL8-<digits>`).

## Reading a row

A row names the cap, its `N`, a probe that runs the cap at a size, and the
typed refusal expected at `N + 1`. The refusal is matched by variant and
classification (`relate::error_info`: Neo4j code and stage, the `Capacity`
kind, the Bolt FAILURE code, the HTTP status and GQLSTATUS) and never by
message text.

`N` is the largest accepted count of the cap's own unit. For a nesting cap it
is the cap minus the levels the enclosing clauses occupy, so it differs by
construct (499 nested parentheses, 500 `!` label negations); each row pins its
own. For a cap priced in estimated bytes (graph size, expression allocation,
WAL payload) the row reads the price from the refusal of a first run, sets the
cap to exactly that figure on a fresh store, and then asserts that the
priced size fits and one more unit crosses.

## Known gaps shrink only

A row whose behaviour is not the target one (an off-by-one cap, an untyped
refusal, a wire status that is a contract question) carries a `KnownGap`
with a filed ticket id and a reason (one ticket may cover several rows; the
`REL8-0000` placeholder is refused). The row then asserts the **current**
behaviour and fails with `remove the known-gap row, ticket REL8-N` as soon
as the behaviour reaches the target, so closing the ticket forces the row out
of the list. A row without a gap fails when it does not meet its target.
File the ticket first: the placeholder `REL8-0000` fails the well-formedness test.

## Adding a row

1. Find the cap's constant and its enforcement point; decide `N`.
2. Add a `Row` to the layer's `rows()` with a probe for the size. Build the
   probe on the layer's existing harness (`Database` for the Rust API,
   `testutil::connected_client` for Bolt, the loopback server for HTTP,
   `McpServer::handle_message` and `Tools::call` for MCP, `support::Session`
   for the C ABI); do not write a second one. A new ADR-0257 nesting
   construct is one row of `input_caps::rows` and every layer that runs the
   table picks it up.
3. State the typed refusal. If the real behaviour differs from the target,
   add a `KnownGap` and describe the current behaviour as the row's
   `current`.
4. Keep the probe deterministic: no sleeps, no wall-clock, ephemeral ports.
5. Keep the file under 1000 lines; split the table when it grows.

A new cap row in a new file of the `relate` integration binary also needs the
generator re-run (`scripts/merge-test-binaries.py relate/relate`, see
[test-binaries.md](test-binaries.md)).
