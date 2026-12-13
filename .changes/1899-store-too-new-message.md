### Changed

- Opening a store written by a newer release now says so. The refusal names
  the format versions this release reads and tells you to open the store with
  a newer release (`unsupported snapshot version 9999: this store was written
  by a newer release (this one reads format versions 1 to 10); open it with a
  newer release`). The error class and exit code are unchanged.
