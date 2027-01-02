---
type: adr
area: surface
claim: 9d8b1d9f0f5b4f3bab9c4b9f8b2b8749bd371da6
date: 2027-01-02
deciders: Relate maintainers
name: 1092-strings-are-unicode-scalar-values-carried-exactly-or-refused
status: proposed
tags:
  - conformance
  - semantics
  - testing
  - values
title: "Relate's string contract: valid Unicode scalar values, carried exactly or refused, compared and counted by code point"
REFERENCES:
  - "[[adr/0002-cypher-25-semantic-target]]"
  - "[[adr/0182-unicode-identifiers]]"
  - "[[adr/0268-proptest-property-testing]]"
  - "[[adr/0406-markdown-vault-snapshot-codec]]"
  - "[[adr/0647-vault-identity-fold-composes-to-nfc]]"
  - "[[adr/0865-lone-surrogate-escape-in-string-literals]]"
  - "[[adr/1002-names-and-values-are-stored-as-written-every-output-mode-renders-unsafe-characters-escaped]]"
  - "[[adr/1027-a-token-name-is-never-empty-or-null-byte-bearing]]"
  - "[[adr/1089-cross-surface-parity-carries-doc-cited-and-oracle-observed-expectations]]"
  - "[[adr/1090-markdown-commit-gate-refuses-names-the-checkpoint-cannot-write]]"
---

# 1092: Relate's string contract: valid Unicode scalar values, carried exactly or refused, compared and counted by code point
## Context

String handling is specified in pieces: a lone surrogate escape in a
literal ([ADR-0865](./0865-lone-surrogate-escape-in-string-literals.md)),
names stored as written with unsafe characters escaped on output
([ADR-1002](./1002-names-and-values-are-stored-as-written-every-output-mode-renders-unsafe-characters-escaped.md)),
the vault's filename fold
([ADR-0647](./0647-vault-identity-fold-composes-to-nfc.md)) and the parity
corpus ([ADR-1089](./1089-cross-surface-parity-carries-doc-cited-and-oracle-observed-expectations.md)),
which records invalid UTF-8 on Bolt and HTTP as observed behavior only.
No one place says what a string is, what each surface does with input that
is not one, or what `size`, ordering and equality count, so no test can
enforce it.

The Cypher manual decides where it speaks
([ADR-0002](./0002-cypher-25-semantic-target.md)); where it is silent, live
Neo4j 2026.09 under `CYPHER 25` was queried (18 function and ordering
probes, the Bolt and HTTP decoders). Relate agrees on all 18 probes; it
differs at the wire decoders (Decision 2).

## Decision

