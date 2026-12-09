### Changed

- The GQL `SIMPLE` path mode (`MATCH SIMPLE (a)-->+(b)`) now requires the
  `simple-path-mode` preview flag (`RELATE_PREVIEW=simple-path-mode`,
  `--preview simple-path-mode`, `OpenOptions.preview`, or `relate.yaml`);
  without it the statement fails with the preview error, matching Neo4j,
  which rejects the mode. `WALK`, `TRAIL` and `ACYCLIC` are unchanged
  (ADR-0857).
