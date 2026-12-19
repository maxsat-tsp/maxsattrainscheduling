"""Rebuild the paper's numerical exhibits from the archived run records."""
from __future__ import annotations

import csv
import hashlib
import json
import math
import statistics
import sys
import tarfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
DATA = HERE / "cor_results.json"
METHODS = {"INC-Coarse": "v54b", "INC-Radix3": "v56", "INC-Mod+B": "v55", "INC-Mod": "v55a"}
NAMES = {"MaxSAT-Hyb": "CSOnet", "MaxSAT-DDD": "MaxSAT-Journal",
         "Gurobi-MIP": "BigM-Gurobi", "CPLEX-MIP": "BigM-CPLEX"}
# Shared presentation order for Table 5 and Figure 4.
OPEN_METHODS = ("MaxSAT-Hyb", "MaxSAT-DDD", "Gurobi-MIP", "CPLEX-MIP",
                "INC-Bin", "INC-Coarse", "INC-Radix3", "INC-Mod+B", "INC-Mod")
OBJECTIVES = ("finsteps123", "infsteps180", "cont")


def checked(root, version, name):
    directory, = root.glob(version + "_*")
    path = directory / name
    # The published base revision predates the extra v56 repetitions.
    if version == "v56" and name == "confirm_extra_snapshot.tar.gz" and not path.exists():
        directory = HERE / directory.name
        path = directory / name
    hashes = json.loads((directory / "archive_hashes.json").read_text())
    if hashlib.sha256(path.read_bytes()).hexdigest() != hashes[name]:
        raise ValueError(f"Checksum mismatch for {path}")
    return path


def rows(root, version, archive="complete_snapshot.tar.gz"):
    with tarfile.open(checked(root, version, archive)) as tar:
        for m in tar.getmembers():
            if not m.name.startswith(("hard/cases/", "followup/cases/", "confirm_extra/cases/", "cases/SAT/")):
                continue
            if not m.name.endswith("/result.json"):
                continue
            obj, name, repeat = m.name.split("/")[-4:-1]
            raw = tar.extractfile(m).read()
            done = json.load(tar.extractfile(m.name.replace("result.json", "completion.json")))
            if done["returncode"] or hashlib.sha256(raw).hexdigest() != done["result_sha256"]:
                raise ValueError(m.name)
            x = json.loads(raw)
            w = x.get("warmup") or {}
            qs = x["queries"]
            ev = qs[0]["threshold_evidence"] if qs else {}
            r = dict(objective=obj, name=name, repeat=int(repeat), source=version+"/"+m.name,
                     solver=x["solver_name"], seconds=x["total_time"], cutoff=x["timeout_seconds"],
                     proven=x["status"]=="ok", lb=x["lb"], ub=x["ub"], init=w.get("status","no_rc2"),
                     queries=len(qs), mode=ev.get("threshold_unary_mode"),
                     capacity=ev["threshold_budget_capacity"]-ev["maxsat_initial_cost_offset"] if qs else None,
                     clauses=qs[-1]["threshold_evidence"].get("threshold_unary_clauses") if qs else None)
            if x["objective"] != obj or r["lb"] > r["ub"] or r["proven"] != (r["lb"] == r["ub"]):
                raise ValueError(m.name)
            r.update(initial_lb=x["initial_lb"], initial_ub=x["initial_ub"],
                     handoff_lb=w.get("lb", x["initial_lb"]), handoff_ub=w.get("ub", x["initial_ub"]),
                     rc2_checkpoints=len(w.get("checkpoints", [])))
            if not (r["initial_lb"] <= r["handoff_lb"] <= r["lb"] <= r["ub"]
                    <= r["handoff_ub"] <= r["initial_ub"]):
                raise ValueError(f"Inconsistent phase bounds in {m.name}")
            if qs and (qs[0]["lower_before"], qs[0]["upper_before"]) != (r["handoff_lb"], r["handoff_ub"]):
                raise ValueError(f"Unexpected change before SAT in {m.name}")
            if qs:
                r["warmup"] = {k:w[k] for k in ("seconds","lb","ub")}
                r["trace"] = [{k:q[k] for k in ("seconds","target","outcome","cost")} for q in qs]
            yield r


