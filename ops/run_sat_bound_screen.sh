#!/usr/bin/env bash
set -Eeuo pipefail
: "${REPO:?}" "${RUN_ID:?}" "${REFERENCE:?}" "${DIAGNOSTIC_ROOT:?}" "${MIP_ROOT:?}"
case "${SAT_BOUND_VARIANT:?}" in
    v50)
        session=reuse-order-split
        pairs=(--hard-pair cont trackA8 --hard-pair infsteps180 trackA12 --hard-pair cont stationA8
            --hard-pair infsteps180 stationA11 --hard-pair infsteps180 stationA12)
        ;;
    v51)
        session=reuse-handoff-polish
        pairs=(--hard-pair cont trackA11 --hard-pair cont trackA12 --hard-pair cont trackA8
            --hard-pair cont stationA8 --hard-pair infsteps180 trackA12)
        ;;
    *) printf 'Unknown SAT bound screen variant %s\n' "$SAT_BOUND_VARIANT" >&2; exit 78 ;;
esac
cd "$REPO"
root="$REPO/results/aglr/$RUN_ID"
mkdir -p "$root"
exec 9>"$root/campaign.lock"
flock -n 9
[[ ! -f "$root/COMPLETED" ]] || exit 0
[[ ! -f "$root/FAILED" ]] || exit 78
trap 'printf "exit=%s line=%s\n" "$?" "$LINENO" > "$root/FAILED"; exit 78' ERR
rm -f "$root/INCOMPLETE"
deadline=$(( $(date +%s) + 21600 ))
remaining() { printf '%s\n' "$(( deadline - $(date +%s) - 90 ))"; }
incomplete() { touch "$root/INCOMPLETE"; exit 75; }

source /home/tuyenkv/.cargo/env
source /home/tuyenkv/miniconda3/etc/profile.d/conda.sh
conda activate gurobi
export GUROBI_HOME=/home/tuyenkv/miniconda3/envs/gurobi
export LD_LIBRARY_PATH="$GUROBI_HOME/lib"
export GRB_LICENSE_FILE=/home/tuyenkv/gurobi.lic
export CARGO_TARGET_DIR=/home/tuyenkv/projects/maxsattrainscheduling/target

cutoff=2400
binary="$root/solver/sat_bound_search"
runner=quick_scripts/analyze/run_sat_bound_search.py
if [[ ! -f "$root/preflight.json" ]]; then
    python3 -m unittest discover -s quick_scripts/analyze -p 'test_*.py' > "$root/python-tests.log" 2>&1
    if [[ "$session" == reuse-order-split ]]; then
        cargo test --release --locked --lib order_split::tests -j 2 -- --test-threads=1 > "$root/rust-split-tests.log" 2>&1
    fi
    if [[ "$session" == reuse-handoff-polish ]]; then
        cargo test --release --locked --lib incumbent_polish::tests -j 2 -- --test-threads=1 > "$root/rust-polish-tests.log" 2>&1
    fi
    cargo test --release --locked --lib bound_search::tests -j 2 -- --test-threads=1 > "$root/rust-search-tests.log" 2>&1
    cargo test --release --locked --lib binary_objective_tests -j 2 -- --test-threads=1 > "$root/rust-objective-tests.log" 2>&1
    cargo test --release --locked --lib maxsat_ladder_sc::progress::tests -j 2 -- --test-threads=1 > "$root/rust-rc2-tests.log" 2>&1
    cargo test --release --locked --lib legacy_and_aglr_match_exhaustive_optimum_on_tiny_problem -j 2 -- --test-threads=1 > "$root/rust-legacy-tests.log" 2>&1
    cargo build --release --locked --bin sat_bound_search -j 2 > "$root/build.log" 2>&1
    mkdir -p "$root/solver"
    install "$CARGO_TARGET_DIR/release/sat_bound_search" "$binary"
    python3 quick_scripts/analyze/validate_sat_bound_search_build.py --root "$root" --reference "$REFERENCE" \
        --threshold-policy upper --rc2-warmup-seconds 60 --threshold-session "$session"
fi

run_phase() {
    local phase="$1" seconds
    shift
    seconds="$(remaining)"
    if (( seconds < cutoff + 100 )); then incomplete; fi
    taskset -c 0,1,4,5 python3 "$runner" run --reference "$REFERENCE" --diagnostic-root "$DIAGNOSTIC_ROOT" \
        --binary "$binary" --results "$phase" --build-manifest "$root/build_manifest.json" \
        --selection-archive results/sat_research/v45_long600_20261121/complete_snapshot.tar.gz \
        --cutoff-replay results/sat_research/v49_cutoff2400_20261126/blocked_replay.json \
        "${pairs[@]}" \
        --threshold-policy upper --threshold-session "$session" --rc2-warmup-seconds 60 \
        --timeout "$cutoff" --round-seconds "$seconds" "$@"
    if [[ -f "$phase/followup_stopped.json" ]]; then return; fi
    if ! python3 -c 'import json,sys; sys.exit(not json.load(open(sys.argv[1]))["complete"])' "$phase/audit.json"; then
        incomplete
    fi
}

compare() {
    python3 quick_scripts/analyze/compare_search_bounds.py --candidate "$root/hard" \
        --reference "$REFERENCE" --diagnostics "$DIAGNOSTIC_ROOT" \
        --gurobi-json cont "$MIP_ROOT/cont.json" --gurobi-json infsteps180 "$MIP_ROOT/infsteps180.json" "$@"
}

run_phase "$root/hard"
if [[ ! -f "$root/hard-evaluation.json" ]]; then
    compare --output "$root/hard-evaluation.json" --reference-pool "$root/hard-reference-pool.json"
fi
if python3 -c 'import json,sys; sys.exit(not json.load(open(sys.argv[1]))["newly_solved"])' "$root/hard/audit.json"; then
    run_phase "$root/followup" --followup "$root/hard"
    if [[ ! -f "$root/followup/followup_stopped.json" ]]; then
        compare --followup "$root/followup" --output "$root/full-evaluation.json" \
            --reference-pool "$root/full-reference-pool.json"
    fi
fi
touch "$root/COMPLETED"
