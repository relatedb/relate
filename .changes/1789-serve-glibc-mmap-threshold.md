### Fixed

- `relate serve` on glibc (the Linux release assets) now returns the memory
  its large query buffers used once they are freed: eight concurrent clients
  no longer leave a served store at its high-water mark (1360 MB held after
  the load, against 668 MB). The mmap threshold is pinned at 128 KiB before
  the store opens; an operator-set `MALLOC_MMAP_THRESHOLD_` stands. The musl
  container image and other platforms are unchanged. (REL8-2067)