def index(records):
    out = {}
    for row in records:
        key = row["objective"]+"/"+row["name"]
        if key in out:
            raise ValueError(f"Duplicate record {key}")
        out[key] = row
    return out


def export(root):
    # Use the same upper/reuse policy for both stages of the binary baseline.
    binary = index(r for r in rows(root,"v45_long600") if r["repeat"] == 0)
    tail = index(rows(root,"v49_cutoff2400","blocked_snapshot.tar.gz"))
    assert len(binary) == 216 and set(tail) == {k for k,r in binary.items() if not r["proven"]}
    binary.update(tail)
    assert all(r["solver"]=="RC2-Warm-SAT-Upper-Reuse" for r in binary.values())
    runs = {"INC-Bin": binary}
    repeats = {}
    for method, v in METHODS.items():
        batch = list(rows(root,v))
        if method in REPEATED:
            batch.extend(rows(root,v,"confirm_extra_snapshot.tar.gz"))
        runs[method] = index(r for r in batch if not r["repeat"])
        assert runs[method].keys() == binary.keys()
        repeats[method] = sorted((r for r in batch if r["repeat"]),
                                 key=lambda r:(r["objective"],r["name"],r["repeat"]))
    short = json.loads(checked(root,"v47_cutoff1200","complete_replay.json").read_text())
    long = json.loads(checked(root,"v49_cutoff2400","blocked_replay.json").read_text())
    extra = json.loads(checked(root,"gurobi_14gb","summary.json").read_text())
    with tarfile.open(checked(root,"v49_cutoff2400","blocked_snapshot.tar.gz")) as tar:
        methods = json.load(tar.extractfile("manifest.json"))["methods"]
    mip = {}
    for method, tag in NAMES.items():
        mip[method] = {k:[math.ceil(r["lb"]-1e-9),round(r["ub"])]
                       for k,r in index(long["measurements"][tag]).items()
                       if r.get("lb") is not None and r.get("ub") is not None}
        for k,r in index(methods[tag]["reused"]).items():
            assert r["proven"] and k not in mip[method]
            mip[method][k] = [r["cost"],r["cost"]]
    # Only fill missing intervals. Coverage always comes from the primary campaign.
    failures = index(r for r in long["failed_cases"] if r["method"] == NAMES["Gurobi-MIP"])
    supplemental = index(extra["cases"])
    assert failures.keys() == supplemental.keys() == {"infsteps180/stationA11", "cont/stationA11"}
    assert extra["ram_limit_kb"] == 14000000 and extra["timeout_seconds"] == 2400
    for k,r in supplemental.items():
        assert failures[k]["status"] == "gurobi_error" and k not in mip["Gurobi-MIP"]
        assert r["status"] == "timeout" and not r["proven"]
        mip["Gurobi-MIP"][k] = [math.ceil(r["lb"]-1e-9),round(r["ub"])]
    data = dict(runs=runs, repeats=repeats, baseline_bounds=mip,
                coverage={"1200":short["summary"],"2400":long["summary"]})
    repeated_runs(data)
    DATA.write_text(json.dumps(data,sort_keys=True,separators=(",",":"))+"\n")


def interval(data, method, key):
    if method in NAMES:
        return data["baseline_bounds"][method].get(key)
    r = data["runs"][method][key]
    return [r["lb"],r["ub"]]


def gap(bounds):
    lb,ub = bounds
    return 100*(ub-lb)/ub if ub else 0


REPEATED = ("INC-Radix3", "INC-Mod+B", "INC-Mod")
CASES = ("infsteps180/trackA12", "infsteps180/stationA11", "infsteps180/stationA12",
         "cont/trackA8", "cont/stationA8", "cont/trackA11", "cont/trackA12")
CUTOFFS = (300, 600, 1200, 2400)


