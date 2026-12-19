# Exact Train Rescheduling via Incremental SAT Threshold Search

This repository provides the Rust solver implementation, benchmark instances, and audited experimental results for the paper:

> **Exact Train Rescheduling via Incremental SAT Threshold Search**
> Tuyen Van Kieu, Vinh Quang Do, and Khanh Van To

The codebase implements **INC-Mod** (adaptive exact unary and two-digit incremental modulo totalizers inside a persistent SAT--DDD threshold-search loop), optional threshold-based bound propagation (**INC-Mod+B**), three-digit mixed-radix (**INC-Radix3**), coarse unary (**INC-Coarse**), binary-adder (**INC-Bin**), MaxSAT--DDD baselines (**MaxSAT-DDD**, **MaxSAT-Hyb**), and big-$M$ MIP baselines.

## Repository structure

```text
.
├── Cargo.toml                  # Rust workspace manifest
├── Cargo.lock                  # Locked dependency revisions (minisat-rs 2639613)
├── src/                        # Solver source code (DDD, totalizers, threshold search, replay binary)
├── crates/                     # Supporting workspace crates (heuristic, heuristic_gui)
├── external_patches/           # Compatibility patch for salvers
├── instances/                  # 72 Norwegian single-track benchmark instances
│   ├── original/               # 24 original instances (orig: A1–A12, B1–B12)
│   ├── addtracktime/           # 24 increased track running time instances (track)
│   └── addstationtime/         # 24 increased track and station dwell time instances (station)
└── results/                    # Audited C&OR benchmark results, tables, scripts, and validation checks
    ├── REPRODUCE.md            # Detailed data provenance and reproduction instructions
    ├── SHA256SUMS              # Checksums for all archived result files
    ├── cor_results.json        # Audited 216-case benchmark archive export
    ├── case_records.csv        # Case-level primary and repeated SAT records (1,152 rows)
    ├── table2.csv ... table5.csv, tableA1.csv, tableA2.csv, tableA2_par2.csv
    ├── supplementary.csv, supplementary_stats.json, rss.csv, peak_memory.csv
    ├── cor_data.py, supplementary.py, plot_cor_figures.py
    ├── v56_sat_bound_search_20261212/   # 12 additional INC-Radix3 confirmation runs
    ├── v57/                             # 32 paired encoding + 18 Peak RSS runs and patch
    └── validation/                      # Independent record, witness, and campaign checkers
```

> **Self-contained audited results:** This repository provides the Rust solver source, all 72 benchmark instances, audited JSON/CSV tables, paired encoding and peak-memory archives (`results/v57`), additional confirmation runs (`results/v56_sat_bound_search_20261212`), and validation scripts. Full per-case raw campaign tarballs from pre-publication snapshot `0b65aa2b` are archived by the authors and available upon request.

## Verifying the audited results (no solver required)

Requires Python 3.9+ (with `numpy` and `matplotlib` + TeX Live only if regenerating PDF figures):

```bash
cd results
shasum -a 256 -c SHA256SUMS
python3 -B cor_data.py
python3 -B supplementary.py
```

To regenerate the grayscale vector figures (`fig_survival.pdf`, `fig_convergence.pdf`, `fig_open_bounds.pdf`):

```bash
cd results
MPLBACKEND=Agg python3 -B plot_cor_figures.py
```

See [`results/REPRODUCE.md`](results/REPRODUCE.md) for full details on experimental settings, MIP configurations, paired encoding controls, Peak RSS measurements, and witness verification.

## Building the Rust solver

### Prerequisites

- Linux (Ubuntu 22.04 LTS used in experiments) or macOS with a C/C++ toolchain
- Rust toolchain (`rustc` 1.83+ / Cargo)
- Gurobi Optimizer 12.0+ (required by the `grb` dependency when compiling the full workspace)

### External dependencies

Clone the sibling solver dependencies next to this repository:

```bash
git clone https://github.com/luteberget/salvers.git ../salvers
git clone https://github.com/luteberget/ipamir-rs.git ../ipamir-rs
cd ../salvers
git checkout ac2b30c2570361e1a6a5d63a7ed715505f0bb201
git apply ../maxsattrainscheduling/external_patches/salvers-rustsat-compat.patch
```

### Build and test

```bash
cargo build --release --locked
cargo test --locked --lib -- greedy::tests unary_gac::tests bound_search::tests --test-threads=1
```

## Key audited results (216 test cases, 2,400 s, 6 GB)

| Solver | Finite-step (/72) | Rounded (/72) | Linear (/72) | Total (/216) | Open mean gap (%) |
|---|---:|---:|---:|---:|---:|
| `MaxSAT-Hyb` | 72 | 68 | 62 | 202 | 68.06 |
| `MaxSAT-DDD` | 72 | 68 | 63 | 203 | 69.67 |
| `INC-Bin` | 72 | 69 | 66 | 207 | 73.09 |
| `Gurobi-MIP` | 72 | 68 | 68 | 208 | 24.98 |
| `CPLEX-MIP` | 72 | 69 | 68 | 209 | 21.65 |
| **`INC-Mod`** | **72** | **72** | **70** | **214** | **3.56** |

Under the paired encoding comparison (`results/v57`, identical RC2 handoff state, residual offset, and threshold rule), exact totalizers solve **4/4** rounded cases (vs. **0/4** binary) and **10/12** linear cases (vs. **6/12** binary).

## Benchmark dataset

The 72 single-track railway instances in `instances/` originate from Croella et al. (2024):

- Croella, A. L., Luteberget, B., Mannino, C., & Ventura, P. (2024). *A MaxSAT approach for solving a new Dynamic Discretization Discovery model for train rescheduling problems*. Computers & Operations Research, 167, 106679.
