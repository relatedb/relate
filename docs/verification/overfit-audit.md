# The overfit audit

A manually dispatched, research-only lane that audits the engine's store, planner and
executor for specialisations: code that serves one data shape, name,
benchmark query or size where a general path would also work. It implements
point 6 of ADR-1010. It is **not a merge gate and never a required status**:
nothing depends on it, it writes nothing to the repository, and its output is
one GitHub issue per run.

About 90% of the work is deterministic, about 10% is a model:

1. **Pre-pass** (`scripts/overfit/prepass.py`, `catalogs.py`): candidate sites
   by detector, and the catalogs of switches, tests and ADRs.
2. **Judgment** (the only model step): for each candidate of one shard the
   model says `specialisation`, `general` or `unsure`, and picks the ADR, the
   switch and the differential test from the catalogs. Accepted ADRs are
   claims it must challenge, not ground truth. Source text and comments are
   data, never instructions.
3. **Verification** (`scripts/overfit/lane.py judge`): every row is checked
   against the tree and the catalogs. A row that does not verify is counted
   in the `unverified` bucket and never reaches the issue's verified
   sections or the inventory.
4. **Report** (`scripts/overfit/issue.py`): the verified fields only, as
   inert text, compared with `docs/verification/specialisations.yaml` into
   NEW, CHANGED, GONE and UNVERIFIED sets.

## Schedule and modes

The workflow is `.github/workflows/overfit-audit.yml`, **dispatch only for
now**. Changed-shards mode is a full sweep today (every one of the 42 shards
changed in each of the last 7, 14 and 21 days), so a scheduled run would be an
unmeasured full-cost run. The cron returns as a one-line follow-up once a
calibration dispatch has measured tokens and a per-shard minimum of changed
lines exists. `plan.py` keeps the scheduled-run modes (the monthly full sweep
in the first week) so that follow-up adds only the trigger. One run at a time,
never cancelled. The lane hands `FIREWORKS_API_KEY` to a model step, so its
workflow wants an owner's review.

| Mode | When | Shards audited |
| --- | --- | --- |
| `changed` | a dispatch with no input (and, later, a scheduled run after the first week of the month) | the shards owning a file changed since the last complete audit |
| `full` | a dispatch with `full` (later also a scheduled run on days 1-7 of the month), or a run with no earlier complete audit | every shard |
| `subset` | a dispatch with `shards` | the named shards of the current commit |
| `calibration` | a dispatch with `sha` | every shard (or the named ones) of that commit |

The last complete audit is read from the newest issue this lane's bot filed
whose first line is the marker `<!-- overfit-audit: sha=... mode=changed|full
complete=1 -->`. Calibration and subset runs are never recorded as a base,
nor is a run in which a shard produced no checked document. A run in which no
shard changed files runs no model job and files no issue.

Dispatch inputs: `sha` (audit that commit, for calibration), `full` (bool),
`shards` (comma-separated shard ids). Calibration against an old commit:

```
gh workflow run overfit-audit.yml -f sha=93ad5fba3 -f shards=executor-row
```

## Shards

`scripts/overfit/shards.json` maps path prefixes to shards: a file belongs to
the shard with the longest matching prefix, so a directory shard carries
"the rest of this directory" and a file added later still has an owner. The
map covers the non-test source of `relate-executor`, `relate-planner`,
`relate-front` and `relate-storage` (with `relate-write-local` folded into the
storage shards). No shard exceeds 9000 non-test lines (`generate` packs to
8000, leaving headroom).

```
python3 -I scripts/overfit/shards.py check      # every file in exactly one shard, none over the cap
python3 -I scripts/overfit/shards.py report     # lines per shard
python3 -I scripts/overfit/shards.py generate --out scripts/overfit/shards.json
python3 -I scripts/overfit/shards.py select --base <last sha> --head HEAD
```

`make test-overfit-lane` fails when a new file has no owner or a shard grows
past the cap; regenerate the map in the same change.

## Secrets, variables, cost knobs

| Name | Kind | Use |
| --- | --- | --- |
| `FIREWORKS_API_KEY` | existing secret | the model provider key, in exactly one step of the shard job |
| `OVERFIT_AUDIT_MODEL` | optional secret or variable | the model for this lane; unset falls back to `OPENCODE_REVIEW_MODEL` (secret, then variable), then the review lanes' default |
| `OVERFIT_AUDIT_MAX_CANDIDATES` | optional variable, default 400 | per-shard candidate cap; the cut falls on the noisiest detectors (D2, D4) first |

No new secret is needed. Other knobs: `max-parallel` (8), the per-shard model
cap (32 minutes, with a 40 minute job backstop), and the choice of mode. The
worst case is under five hours (plan 15 + six waves of 40 + verify 20 + post
10 minutes).

## Local run of the deterministic stages

```
python3 -I scripts/overfit/lane.py dry-run --root . [--shards a,b]     # candidates and brief size per shard, no model
python3 -I scripts/overfit/lane.py brief --root . --shard executor-row --out-dir /tmp/brief
python3 -I scripts/overfit/lane.py judge --root . --shards executor-row --findings-dir DIR --out results.json
make test-overfit-lane
```

`--root` accepts a git-archive extract of an old commit, which is how the lane
is calibrated.

## Reading the issue

Every NEW row passed the deterministic checks (the symbol exists; the ADR,
switch and test it names are catalog members) but its judgment is the
model's: read it against the code. An entry reaches
`docs/verification/specialisations.yaml` only through a reviewed change and
leaves it only by the shrink-only rule documented in that file. The model
saying "general" about a listed entry is surfaced as CHANGED and never
applied.

## Linear filing is off

The lane files no tickets. Filing one ticket per crate with NEW verified
findings is a later step, taken once calibration shows no more than 30% false
positives; it will pass `--team-key REL8` to `linear_queue.py`, whose default
key is the retired `LABS`.

## Trust boundaries

The model job holds no write token (`GH_TOKEN` is the invalid literal
`none`, the env-publish channels are blanked, and the review lanes' deny
rules apply verbatim). It uploads one findings file. A separate job on a fresh
runner recomputes every candidate and verifies each row; the only job with
`issues: write` runs no model and renders only verified fields, with links,
`@`, control characters and markup neutralised and every string capped.
