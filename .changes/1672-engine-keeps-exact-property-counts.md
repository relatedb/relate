### Notes

- The engine graph now keeps exact property counts per entity kind: the row
  count and, per property key, how many rows carry a non-null value of each
  value shape. They move where a commit or a WAL replay applies its ops (so a
  rolled-back or conflicting transaction never touches them), are counted per
  slice on checkpoint load, are recounted when an aborted write window is
  undone, and are frozen into the checkpoint cut. Nothing reads them yet: the
  checkpoint writer's promoted-column choice (ADR-0864) still walks the rows;
  the writer change follows in its own PR. Write-path cost: instructions
  retired within +0.6% on create, set, remove and delete, and the fraud and
  identity loadtests within noise.
