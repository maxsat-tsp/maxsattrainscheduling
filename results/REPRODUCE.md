# Exact Train Rescheduling via Incremental SAT Threshold Search

## Research data and analysis scripts, v58

This dataset accompanies the public repository [maxsattrainscheduling](https://github.com/maxsat-tsp/maxsattrainscheduling), which distributes the Rust solver source, the 72 benchmark instances, and these audited results. It includes 12 additional INC-Radix3 runs in the `v56_sat_bound_search_20261212` folder and 50 records in `v57`, comprising 32 paired runs and 18 whole-process memory measurements. The complete manuscript and publisher template are distributed separately from the research data.

## Rebuild the numerical results

From a fresh extraction, use Python 3.9 or later with assertions enabled. The checksum list covers the distributed files before regeneration.

```sh
shasum -a 256 -c SHA256SUMS
python3 -B cor_data.py
python3 -B supplementary.py
```

The first script reads cor_results.json and regenerates case_records.csv, the table CSV files and appendix rows. Repeat 0 denotes the primary observation. The second script reads supplementary.csv and cor_results.json and regenerates the paired and memory statistics. For Figures 2 to 4 use `MPLBACKEND=Agg python3 -B plot_cor_figures.py` with Matplotlib, NumPy and TeX Live installed.

To reconstruct `cor_results.json` from the full raw campaign archives (retained by the authors upon request, pre-publication snapshot `0b65aa2b`), run `python3 -B cor_data.py /path/to/raw/results/sat_research` while keeping the supplied `v56_sat_bound_search_20261212` folder next to the script. The instructions below describe how to verify the paired experiment against the original logs. The validation scripts take the paths specified in their source files.

## Experimental setup

[Benchmark mapping and MIP comparisons](validation/mip.md) identifies the penalized event, exclusive resources, differences in train rosters, input hashes, inherited proofs, executable identifiers and the check of the disjunction coefficients.

The 24 base instances (A1–A12 and B1–B12) each have three variants. The original times are labelled `orig`, longer running times `track`, and longer running and station dwell times `station`. Each of the resulting 72 instances has three delay objectives.

- Google Cloud `c4-highcpu-8` instances provided 8 vCPUs and 16 GB of memory each. The guest ran Ubuntu 22.04 LTS (22.04.5) on an Intel Xeon Platinum 8581C at 2.30 GHz with four physical cores. The standard limits were 2,400 seconds of wall time per case and 6 GB of virtual memory per process.
- CPLEX-MIP (IBM ILOG CPLEX 22.2.0.0) and Gurobi-MIP (Gurobi Optimizer 12.0.3) each solved the continuous-time big-M formulation with four threads. The two MaxSAT baselines were MaxSAT-DDD and MaxSAT-Hyb.
- The incremental SAT implementations use Rust and MiniSat. The time budget covers initialization, including up to 60 seconds for RC2 and its background heuristic, and a single SAT search thread. INC-Bin uses binary subtraction, INC-Coarse uses coarse unary buckets, INC-Radix3 uses three mixed-radix digits, and INC-Mod and INC-Mod+B use adaptive unary/modulo encoding. The campaign table below specifies the threshold rules and bound propagation settings.
- MIP and MaxSAT limits increased from 120 to 2,400 seconds. Verified optima were carried forward and only unresolved cases were rerun. INC-Bin retained 206 proofs from its 600-second campaign. The ten remaining cases used the 2,400-second extension. Both campaigns reused a SAT model within each run and probed U−1. Each of the four other SAT configurations had a complete 2,400-second run. The external watchdog stopped one MaxSAT-Hyb and five MaxSAT-DDD runs about 20 seconds after the 2,400-second limit. All six count as unsolved.
- A separate Python checker verified saved SAT schedules, integer costs and bound updates. UNSAT decisions rely on MiniSat without external DRAT/LRAT certificates. CPLEX-MIP schedules were checked separately in the 2,400-second extension. For MaxSAT and Gurobi-MIP timeouts without verified schedules the reported incumbents come from the logs.

Wall time measures the number of proofs a solver can complete by a deadline under its assigned resources. The v49 campaign lists CPU affinity 0–7 for the baseline jobs and 0,1,4,5 for the SAT jobs. Affinity specifies which CPUs a process may use. MIP used four solver threads. The archive lacks comparable CPU-time measurements across all nine methods.

The authors used ChatGPT to check grammar and LaTeX syntax.

### Gurobi bounds on stationA11

The two primary Gurobi-MIP runs on rounded and linear stationA11 returned errors at 6 GB. Neither recorded a numeric error code. Both count as unsolved in Table 2. In the separate 6 GB diagnostic runs, only the rounded case recorded error 10001 (out of memory). The linear case timed out with bounds [17,692, 23,468].

Tables 4 and 5 use the same supplementary 14 GB series for both intervals, [107, 133] for rounded delay and [17,282, 23,468] for linear delay. Figure 4 uses the latter. Both runs timed out. The 14 GB runs used the diagnostic executable and CPU affinity 0,1,4,5. The primary runs used the original executable and affinity 0–7. Both used four MIP threads. These runs provide supplementary bounds and do not isolate the effect of memory.

The original records are in `v49_cutoff2400_20261126/blocked_replay.json` under `failed_cases` and `gurobi_diagnostics`. Compare `manifest.json` and `diagnostics/manifest.json` in that campaign's `blocked_snapshot.tar.gz` with `gurobi_14gb_sanity_20261212/summary.json`.


### Audit from the raw campaign snapshot

With a copy of the archived pre-publication campaign snapshot (`0b65aa2b`, containing `results/sat_research` with the original v55a snapshot and `quick_scripts/analyze`), the following commands verify the v57 replay pipeline without launching a solver. They require Python 3.9 or later on a Unix system and the repository's Python dependencies. Set `PKG` to the absolute path of the `results` directory (or extracted research-data archive) and run these commands from the archived snapshot root.

```sh
git apply --check "$PKG/v57/v57.patch"
git apply "$PKG/v57/v57.patch"
R=results/sat_research/v57_cor_20261218
mkdir -p "$R"
tar -xzf "$PKG/v57/measurements.tar.gz" -C "$R"
python3 -B quick_scripts/analyze/cor_v57_prepare.py
cmp "$PKG/v57/sources.json" "$R/sources.json"
export_dir=$(mktemp -d)
cp "$PKG/cor_results.json" "$export_dir/"
python3 -B quick_scripts/analyze/cor_v57_report.py "$export_dir"
cmp "$PKG/supplementary.csv" "$export_dir/supplementary.csv"
```

The extractor verifies the v55a archive hash and checks schedules and bound transitions before retaining only initialization information. No final objective or future query answers enter the replay input. The audit checks case-level hashes, measured usage, output traces, objective values, bounds and solver settings. UNSAT answers rely on MiniSat. The raw package contains solver records, command lines and per-process resource observations. It excludes binaries and console output. The original memory driver and checker are preserved under `v57/launch`. The replay patch adds support for CloseUpper with binary subtraction of residual costs.