1. **A string is a sequence of Unicode scalar values**: U+0000 to U+10FFFF
   without U+D800 to U+DFFF. U+0000 is a legal character. The engine stores
   UTF-8. The manual says string functions "operate on *Unicode
   characters* rather than on a standard `char[]`"
   ([string functions](https://neo4j.com/docs/cypher-manual/current/functions/string/));
   PackStream text is "UTF-8 encoded bytes"
   ([PackStream](https://neo4j.com/docs/bolt/current/packstream/)).
2. **Carried exactly or refused, never repaired.** A surface hands the
   engine the exact scalar sequence or refuses the input with an error; it
   never substitutes U+FFFD or `?` and never truncates at a NUL. This
   differs from Neo4j on purpose: its Bolt decoder replaces malformed bytes
   with U+FFFD and its HTTP API turns a lone surrogate escape into `?`
   (observed). Two declared substitutions stay, following Neo4j: a lone
   surrogate escape in a Cypher string literal is U+FFFD (ADR-0865), and
   malformed bytes in a `LOAD CSV` file are U+FFFD (CLI spec).
3. **Per surface**, what input that is not a string does. A *gap* is a
   defect this rule names, not a behavior it blesses.

   | Surface | Invalid UTF-8 or lone surrogate | U+0000 |
   | --- | --- | --- |
   | Rust API | unrepresentable (`&str`, `String`) | kept |
   | C ABI | invalid UTF-8 refused | kept in length-prefixed values; refused inside a NUL-terminated name |
   | Bolt | decode error; the session closes without a reply | kept |
   | HTTP | invalid UTF-8 and a lone surrogate `\u` escape refused, status 400 | kept |
   | MCP | a lone surrogate escape is a JSON-RPC parse error; invalid UTF-8 on stdio ends the transport (*gap*: refuse the message, keep the server) | kept |
   | CLI | invalid UTF-8 on piped stdin is fatal, exit 1 | kept |
   | Python | lone surrogate raises `UnicodeEncodeError` | refused in statement, namespace and path; kept in a value |
   | JS, WASM, Java, .NET | not well-formed UTF-16 refused before it crosses (WASM checks ahead of the boundary's `TextEncoder`) | as the C ABI |
   | Go, Swift | Swift cannot hold a surrogate; a Go string may hold invalid UTF-8, which the C ABI refuses (*not yet observed*) | as the C ABI |
   | Markdown vault | values are written escaped, never altered (U+FEFF and controls as `\u` escapes) | see Decision 8 for keys |

4. **Values are never normalised.** `'é'` and `'e' + U+0301` are different
   strings, keys and values, as in Neo4j (observed). `normalize()` and
   `IS NORMALIZED` are the only way to a normal form. The one fold is on a
   vault *file name*: the case fold of
   [ADR-0406](./0406-markdown-vault-snapshot-codec.md), and NFC composition
   once ADR-0647 is accepted. It never applies to a value.
5. **Comparison and ordering are by code point.** The manual: "it is their
   Unicode codepoints that are compared". No collation, no locale. UTF-16
   order would differ, and both engines agree it does not apply: U+1F600
   sorts after U+FFFD (observed).
6. **Length counts scalar values.** `size`, `char_length` and
   `character_length`, and the unit of `left`, `right`, `substring` and
   `reverse`, are code points, not bytes, UTF-16 units or grapheme clusters
   (manual: "the number of Unicode characters in a `STRING`"): `size('😀')`
   is 1, `size('e' + U+0301)` is 2. `toUpper` and `toLower` use the full
   default case mapping (`'ß'` to `'SS'`), with no locale.
7. **Unsafe characters are escaped on output.** A character
   `is_unsafe_output_char` marks (controls, and format characters such as
   U+202E and U+200B) is never written raw by a mode a person or a model
   reads, as ADR-1002 decides. Bidi and format characters in JSON-family
   output and the HTTP body are raw today (*gap*, observed) until it lands.
8. **Names** are decided by ADR-1002, [ADR-0182](./0182-unicode-identifiers.md),
   [ADR-1027](./1027-a-token-name-is-never-empty-or-null-byte-bearing.md)
   and [ADR-1090](./1090-markdown-commit-gate-refuses-names-the-checkpoint-cannot-write.md);
   this ADR adds nothing. Three questions stay open: which spellings an
   extension package name accepts, which spelling a vault key reads back in
   after a reopen, and what happens to a name a checkpoint cannot write.
   Decisions 1 to 7 hold whichever way they go.

## Verification

Each rule is enforced against an expected value the engine did not write
([ADR-1089](./1089-cross-surface-parity-carries-doc-cited-and-oracle-observed-expectations.md)):

- **Corpus rows** in `strings.json`, documented (manual quote) or observed
  (Neo4j version): the 18 probes; U+0000 in a value, key and pattern; a
  supplementary character at every split of `left`, `right` and
  `substring`; each Decision 3 refusal per surface, for a lone surrogate and
  for invalid UTF-8 (`FF`, truncated, overlong NUL, encoded surrogate). An
  observed row records Neo4j's difference beside Relate's refusal.
- **Output and vault rows**: ADR-1002's per-mode hostile-list test, and
  the vault string-hazard round trips with U+0000 and U+FEFF added.

**Property-test plan** (proptest, [ADR-0268](./0268-proptest-property-testing.md); plan only, no code here):

| Property | Input | Expected |
| --- | --- | --- |
| Carry | arbitrary `String` (U+0000 included) as value, key and parameter | returned identical over the Rust API, C ABI, HTTP, Bolt, MCP and every client that can hold it |
| Refuse | arbitrary non-UTF-8 bytes; UTF-16 with lone surrogates | refused, nothing written, no U+FFFD stored |
| Durable | arbitrary strings, then WAL replay, checkpoint and reopen (native and memory VFS, every snapshot format) | equal scalar sequence |
| Count, order | arbitrary strings and pairs | `size` is the scalar count; `left(s, n) + substring(s, n)` rebuilds `s`; `<` and `ORDER BY` follow code point order; `=` only for identical scalars |
| No fold | a string and its NFC and NFD forms | equal only if identical; `normalize` reaches the documented form |
| Escape | arbitrary strings into every text and JSON mode | no unsafe character raw; decoding returns the string |

Generators weight the boundary scalars (U+0000, U+D7FF, U+E000, U+10FFFF), combining, bidi and format characters.

## Alternatives considered

- **Follow Neo4j's lossy wire decoders.** Hides corruption. Rejected.
- **Normalise to NFC, or order by UTF-16 or collation.** Changes identity
  and contradicts the documented comparison. Rejected.

## Consequences

- A surface that repairs, truncates or normalises a value breaks a named rule.
- A client that relied on Neo4j's substitution sees an error and fixes its
  encoder. The *gap* rows stay red until fixed, never allowlisted.
- Lands alone as proposed; corpus rows, property tests and fixes follow.
  Error kinds are unchanged: a refusal uses each surface's existing error.
