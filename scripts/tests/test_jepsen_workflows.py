#!/usr/bin/env python3
"""The Jepsen workflows' structure: the nightly runs the memory-vfs negative
control and fails when it comes out green (a control that loses nothing makes
every green lane vacuous), every lane's exit code reaches the final failure
step, and the follower lane's `pin` input has a blank default so the rig
default in `inputs.pin || '1'` can apply."""
import unittest

import yaml
from script_loader import ROOT

FIX = (
    "testing/jepsen/README.md: a fault that cannot fail a known-bad config cannot validate a good one. "
    "Restore the control step and its verdict, or write a new ADR; escalate to the human driver before removing it."
)


def workflow(name):
    doc = yaml.safe_load((ROOT / ".github/workflows" / name).read_text())
    doc["on"] = doc.get("on", doc.get(True))  # YAML 1.1 reads the bare key `on` as True
    return doc


def steps(name, job):
    return workflow(name)["jobs"][job]["steps"]


def by_id(name, job, step_id):
    return next(s for s in steps(name, job) if s.get("id") == step_id)


class NightlyControl(unittest.TestCase):
    def test_the_negative_control_runs_the_memory_vfs_lane_and_records_its_exit(self):
        step = by_id("jepsen.yml", "jepsen", "jepsen-memory-vfs")
        self.assertEqual(step["env"]["LANE"], "memory-vfs", FIX)
        self.assertIn("always()", step["if"], "one red lane must not skip the control\n" + FIX)
        self.assertIn('echo "rc=$rc" >> "$GITHUB_OUTPUT"', step["run"], FIX)
        self.assertIn("./run.sh", step["run"], FIX)
        self.assertIn("JEPSEN_SUFFIX", step["env"], "the control needs its own container and volume\n" + FIX)

    def test_the_lane_fails_when_the_control_comes_out_green(self):
        """run.sh exits 0 for memory-vfs only when the control LOST acked writes; any other exit is a
        control that proves nothing, and the final step must turn it into a red job."""
        final = next(s for s in steps("jepsen.yml", "jepsen") if s.get("name") == "Fail when any lane failed")
        self.assertEqual(final["env"]["MEMORY_VFS_RC"], "${{ steps.jepsen-memory-vfs.outputs.rc }}", FIX)
        self.assertIn('"${MEMORY_VFS_RC:-0}" != "0"', final["run"], FIX)
        # ... and a control that never reported on a run that should have run it is red, not green.
        self.assertIn('-z "${WORKLOAD:-}" && -z "${MEMORY_VFS_RC:-}"', final["run"], FIX)
        self.assertEqual(final["env"]["WORKLOAD"], "${{ github.event.inputs.workload }}", FIX)
        control = by_id("jepsen.yml", "jepsen", "jepsen-memory-vfs")
        self.assertIn("github.event.inputs.workload == ''", control["if"], "the final step's condition must match when the control runs\n" + FIX)

    def test_every_lane_that_records_an_rc_is_gated_by_the_final_step(self):
        """Each step writing `rc=$rc` has an id (else nothing can read it), is wired into the final
        step's env, and the final script fails the job on a non-zero value of that variable."""
        job_steps = steps("jepsen.yml", "jepsen")
        final = next(s for s in job_steps if s.get("name") == "Fail when any lane failed")
        writers = [s for s in job_steps if 'echo "rc=$rc"' in s.get("run", "")]
        rc_vars = [v for v in final["env"] if v.endswith("_RC")]
        self.assertEqual(len(writers), len(rc_vars), "every lane that records an rc is wired, and no wiring is orphaned\n" + FIX)
        self.assertIn("MEMORY_VFS_RC", rc_vars, FIX)
        for step in writers:
            self.assertIn("id", step, f"{step.get('name')}: a lane without an id cannot reach the final step\n{FIX}")
            ref = f"${{{{ steps.{step['id']}.outputs.rc }}}}"
            wired = [var for var, value in final["env"].items() if value == ref]
            self.assertEqual(len(wired), 1, f"{step['id']} is wired into the final step's env once\n{FIX}")
            self.assertIn(f'"${{{wired[0]}:-0}}" != "0"', final["run"], f"{step['id']}: the final step must fail on it\n{FIX}")


class FollowPin(unittest.TestCase):
    def test_the_pin_input_defaults_blank_so_the_rig_default_applies(self):
        doc = workflow("jepsen-follow.yml")
        self.assertEqual(doc["on"]["workflow_dispatch"]["inputs"]["pin"]["default"], "", "a non-empty default is truthy, so `inputs.pin || '1'` never applies")

    def test_the_lazyfs_rig_pins_by_default_and_the_volume_rig_does_not(self):
        job = steps("jepsen-follow.yml", "follow")
        lazy = next(s for s in job if s.get("name", "").startswith("Run the follower lane on the lazyfs"))
        volume = next(s for s in job if s.get("name", "").startswith("Run the follower lane (writer kill -9"))
        self.assertIn("github.event.inputs.pin || '1'", lazy["env"]["PIN_KNOWN_DEFECT"])
        self.assertIn("github.event.inputs.pin || '0'", volume["env"]["PIN_KNOWN_DEFECT"])

    def test_the_input_description_matches_the_default(self):
        doc = workflow("jepsen-follow.yml")
        text = doc["on"]["workflow_dispatch"]["inputs"]["pin"]["description"]
        self.assertIn("blank", text)
        self.assertNotIn("0 (default)", text)


if __name__ == "__main__":
    unittest.main()
