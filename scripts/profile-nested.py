#!/usr/bin/env python3 -I
"""callgrind + perf the nested-body queries on every binary in <out>/bins.

usage: profile-nested.py <out-dir>

Per binary and query: a callgrind run at CG_ROWS rows (deterministic
instruction counts; raw output kept gzip'd plus the callgrind_annotate self
and inclusive tables), `perf stat` counters over PERF_REPS runs, and a
`perf record -g` sample at PERF_ROWS rows. Every step is best effort: a
missing tool or a refused counter is recorded in <out>/prof/MISSING.txt, not
fatal.
"""
import gzip, json, os, shutil, subprocess, sys

out = sys.argv[1]
CG_ROWS = int(os.environ.get("CG_ROWS", "50000"))
PERF_ROWS = int(os.environ.get("PERF_ROWS", "400000"))
PERF_REPS = int(os.environ.get("PERF_REPS", "5"))
rows = [l.split("\t") for l in open(f"{out}/order.tsv").read().splitlines() if l]
labels = [r[0] for r in rows]
prof = f"{out}/prof"
os.makedirs(prof, exist_ok=True)
missing = []


def queries(n):
    unw = f"UNWIND range(1, {n}) AS i "
    return {
        "engine_sum": unw + "RETURN sum(i * 2 + 1) AS s",
        "call_subquery": unw + "CALL { WITH i RETURN i * 2 + 1 AS v } RETURN sum(v) AS s",
        "bare_collect": unw + "RETURN sum(head(COLLECT { WITH i AS x RETURN x * 2 + 1 AS v })) AS s",
        "fn_query_body": "DEFINE FUNCTION f(x) { RETURN x * 2 + 1 AS v LIMIT 1 } " + unw + "RETURN sum(f(i)) AS s",
        "procedure": "DEFINE PROCEDURE p(x) { RETURN x * 2 + 1 AS v } " + unw + "CALL p(i) YIELD v RETURN sum(v) AS s",
        "fn_expr_body": "DEFINE FUNCTION f(x) = x * 2 + 1 " + unw + "RETURN sum(f(i)) AS s",
    }


env = dict(os.environ, RELATE_PREVIEW="local-callables", RELATE_TELEMETRY="off", RELATE_QUERY_THREADS="1")


def cmd(label, text):
    return [f"{out}/bins/{label}", "--format", "json", text]


def sh(args, **kw):
    return subprocess.run(args, capture_output=True, text=True, env=env, **kw)


have_valgrind = shutil.which("valgrind") is not None
have_perf = shutil.which("perf") is not None
if not have_valgrind:
    missing.append("valgrind not installed")
if not have_perf:
    missing.append("perf not installed")

summary = {"cg_rows": CG_ROWS, "perf_rows": PERF_ROWS, "cg": {}, "stat": {}}
cg_q = queries(CG_ROWS)
pf_q = queries(PERF_ROWS)
for label in labels:
    for q in cg_q:
        if have_valgrind:
            base = f"{prof}/cg.{label}.{q}"
            p = sh(["valgrind", "--tool=callgrind", f"--callgrind-out-file={base}.out",
                    "--dump-instr=no", "--collect-systime=no", "--cache-sim=no"] + cmd(label, cg_q[q]))
            if p.returncode != 0 or not os.path.exists(f"{base}.out"):
                missing.append(f"callgrind {label} {q}: rc={p.returncode} {p.stderr[-300:]}")
                continue
            total = None
            for tag, extra in (("self", []), ("incl", ["--inclusive=yes"])):
                a = sh(["callgrind_annotate", "--threshold=99.9", "--show-percs=no"] + extra + [f"{base}.out"])
                open(f"{base}.{tag}.txt", "w").write(a.stdout)
                if a.returncode != 0:
                    missing.append(f"callgrind_annotate {label} {q} {tag}: {a.stderr[-200:]}")
            with open(f"{base}.out", "rb") as f, gzip.open(f"{base}.out.gz", "wb") as g:
                shutil.copyfileobj(f, g)
            os.remove(f"{base}.out")
        if have_perf:
            ev = "instructions,cycles,cache-misses,branch-misses,L1-dcache-load-misses"
            runs = []
            for _ in range(PERF_REPS):
                p = sh(["perf", "stat", "-x,", "-e", ev] + cmd(label, pf_q[q]))
                if p.returncode != 0:
                    missing.append(f"perf stat {label} {q}: rc={p.returncode} {p.stderr[-200:]}")
                    break
                runs.append(p.stderr)
            if runs:
                open(f"{prof}/stat.{label}.{q}.txt", "w").write("\n=====\n".join(runs))
            if q != "engine_sum" or True:
                data = f"{prof}/perf.{label}.{q}.data"
                p = sh(["perf", "record", "-F", "999", "-g", "-o", data] + cmd(label, pf_q[q]))
                if p.returncode == 0 and os.path.exists(data):
                    for tag, extra in (("self", ["--no-children"]), ("incl", ["--children"])):
                        r = sh(["perf", "report", "-i", data, "--stdio", "--sort", "symbol", "-g", "none",
                                "--percent-limit", "0.05"] + extra)
                        open(f"{prof}/perf.{label}.{q}.{tag}.txt", "w").write(r.stdout)
                    os.remove(data)
                else:
                    missing.append(f"perf record {label} {q}: rc={p.returncode} {p.stderr[-200:]}")
open(f"{prof}/MISSING.txt", "w").write("\n".join(missing) + "\n")
print("profile-nested: done;", len(missing), "missing/failed steps")
