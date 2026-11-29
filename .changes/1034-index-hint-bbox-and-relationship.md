### Fixed

- A `USING INDEX` hint is now accepted over a `point.withinBBox(…)` predicate on
  the hinted property and on a relationship variable whose pattern carries the
  hinted type (`MATCH ()-[r:REL]->() USING INDEX r:REL(age) WHERE r.age > 1`);
  both were rejected as unfulfillable (42N76).
