### Notes

- The shard-coverage exemption table now only shrinks: an entry not on the merge base fails the bats job unless a maintainer other than the author applied the `shard-exemption-approved` label after the last push (the public-API approval rule, one implementation), and the failure says how to fix it.
