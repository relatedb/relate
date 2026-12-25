### Notes

- The WAL state-machine property test now drives a read-only follower beside
  the writer (`AppendMany` and `Follow` transitions): every follow is held to
  the model for the 1024-record batch bound, continuity and a monotonic
  cursor. Test-only; no engine change. Pins 3 known engine defects (tracked as a
  ticket in the code comments of `follow_model.rs`): this gate passing is not a
  clean bill for the follower. Each is permitted only over the leftover segment
  layout a kill leaves, and the harness goes red when the engine is fixed.
