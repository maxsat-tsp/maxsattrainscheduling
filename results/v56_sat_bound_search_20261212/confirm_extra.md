---
id: cor-v56-radix3-20261214
started: 2026-12-14T10:20:59+07:00
finished: 2026-12-14T12:58:09+07:00
status: complete
configuration: INC-Radix3
commit: 4b08ee264443bbdd480d634d3a5c60178a67ec09
binary_sha256: a070597c0aa5251177bf90a3c6abd8267f79c19bf9b8913d6430fa87dd20ffec
dataset_sha256: 170814355a5ff1293d279666b0ee5d6885d6413af6c58efd40114e870c6d5d7d
archive: confirm_extra_snapshot.tar.gz
archive_sha256: 411b41e62db67af55c3dcf287ae9ec98bcdde10dfc28462d5625ba298761c6ef
---

# INC-Radix3 repeats for COR Table 4 and Appendix A

Four of the seven selected cases had only a primary v56 run. We added three runs for each of these four cases in sequence on the original Google Cloud trp instance (c4-highcpu-8, 8 vCPUs, 16 GB, Ubuntu 22.04 LTS). The other three cases already had four observations in complete_snapshot.tar.gz.

## Settings

The original executable used the close-upper threshold policy, reuse-radix3-gac-bounds session, a single SAT search thread and CPU affinity [0, 1, 4, 5]. The limit per case was 2,400 seconds, including up to 60 seconds of RC2 initialization, with 6,000,000 kB of virtual memory per process and no incumbent polishing. The solver ran without access to the known optimum.

## Elapsed time in seconds

| Objective | Instance | Optimum | Primary | Repeat 1 | Repeat 2 | Repeat 3 |
|---|---|---:|---:|---:|---:|---:|
| Rounded | stationA11 | 124 | 601.708 | 598.162 | 686.832 | 665.966 |
| Rounded | stationA12 | 136 | 919.178 | 1681.310 | 977.094 | 1091.469 |
| Linear | trackA11 | 17054 | 856.722 | 779.799 | 527.196 | 738.559 |
| Linear | trackA12 | 18515 | 485.181 | 676.316 | 519.388 | 487.202 |

## Verification

Each new launch matched its primary launch except for the repeat index. The solver returned normally in all 12 runs. Result and trace hashes matched the completion records. The campaign checker verified schedules, costs and bounds after each run. All 12 runs closed the bounds at the original optimum. UNSAT decisions rely on the solver.

The raw archive includes the driver, manifests, run log, individual results and traces. The audit summary is in confirm_extra_audit.json. The manuscript uses the full-precision elapsed times. Benchmark-wide primary comparisons retain the original runs.