def repeated_runs(data):
    """Match all four observations by method, objective, instance and repeat index."""
    runs = data["runs"]
    keys = {k for k, r in runs["INC-Mod"].items()
            if r["proven"] and not runs["INC-Bin"][k]["proven"]}
    assert keys == set(CASES)
    groups = {}
    for m in REPEATED:
        assert len(runs[m]) == 216 and runs[m].keys() == runs["INC-Mod"].keys()
        groups[m] = {k: [runs[m][k]] for k in CASES}
        for r in data["repeats"][m]:
            groups[m][r["objective"] + "/" + r["name"]].append(r)
        for key, rows in groups[m].items():
            assert rows[0]["repeat"] == 0
            rows.sort(key=lambda r: r["repeat"])
            assert [r["repeat"] for r in rows] == [0, 1, 2, 3], (m, key)
            optimum = runs["INC-Mod"][key]["ub"]
            for r in rows:
                assert r["objective"] + "/" + r["name"] == key
                assert r["solver"] == rows[0]["solver"] and r["cutoff"] == 2400
                assert r["lb"] <= optimum <= r["ub"] and r["seconds"] > 0
                assert r["proven"] == (r["lb"] == r["ub"])
    return groups


def table_rows(timings, ranges, coverage, scores):
    """Generate Table 4(b) and Appendix A from the exported rows."""
    def macro(name, rows):
        return "\\newcommand{\\" + name + "}{%\n" + "\n".join(rows) + "\n}\n"

    def grouped(lines, show_best):
        rows = []
        for objective, title in (("infsteps180", "Rounded"), ("cont", "Linear")):
            if rows:
                rows.append(r"\addlinespace[3pt]")
            rows.append(r"\multicolumn{7}{@{}l}{\emph{" + title + r" delay}} \\")
            for key, *cells in lines:
                obj, name = key.split("/")
                if obj != objective:
                    continue
                if show_best:
                    means = [float(c) for c in cells[::2] if "/" not in c]
                    if len(set(means)) > 1:
                        for i in range(0, len(cells), 2):
                            if "/" not in cells[i] and float(cells[i]) == min(means):
                                cells[i] = r"\bfseries " + cells[i]
                cells = ["{" + c + "}" if "/" in c or c == "--" else c for c in cells]
                rows.append(r"\texttt{" + name + "} & " + " & ".join(cells) + r" \\")
        return rows

    counts = []
    for m in REPEATED:
        cells = [m]
        for method, _, *values in coverage:
            if method == m:
                lo, hi = min(values), max(values)
                cells.append(str(lo) if lo == hi else f"{lo}--{hi}")
        for i, value in enumerate(scores[m]):
            column = {score[i] for score in scores.values()}
            mark = r"\bfseries " if len(column) > 1 and value == min(column) else ""
            cells.append(mark + f"{value:.2f}")
        counts.append(" & ".join(cells) + r" \\")
    return (macro("runtimeRows", grouped(timings, True))
            + macro("rangeRows", grouped(ranges, False))
            + macro("coverageRows", counts))


