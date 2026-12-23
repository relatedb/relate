---
type: adr
area: surface
claim: 619cb104a3df00b627f1ebc336e8f148eee44c51
date: 2026-12-22
deciders: Relate maintainers
name: 1039-bolt-nesting-follows-the-engine-cap-and-oversize-refusals-answer-a-failure
status: accepted
tags:
  - bolt
  - limits
  - errors
title: Bolt accepts the engine's value nesting depth, and a message past a wire cap answers a FAILURE
REFERENCES:
  - "[[adr/0110-bolt-connection-query-governance]]"
  - "[[adr/0233-bolt-thread-per-connection]]"
  - "[[adr/0257-query-input-limits]]"
  - "[[adr/0266-bolt-websocket-transport]]"
  - "[[adr/0314-bolt-protocol-breaches-close]]"
  - "[[adr/0315-bolt-unknown-message-signature-fatal]]"
  - "[[adr/0577-over-budget-bolt-message-fails-the-request]]"
  - "[[adr/0462-value-nesting-depth]]"
  - "[[adr/0504-bolt-connection-thread-fast-path]]"
  - "[[adr/0996-one-limits-table-is-the-single-source-of-every-implementation-limit]]"
---

# 1039: Bolt accepts the engine's value nesting depth, and a message past a wire cap answers a FAILURE

## Context

The engine accepts a value nested up to `MAX_VALUE_DEPTH` (500) container levels
([ADR-0462](./0462-value-nesting-depth.md)). The Bolt surface bounds PackStream
nesting at its own 128 levels, counting the RUN or RECORD structure and its
parameter map or field list as levels. Three consequences follow, each observed
against a served store:

- A list nested 129 to 500 deep is legal through the Rust API and refused over
  Bolt, as a parameter and as a result value. The usable depth is 126 for a
  parameter and 126 for a record field.
- A result value nested 127 deep passes the value check, and the RECORD that
  wraps it breaks the limit: RUN answers SUCCESS and the following PULL closes
  the connection with no reply. A parameter nested past the limit also closes
  the connection with no reply, because the decoder classes the breach as a
  fatal malformed message.
- A message whose payload passes the 16 MiB wire cap
  (`MAX_WIRE_MESSAGE_BYTES`) closes the connection with no reply.

A driver that sees a dropped connection cannot tell a refused request from a
network fault, and may retry it. A well-formed message past the decode budget
already answers a recoverable FAILURE
([ADR-0577](./0577-over-budget-bolt-message-fails-the-request.md)), so the surface has two
contracts for the same kind of refusal.

A served Neo4j accepts a 64 MiB RUN message and values nested 2000 deep, and
closes the connection with no reply only at about 20 000 levels. It offers no
typed refusal to follow, so the contract is Relate's own.

## Decision

1. **One nesting cap.** The Bolt PackStream decoder and encoder, and the
   engine-value conversion, use the engine's value nesting depth
   (`relate::MAX_VALUE_DEPTH`, [ADR-0462](./0462-value-nesting-depth.md)). No
   second depth constant exists in the surface. The structure that frames a
   request or a RECORD, and the parameter map or field list inside it, are not
   counted against the value's depth: a value nested exactly 500 levels is
   accepted as a parameter and as a result field, and 501 is refused. A
   packed vector is a leaf in the engine's depth rule and one string on the
   wire, so it adds no level; a representation that gives it a structure of
   its own counts that level toward the cap, and a boundary test pins it. Where the
   limits table of [ADR-0996](./0996-one-limits-table-is-the-single-source-of-every-implementation-limit.md)
   exists, the surface reads the same row.
2. **A nesting breach is a recoverable refusal.** A request whose parameters
   nest past the cap answers FAILURE `Neo.ClientError.Request.Invalid` with a
   message that names the depth limit, and the session enters the failed state
   exactly as for the decode-budget refusal: pipelined messages answer IGNORED
   until RESET, and the connection serves the next request. The whole message is
   already framed when the breach is found, so nothing needs resynchronising.
   A result value past the cap keeps the engine's
   `ValueDepthExceeded` failure, delivered at the PULL, and never closes the
   connection.
