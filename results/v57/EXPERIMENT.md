---
id: COR-B-261218-001
machine: trp
start_utc: 2026-12-18T05:03:17Z
protocol: v57
sample_batch: COR-Norway-B01
---

# COR supplementary experiments

The existing 216-case comparison stays fixed. The two experiments answer separate questions and share no timed observations.

## Whole-process peak memory

Use the archived v55, v55a and v56 Linux executables on all six linear cases open for INC-Bin. Rotate method order across cases. Record one run per configuration and case, including timeouts. GNU time wraps each executable directly. Its maximum resident set size in KiB divided by 1024 gives MiB for the whole process including initialization. Report the median and range by method and retain case-level values. This measures the cost of running each solver, including clauses learned during search.

## Paired objective encodings

The sample consists of every primary v55a case reaching SAT threshold search. Extract only the initialization record and the remaining budget at the first query from the authenticated archive. Each new solver process receives this same state for a given case. Charge the archived initialization time to both runs. Execute the two arms in alternating order. Both subtract the input-only offset, disable pair propagation, use CloseUpper and retain one SAT model. The rules coincide even when subsequent thresholds diverge. The binary control differs from INC-Bin in Table 3. Report solved counts and PAR-2 by objective, wall time to proof on jointly solved cases and final gaps on unresolved cases. Include all four rounded and twelve linear cases. The two groups use exact unary and two-digit modulo respectively.

## Common settings

Google Cloud c4-highcpu-8, 8 vCPUs, 16 GB, Ubuntu 22.04 LTS. CPU affinity 0,1,4,5. One search thread. Virtual address space limit 6,000,000 KiB. The 2,400 s deadline includes up to 60 s for RC2. One job runs at a time. A separate 45 s watchdog guards process shutdown. No reference cost is passed to the solver. The checker validates records after each run. Short smoke tests use separate temporary files and do not enter the sample.
