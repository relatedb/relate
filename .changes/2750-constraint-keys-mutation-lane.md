### Notes

- The executor's constraint-key index joins the weekly mutation lane in twelve shards (ADR-1014): the scope predicates and the wholesale rebuild's charge are now checked from outside, the six listed `constraint_keys/mod.rs` mutants leave the known-missed list, and the redundant `is_empty` early-outs are gone from the node and relationship seams.
