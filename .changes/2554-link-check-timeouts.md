### Notes

- The docs link check treats a host that only times out as a warning and keeps failing on a 404, a DNS failure or a refused connection, so a slow external site no longer turns a PR or `main` red. A persistent timeout stays visible as a warning on every run.
