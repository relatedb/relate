### Notes

- The C ABI fuzz, Jepsen nightly and Jepsen follower lanes now print the remediation block (why it is a rule, how to fix, escalation) when a lane fails, through the shared `scripts/remediation.sh`, and a script test pins that every lane failure carries it.
