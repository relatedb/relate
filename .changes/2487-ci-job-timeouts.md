### Notes

- Every job in `ci.yml` now has `timeout-minutes` (three times the largest recent duration, rounded up to 5), so a hung step fails the job instead of holding the merge queue for GitHub's six-hour default. The CI gate's failure output says a timeout is a hang to investigate, never a reason to raise the limit.
