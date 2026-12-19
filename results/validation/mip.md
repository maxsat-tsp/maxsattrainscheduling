# Benchmark mapping and MIP comparisons

## Input files

Use the 72 supplied TXT files at revision `0b65aa2b`. The three directories `instances/original`, `instances/addtracktime` and `instances/addstationtime` correspond to orig, track and station. The order of trains and the rosters come directly from each file. In both modified directories, A8 has 27 trains instead of 28 (TrainId 9 absent), A11 has 29 instead of 30 (10 absent) and B10 has 7 instead of 8 (20 absent).

The TXT reader turns each row into a station wait followed by a track traversal. BaseTime is the earliest track entry. WaitTime and RunTime are the respective minimum durations. Only visits using the same track identifier compete for capacity. Under the parser option `FinalStationArrival`, the scored event is entry to the last track. Its target is AimedDepartureTime on the final row of that train. There is no second charge at the terminal station. Adding the last RunTime to both the entry time and its target gives the same delay if the train exits immediately after that traversal.

The SHA-256 digest over the 72 input names and file hashes is `170814355a5ff1293d279666b0ee5d6885d6413af6c58efd40114e870c6d5d7d`. It matches the joint manifests of v47 and v49 and the hard and followup manifests of v45_long600, v54b, v55, v55a and v56. This comparison covers the campaign manifests. Earlier inherited results are identified by the reuse records below.

## What the archives establish

The campaigns used CPLEX 22.2.0.0 and Gurobi 12.0.3 with four MIP threads. See [the verification output](campaign_checks.txt) for full binary hashes. Each extension inherited the same 208 proofs per solver. The eight outstanding cases per solver were trackA11, trackA12, stationA11 and stationA12 under rounded and linear costs.

| Records | CPLEX-MIP | Gurobi-MIP |
|---|---|---|
| Inherited proofs listed under methods in both manifests | 205 at 120 s, 3 at 300 s | 206 at 120 s, 1 at 300 s, 1 at 600 s |
| v47 at 1,200 s, 6,000,000 KiB | LP exporter 71d0f2bb, 8 LP files | ddd 6a65291d, bigm_lazy, 8 cases across the interrupted and completed snapshots |
| v49 at 2,400 s, 6,000,000 KiB | Same exporter, 8 LP files, 1 additional proof | Same binary and mode, 6 timeouts and 2 errors |
| stationA11 diagnostics at 2,400 s | No replacement | ddd e28cffeb, bigm_lazy, 6,000,000 and 14,000,000 KiB. Only the latter supplies supplementary bounds in Tables 4 and 5. |

For v47 use `v47_cutoff1200_recovery_20261125` and its interrupted and completed snapshot archives. For v49 use `v49_cutoff2400_20261126/blocked_snapshot.tar.gz`. Within the archives, inspect `manifest.json` and the per-case folders under `cases/BigM-CPLEX` and `cases/BigM-Gurobi`. The 14 GB summary is in `gurobi_14gb_sanity_20261212/summary.json`. See [REPRODUCE.md](../REPRODUCE.md) for the different CPU affinities and treatment of errors.

CPLEX read the disjunctions from model.lp. In both extensions their coefficients were 166645 for trackA11, 176302 for trackA12, 185827 for stationA11 and 195784 for stationA12, for both objectives. The v49 CPLEX log for linear stationA11 records integrality and feasibility tolerances of 1e-9, numerical emphasis enabled and zero relative and absolute MIP gaps.

Gurobi used lazy conflict generation. The reference source at `0b65aa2b` in `src/solvers/milp/bigm.rs` uses 43200 for M, with Cuts and Heuristics set to zero. The logs identify the executable and mode but do not independently establish all three settings for each historical binary. In particular, the v49 runner revision is not a build identifier for the reused binary. The following check addresses the size of M for the reference formulation.

## Sufficient coefficient on this benchmark

For linear and rounded delay, take U from a checked INC-Mod schedule. Let bᵢ be train i's minimum cost in isolation. Exclude i, then greedily match disjoint pairs of the remaining trains using the nonnegative extra costs in Section 4.3. Let D₋ᵢ be their combined extra cost. In any schedule of cost at most U, train i can use at most U − Σⱼ≠ᵢ bⱼ − D₋ᵢ units of cost. Multiply this by 1 or 180 seconds and add the final track target to bound its entry time. Propagate this upper bound backwards along the route.

A train can leave each track after its minimum duration and wait at the following station without changing any track entry or cost. Stations have no capacity constraint. This operation only shortens track occupancy. For each orientation, subtract the other train's earliest entry from the resulting latest exit. The maximum sufficient coefficient over 72 files was 42297 seconds for linear and 43191 for rounded delay. Thus 43200 preserves an optimum under these assumptions, including on the two open cases.

For finite-step delay the cost saturates. Each of the 72 saved INC-Mod schedules attains its recorded lower bound. The largest required separation in those schedules was 40208 seconds and the largest delay was 22531 seconds. A coefficient of 43200 therefore accommodates those witnesses and the three delay indicators. The check uses the reported optimality bounds. It does not independently certify UNSAT or establish a universal coefficient for other inputs.
