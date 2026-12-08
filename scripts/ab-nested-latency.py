#!/usr/bin/env python3 -I
"""Time the nested-body queries on every binary in <out>/bins, interleaved.

usage: ab-nested-latency.py <out-dir> [reps]

Reads <out-dir>/order.tsv (label, ref, subject per line, in report order),
runs each query on each binary `reps` times per query, rotating which
binary goes first so no binary always runs first, with the in-process
`timings.elapsed_ms` the CLI reports (no process-start cost), once per
RELATE_QUERY_THREADS setting. Writes <out-dir>/report.json and
<out-dir>/REPORT.md; every binary must answer the same sum.
"""
import json, os, statistics, subprocess, sys, time

out = sys.argv[1]
reps = int(sys.argv[2]) if len(sys.argv) > 2 else 15
rows = [l.split("\t") for l in open(f"{out}/order.tsv").read().splitlines() if l]
bins = {r[0]: f"{out}/bins/{r[0]}" for r in rows}
meta = {r[0]: (r[1], r[2]) for r in rows}
labels = [r[0] for r in rows]
threads = os.environ.get("RELATE_AB_THREADS", "1 0").split()

UNW = "UNWIND range(1, 100000) AS i "
QUERIES = {
    "engine_sum": UNW + "RETURN sum(i * 2 + 1) AS s",
    "call_subquery": UNW + "CALL { WITH i RETURN i * 2 + 1 AS v } RETURN sum(v) AS s",
    "bare_collect": UNW + "RETURN sum(head(COLLECT { WITH i AS x RETURN x * 2 + 1 AS v })) AS s",
    "fn_query_body": "DEFINE FUNCTION f(x) { RETURN x * 2 + 1 AS v LIMIT 1 } " + UNW + "RETURN sum(f(i)) AS s",
    "procedure": "DEFINE PROCEDURE p(x) { RETURN x * 2 + 1 AS v } " + UNW + "CALL p(i) YIELD v RETURN sum(v) AS s",
    "fn_expr_body": "DEFINE FUNCTION f(x) = x * 2 + 1 " + UNW + "RETURN sum(f(i)) AS s",
}


def run(label, query, thread):
    env = dict(os.environ, RELATE_PREVIEW="local-callables", RELATE_TELEMETRY="off",
               RELATE_QUERY_THREADS=thread)
    p = subprocess.run([bins[label], "--format", "json", query], capture_output=True, text=True, env=env)
    if p.returncode != 0:
        return None, (p.stderr or p.stdout).strip()[:200]
    j = json.loads(p.stdout)
    return j["timings"]["elapsed_ms"], json.dumps(j["data"])


report = {"labels": labels, "meta": meta, "reps": reps, "configs": {}, "load": {}}
report["load"]["before"] = os.getloadavg()
for thread in threads:
    cfg = {}
    samples = {(q, l): [] for q in QUERIES for l in labels}
    answers = {(q, l): set() for q in QUERIES for l in labels}
    for rep in range(reps):
        order = labels[rep % len(labels):] + labels[: rep % len(labels)]
        for q, text in QUERIES.items():
            for l in order:
                ms, ans = run(l, text, thread)
                if ms is None:
                    answers[(q, l)].add("ERR " + ans)
                else:
                    samples[(q, l)].append(ms)
                    answers[(q, l)].add(ans)
    for q in QUERIES:
        cfg[q] = {}
        for l in labels:
            s = samples[(q, l)]
            cfg[q][l] = {
                "min": min(s) if s else None,
                "median": statistics.median(s) if s else None,
                "answers": sorted(answers[(q, l)]),
            }
    report["configs"][thread] = cfg
report["load"]["after"] = os.getloadavg()
json.dump(report, open(f"{out}/report.json", "w"), indent=1)

md = ["# Nested-body latency A/B", ""]
md.append(f"{reps} interleaved repetitions per cell, `timings.elapsed_ms` of the release CLI, 100,000 rows, "
          f"one machine. Load average before/after: {report['load']['before'][0]:.1f} → {report['load']['after'][0]:.1f}.")
md.append("")
md.append("| label | ref | commit |")
md.append("| --- | --- | --- |")
for l in labels:
    md.append(f"| `{l}` | {meta[l][0]} | {meta[l][1]} |")
for thread, cfg in report["configs"].items():
    name = "1 query thread (sequential)" if thread == "1" else "all cores" if thread == "0" else f"{thread} threads"
    md += ["", f"## {name}: min ms, and min relative to `{labels[0]}`", ""]
    md.append("| query | " + " | ".join(f"`{l}`" for l in labels) + " |")
    md.append("| --- | " + " | ".join("---" for _ in labels) + " |")
    for q in QUERIES:
        base = cfg[q][labels[0]]["min"]
        cells = []
        for l in labels:
            m = cfg[q][l]["min"]
            cells.append("ERR" if m is None else f"{m:.0f} ({m / base * 100 - 100:+.0f}%)")
        md.append(f"| {q} | " + " | ".join(cells) + " |")
    bad = [(q, l) for q in QUERIES for l in labels if len(cfg[q][l]["answers"]) != 1
           or cfg[q][l]["answers"] != cfg[q][labels[0]]["answers"]]
    if bad:
        md += ["", f"**Answers differ or errored for:** {bad[:8]}"]
open(f"{out}/REPORT.md", "w").write("\n".join(md) + "\n")
print("\n".join(md))
