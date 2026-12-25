### Fixed

- Listing a directory whose path cannot be examined (permission denied on a parent) now fails with an I/O error instead of reading as an empty directory; only a missing path (or one under a bundle file) lists as empty.

### Notes

- New gate "NativeVfs OS faults": a 90-cell conformance table of every native `Vfs` entry point against ENOENT, ENOTDIR, EISDIR, EACCES, a dangling symlink and a regular file at the path itself; the EACCES column runs under an unprivileged uid when the test runs as root.
