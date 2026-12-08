---
type: adr
area: engine
claim: 1092874c8268f9b77071e2485d243660a95d505e
date: 2026-12-08
deciders: Relate maintainers
name: 0829-iceberg-v2-filesystem-snapshot-codec
status: accepted
tags:
  - checkpoint
  - storage
  - interop
title: An experimental filesystem Apache Iceberg v2 snapshot codec behind a default-off feature
REFERENCES:
  - "[[adr/0050-snapshot-codecs]]"
  - "[[adr/0105-optional-parquet-codec]]"
  - "[[adr/0106-json-snapshot-pull-identity]]"
  - "[[adr/0537-experimental-snapshot-codecs]]"
---

# 0829: An experimental filesystem Apache Iceberg v2 snapshot codec behind a default-off feature

## Context

A Relate store is a fsync'd WAL plus a checkpoint image written by a snapshot
codec ([ADR-0050](./0050-snapshot-codecs.md)). Every codec so far is private
to Relate: a reader must open the store through Relate to see its data.
Analytics engines (DuckDB, Spark, Trino, PyIceberg) read Apache Iceberg
tables from a directory without a catalog, so a checkpoint written as an
Iceberg v2 table would let them read a store directly.

The codec must keep ADR-0050's contract: the WAL, commit durability and the
checkpoint choreography stay unchanged, and the codec owns only the store's
checkpoint objects. The experimental codecs are measured behind a default-off
feature before any promotion ([ADR-0537](./0537-experimental-snapshot-codecs.md)).

## Decision

The `iceberg-codec` Cargo feature compiles an experimental snapshot codec,
`SnapshotCodecKind::Iceberg`. The feature is off by default, implies the
`parquet` feature (Iceberg data files are Parquet), and is native-only. The
CLI `full` bundle enables it. The `agent` and `minimal` bundles do not, because
they omit Parquet ([ADR-0106](./0106-json-snapshot-pull-identity.md)).

On disk, a checkpoint of an Iceberg store consists of:

- `manifest.json`: the shared root envelope, as for every root-layout codec.
  Its publication is the commit point of a checkpoint.
- `graph.iceberg.json`: the payload pointer. It holds the checkpoint LSN, the
  value encoding, the next node and relationship ids and the ontology document.
- `iceberg/nodes/` and `iceberg/relationships/`: two Iceberg v2 tables. Each
  holds `metadata/version-hint.text`, `metadata/vN.metadata.json`, Avro
  manifest lists and manifests, and Parquet files under `data/`.

The tables live under `iceberg/` rather than at the store root because the
Parquet codec's evidence probe treats a root `nodes/` or `relationships/`
directory as Parquet store evidence. Placing Iceberg there would make an
Iceberg store read as a mixed-codec store.

Each table's Parquet schema carries Iceberg field ids in the `PARQUET:field_id`
metadata. Node rows hold the id, the labels and the properties; relationship
rows hold the id, the type, the start and end node ids and the properties.
Property values use the same cypher-json conversion as the JSON and rkyv
codecs, stored as one JSON string per row.

Each checkpoint writes a fresh Parquet data file per table and a new snapshot
whose manifest list references only that file. The snapshot records the
checkpoint LSN in its summary (`relate.checkpoint-lsn`). Earlier snapshots
stay readable through their own metadata until an explicit expiration removes
them. Expiration is a helper, not a timer: it keeps the most recent N
snapshots and removes files no retained snapshot references.

Publication runs in this order, all inside the existing staged-payload
protocol: write the data files and manifests, write each table's new metadata
file, advance each `version-hint.text`, then publish the pointer and the
envelope. The envelope is the commit point.

A load reads the envelope, then the pointer, and checks the pointer's LSN
against the envelope's. For each table it selects the newest snapshot whose
`relate.checkpoint-lsn` equals that LSN. A table that advanced past the
envelope, from a crash between the table writes and the envelope publication,
resolves to the snapshot the envelope names. A table with no snapshot at that
LSN is a damaged store and fails the open.

Avro manifest lists and manifests are written and read by a minimal encoder
that covers the Iceberg v2 manifest schemas. It adds no crate dependency.

## Alternatives considered

- **Iceberg tables at the store root (`nodes/`, `relationships/`).** Rejected:
  the Parquet codec's evidence probe would classify such a store as Parquet.
- **Incremental reuse of unchanged data files.** Deferred: it needs dirty-window
  tracking per table and a manifest that carries existing entries forward. The
  first version rewrites each table per checkpoint, the same trade the JSON
  codec makes.
- **The `iceberg-rust` crate (async, `opendal`).** Rejected for the first
  version: it brings an async runtime and an object-store stack into
  `relate-storage`, which is synchronous and runs on the `Vfs` abstraction.
- **A catalog (REST, Glue, Nessie).** Out of scope. A catalog-backed reader is a
  read path, not a snapshot codec.

## Consequences

- An Iceberg store is readable by Iceberg engines from its directory, at the
  granularity of checkpoints. Uncheckpointed WAL writes are not visible to them.
- Relative file paths in the metadata keep the store relocatable under clone and
  bundle. Interoperability with each Iceberg reader is an acceptance check of the
  feature, not an assumption of this ADR.
- Retained snapshots grow the store until expiration runs. The first version
  exposes no retention setting on the CLI.
- The feature adds the Arrow and Parquet dependency tree to builds that enable
  it. It adds no crate.
- Iceberg stores are readable only by builds compiled with `iceberg-codec`, the
  same fail-closed behavior as the other experimental codecs.
