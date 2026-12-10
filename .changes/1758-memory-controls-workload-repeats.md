### Notes

- The memory-controls workload now runs on three fresh servers and reports the
  repeat with the least Processing Min (`repeat_processing_rss_min_bytes` lists
  every repeat), so one server whose allocator holds 10-30 MB more than its
  peers can no longer set the metric. The memory-controls envelope is
  re-frozen with it.
