### Notes

- The nightly dependency-advisory scan files its tracking issue when a scan job is cancelled (a job past its timeout) as well as when one fails, instead of ending without an alarm. `scripts/tests/test_workflow_alarms.py` pins the report job's condition.
