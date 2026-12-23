---
type: adr
area: surface
claim: 715ec7737cd0586d7a4fcd2eee7cab75bf044312
date: 2026-12-22
deciders: Relate maintainers
name: 1040-http-admission-refusals-use-413-and-431
status: accepted
tags:
  - http
  - limits
  - errors
title: The HTTP surface answers 413 for an oversized body and 431 for an oversized head or too many headers
REFERENCES:
  - "[[adr/0234-httparse-request-parsing]]"
  - "[[adr/0257-query-input-limits]]"
  - "[[adr/0996-one-limits-table-is-the-single-source-of-every-implementation-limit]]"
---

# 1040: The HTTP surface answers 413 for an oversized body and 431 for an oversized head or too many headers

## Context

The HTTP Query API enforces three admission limits before any statement runs: a
request body cap (16 MiB by default), a request head cap (64 KiB) and a header
count cap (128). A request past any of them answers `400 Bad Request` with the
GQLSTATUS `42000` and a "malformed request" message. HTTP defines distinct
statuses for these refusals: `413 Content Too Large` for a body past what the
server will process, and `431 Request Header Fields Too Large` for a head or a
single header past the limit. An HTTP client, proxy or load balancer treats 400
as a malformed request and does not apply its size-specific handling.

[ADR-0234](./0234-httparse-request-parsing.md) records the 400 for an oversized
head as the existing behaviour of the reader it adopts, unchanged; it does not
decide that status. [ADR-0257](./0257-query-input-limits.md) lists whether HTTP
should answer an oversized statement with 413 as open. The documented contract
names neither 413 nor 431.

## Decision

1. A request body that passes the configured body cap answers `413`. The check
   applies to the declared `Content-Length` and to the bytes read for a body
   with no declared length.
2. A request head that passes the head cap, and a request with more than the
   header count cap, answer `431`.
3. The reply body is unchanged in shape: the JSON `errors` array with the
   GQLSTATUS `42000` and a message that names the limit. A malformed request that
   breaks none of these limits keeps `400`.
4. The connection is closed after the reply, and the unread body is drained under
   the existing bounded drain policy, as for the present 400.
5. The caps keep their values and their knobs. The default body cap stays 16 MiB.
   Where the limits table of
   [ADR-0996](./0996-one-limits-table-is-the-single-source-of-every-implementation-limit.md)
   exists, the surface reads the cap from its row and does not keep a copy.

## What stays unchanged

- The caps, the error codes in the body, the CORS and authentication behaviour,
  the header and body deadlines and the connection cap.
- A statement past the 4 MiB query-text cap is refused by the engine's parser
  with its existing error and status ([ADR-0257](./0257-query-input-limits.md)),
  because the statement is inside a body that was accepted.
- Bolt, MCP and the other surfaces.

## Alternatives considered

- **Keep 400 and document it.** Rejected: a standard-conforming client or proxy
  cannot tell the refusal from a malformed request, and the documented contract
  would codify the deviation.
- **413 for all three.** Rejected: 431 is the status HTTP defines for an
  oversized head, and clients key retry and truncation decisions on it.
- **Add a flag or environment variable for the body cap in the same change.**
  Rejected: it is a separate public knob with its own documentation and tests.

## Consequences

- Public wire change: three refusals change status from 400 to 413 or 431, so a
  client that matched `400` for them must match the new statuses.
- `docs/api/http/spec.md` names both statuses in its error table; boundary tests
  pin N and N + 1 for the body, the head and the header count.
