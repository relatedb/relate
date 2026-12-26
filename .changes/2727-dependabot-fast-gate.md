### Notes

- Dependabot pull requests now run the fast gate only until a maintainer applies the `full-ci` label, which starts the full matrix (ADR-1050); `.github/dependabot.yml` may never attach the label (`cargo xtask check-dependabot-labels`).