def tables(data, *, render_appendix=False):
    runs = data["runs"]
    def write(name,header,lines):
        with (HERE/(name+".csv")).open("w",newline="") as f:
            out = csv.writer(f,lineterminator="\n")
            out.writerow(header.split())
            out.writerows(lines)
    def solved(rows,t):
        return sum(r["proven"] and r["seconds"]<=t for r in rows)
    def par(rows):
        return statistics.mean(r["seconds"] if r["proven"] else 4800 for r in rows)
    lines = []
    for t in (1200,2400):
        for m in ("MaxSAT-Hyb","MaxSAT-DDD","INC-Bin","Gurobi-MIP","CPLEX-MIP","INC-Mod"):
            if m in NAMES:
                c = data["coverage"][str(t)][NAMES[m]]["coverage"]
                ns = [c[o] for o in OBJECTIVES]
            else:
                ns = [solved([r for r in runs[m].values() if r["objective"]==o],t) for o in OBJECTIVES]
            lines.append([t,m,*ns,sum(ns)])
    write("table2","limit method finite rounded linear total",lines)
    lines = []
    for m in ("INC-Bin",*METHODS):
        rs = list(runs[m].values())
        op = [gap((r["lb"],r["ub"])) for r in rs if not r["proven"]]
        metrics = []
        for o in OBJECTIVES[1:]:
            sub = [r for r in rs if r["objective"]==o]
            metrics.extend((solved(sub,2400),f"{par(sub):.2f}"))
        lines.append([m,solved(rs,300),solved(rs,2400),*metrics,f"{par(rs):.2f}",len(op),f"{statistics.mean(op):.2f}"])
    write("table3","method n300 n2400 rounded par_rounded linear par_linear par_all n_open mean_gap_pct",lines)
    lines = []
    groups = repeated_runs(data)
    timings, ranges = [], []
    for key in CASES:
        optimum = runs["INC-Mod"][key]["ub"]
        bounds = [key, optimum]
        for m in ("CPLEX-MIP", "Gurobi-MIP", "INC-Bin"):
            b = interval(data, m, key)
            assert b and b[0] <= optimum <= b[1], (m, key, b)
            bounds.append("Opt." if b[0] == b[1] else str(b))
        stats, limits = [key], [key]
        for m in REPEATED:
            times = [a["seconds"] for a in groups[m][key] if a["proven"]]
            if len(times) < 4:
                stats.extend((f"{len(times)}/4", "--"))
                limits.extend((f"{len(times)}/4", "--"))
                continue
            stats.extend((f"{statistics.mean(times):.1f}", f"{statistics.stdev(times):.1f}"))
            limits.extend((f"{min(times):.1f}", f"{max(times):.1f}"))
        lines.append(bounds + stats[1:])
        timings.append(stats)
        ranges.append(limits)
    write("table4", "case optimum CPLEX Gurobi Bin Radix3_mean Radix3_sd ModB_mean ModB_sd Mod_mean Mod_sd", lines)
    write("tableA1", "case Radix3_min Radix3_max ModB_min ModB_max Mod_min Mod_max", ranges)
    coverage = []
    scores = {}
    for m in REPEATED:
        fixed = [r for key, r in runs[m].items() if key not in groups[m]]
        assert len(fixed) == 209
        scores[m] = [round(par(fixed + [rows[i] for rows in groups[m].values()]), 2)
                     for i in range(4)]
        for t in CUTOFFS:
            base = solved(fixed, t)
            counts = [base + solved((rows[i] for rows in groups[m].values()), t)
                      for i in range(4)]
            coverage.append([m, t, *counts])
    write("tableA2", "method cutoff_s primary repeat1 repeat2 repeat3", coverage)
    write("tableA2_par2", "method primary repeat1 repeat2 repeat3",
          ([m, *(f"{v:.2f}" for v in scores[m])] for m in REPEATED))
    if render_appendix:
        (HERE/"appendix_tables.tex").write_text(table_rows(timings, ranges, coverage, scores))
    lines = []
    for m in OPEN_METHODS:
        a,b = (interval(data,m,"cont/stationA"+i) for i in ("11","12"))
        lines.append([m,*a,f"{gap(a):.2f}",*b,f"{gap(b):.2f}",f"{(gap(a)+gap(b))/2:.2f}"])
    write("table5","method L11 U11 gap11_pct L12 U12 gap12_pct mean_pct",lines)
    records = [dict(method=m,**r) for m,rs in runs.items() for r in [*rs.values(),*data["repeats"].get(m,[])]]
    cols = ("method objective name repeat solver cutoff seconds proven initial_lb initial_ub "
            "init rc2_checkpoints handoff_lb handoff_ub queries mode capacity clauses lb ub source")
    write("case_records",cols,([r[k] for k in cols.split()] for r in records))


if __name__ == "__main__":
    if len(sys.argv)>1:
        export(Path(sys.argv[1]))
    tables(json.loads(DATA.read_text()), render_appendix=True)
