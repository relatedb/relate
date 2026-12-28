### Notes

- The open-kill refusal pin test judges the memory disk only on a run whose setup held (a closed WAL segment the earlier killed commits left); a run that lost it to a detached rotation checkpoint is rebuilt on a fresh store, up to 5 attempts, and never passes.
