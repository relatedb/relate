### Changed

- Exact vector search over a large index scans on all configured query
  threads (`RELATE_QUERY_THREADS`, default: every core) instead of one.
  Results are unchanged — same ids, same scores, same ordering — and small
  populations stay on the serial scan.