3. **A message past the wire cap answers a FAILURE, then the connection
   closes, without a reset.** A message whose payload passes
   `MAX_WIRE_MESSAGE_BYTES` answers one FAILURE
   `Neo.ClientError.Request.Invalid` naming the cap. The server then writes
   its close message (the WebSocket close frame or the TLS close notify,
   where the transport has one), half-closes its write side, and keeps
   reading and discarding the client's input for at most five seconds or
   twice the cap in bytes, whichever comes first, before closing. A socket
   closed with unread client bytes can send a TCP reset that discards the
   FAILURE at the client, so the bounded drain is what lets a client that is
   still sending read the reply. The framer cannot find the next message
   boundary after dropping a chunk, so continuing is not possible, and the
   drain is bounded because reading without limit is what the cap exists to
   prevent. A message of exactly the cap is accepted. The code stays
   `Neo.ClientError.Request.Invalid`, a ClientError that drivers do not retry.
4. **Two named refusal classes.** The surface declares the two refusals once,
   as `request too nested` and `message too large`. Each carries its Neo4j
   code (`Neo.ClientError.Request.Invalid`), its GQL status entry
   (`42000`, with its description) and its FAILURE text, in one table, so a
   FAILURE shape that carries `gql_status` and `neo4j_code` maps both classes
   and no failure falls to an unmapped class. A test pins that every class
   has a code and a status.
5. **The decoder cannot overflow the stack at the cap, on any path.** Decode,
   encode, the value conversion and the drop of a nested value are recursive
   and run at 500 levels. Every path that runs them carries the engine
   worker's 64 MiB stack: the connection thread of the thread-per-connection
   server ([ADR-0233](./0233-bolt-thread-per-connection.md)), which also runs
   a bounded statement itself on the connection-thread fast path
   ([ADR-0504](./0504-bolt-connection-thread-fast-path.md)) and serves a
   WebSocket session ([ADR-0266](./0266-bolt-websocket-transport.md)), and the stream worker a longer statement
   escalates to. The codec runs the cap on a 256 KiB stack in the test build,
   and a session at the cap runs end to end on the fast path and over a
   WebSocket on a connection-stack thread.
6. **The Python client follows the same cap.** The container walk of the Python
   bindings uses `MAX_VALUE_DEPTH` as its limit and raises the engine's
   depth-exceeded error at 501, so one value is accepted or refused identically
   through the Rust API, Bolt and Python.

## What stays unchanged

- Unknown message signatures stay fatal with no FAILURE
  ([ADR-0315](./0315-bolt-unknown-message-signature-fatal.md)), as do the
  pre-HELLO and authentication-state gates and their pre-authentication limit.
- The decode budget and its recoverable refusal
  ([ADR-0577](./0577-over-budget-bolt-message-fails-the-request.md)) are unchanged.
- The 16 MiB wire cap, the 4 MiB query-text cap and the engine's own limits keep
  their values. The legacy notification list and the Neo4j status codes the
  surface already emits are unchanged; no new code is introduced.

## Alternatives considered

- **Keep the 128-level wire bound and document it.** Rejected: a legal engine
  value is then unreachable over Bolt, and a depth of 127 still closes the
  connection at PULL.
- **Lower the engine cap to 128.** Rejected: it changes the engine contract of
  [ADR-0462](./0462-value-nesting-depth.md) for every surface to fit one
  transport.
- **Document the silent close for oversize and over-nesting.** Rejected: the
  client cannot tell the refusal from a network fault, and the decode budget
  already shows the better shape.
- **Resynchronise after an oversize message.** Rejected: it means reading and
  discarding an unbounded number of bytes, which the cap exists to prevent.

## Consequences

- **Breaking change to a public interface, for approval.** A request that
  dropped the connection now answers a FAILURE, and values nested 129 to 500
  levels now cross Bolt and Python where they were refused. A client that
  matched on a dropped connection sees a FAILURE; a client that relied on
  the 128-level refusal sees the value accepted.
- **Public Rust API change in `relate_model::limits`.** The constants
  `PYTHON_PARAMETER_DEPTH` and `BOLT_PACKSTREAM_DEPTH` and the matching
  `LimitId` variants are removed, because both surfaces read `VALUE_DEPTH`;
  `BOLT_OVERSIZE_DRAIN_BYTES` and its variant are added, and the later
  `LimitId` discriminants shift. A maintainer approves the break.
- `docs/api/bolt/spec.md` and `docs/api/python/spec.md` state the cap and the
  two refusals; a client that matched on a dropped connection sees a FAILURE.
- Boundary tests pin N and N + 1 for parameters and results on the Bolt surface
  (a raw-socket test reads the FAILURE) and in the Python client.
