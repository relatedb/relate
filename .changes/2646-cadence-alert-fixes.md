### Notes

- The cadence red-streak alert no longer repeats itself: it comments on an open issue only when the newest red run changed, closes the open issue of a workflow that no longer declares a schedule (it could never turn green), and quotes the first real error lines of the job log instead of the "terminal escape sequences" refusal.
