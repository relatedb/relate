### Notes

- `actions/setup-go` and `gosonic` steps in `ci.yml` (and `setup-go` in the cadences) now carry their own `timeout-minutes`, shorter than the job's, so a hung step fails with a log instead of the whole job being cancelled with none; the CI gate's timeout message says to save evidence.
