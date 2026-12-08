### Notes

- `publish-registries.yml` gained the AAR-only Central recovery dispatch
  (`maven-aar-only=true` with `maven=true`) — the arm ADR-0750's job
  comment promised but never built — and the Maven job's publisher
  scripts now come from the dispatching commit rather than the tag, so
  a publisher bug fixed on main reaches the re-publish of an older tag
  (ADR-0828). First exercised recovering the v1.6.0 Android AAR, whose
  jars were already on Central while the AAR was lost to a
  since-fixed publisher bug frozen in the tag's tree.
