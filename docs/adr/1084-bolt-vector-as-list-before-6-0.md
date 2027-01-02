---
type: adr
area: surface
claim: 162addbe331233eaf8b8870cb7c858a5e96d3363
date: 2026-12-30
deciders: the maintainers
name: 1084-bolt-vector-as-list-before-6-0
status: accepted
tags:
  - bolt
  - dialect
title: A Vector crosses Bolt 4.4 and 5.4 as the list of its coordinates
REFERENCES:
  - "[[adr/0272-bolt-path-struct]]"
  - "[[adr/0822-embedding-producer-default-precision]]"
  - "[[adr/1018-bolt-6]]"
---

# ADR-1084: A Vector crosses Bolt 4.4 and 5.4 as the list of its coordinates

## Context

Bolt 4.4 and 5.4 have no Vector type. ADR-1018 decision 9 kept the string form
(`vector([...], 3, FLOAT16)`) for those versions, which was the form Relate's
Vector had had on the wire since it became a value kind. Two facts make that form
wrong for a driver:

- Before Vector was a value kind, an embedding was a list property and a driver
  read it as a list. An application that wrote and read embeddings with a Neo4j
  driver worked, and the string form broke it without any change on its side: the
  Neo4j-compat write `db.create.setNodeVectorProperty` now stores a vector.
- Neo4j's answer to a pre-6.0 driver for a genuine VECTOR value is the placeholder
  map `{originalType, reason}` plus an `UnsupportedType` notification (recorded in
  the 6.0 probe), which no application can use. A string is no better.

## Decision

A Vector result on a 4.4 or 5.4 connection is the PackStream list of its
coordinates: a Float per coordinate for a float kind, an Int for an integer kind.
A coordinate is the stored value widened to a double, so a FLOAT16 vector reads
back its half-precision values; storage precision is unchanged (ADR-0822). The
list is a container and counts one nesting level against the shared limit, like
any list. Bolt 6.0 keeps the `0x56` structure (ADR-1018 decision 9). Vector
parameters, a UUID, and every other value are unchanged.

**Breaking change, owner-approved:** the 4.4/5.4 wire form of a Vector result
changes from a String to a List.

## Consequences

- A 4.4 or 5.4 driver reads an embedding as a list of floats again.
- A client that parsed the old string form (none is known) must read the list.
- The element values are not Neo4j's float32 widening for a FLOAT16 vector;
  a client needing full precision stores the property as a list.

## Later references

This ADR supersedes the string-form sentence of ADR-1018 decision 9; the rest of
that decision stands.
