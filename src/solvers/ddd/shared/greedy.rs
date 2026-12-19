//! Greedy feasible schedule for warm-start UB.
//!
//! Used by MaxSAT solvers ([`crate::solvers::ddd::maxsat_ladder`],
//! [`crate::solvers::ddd::maxsat_ladder_sc`]) to seed `best_heur` so that
//! timeout cases can still report a finite `ub` / valid GAP even when the
//! Gurobi-based heuristic thread is unavailable (license expired) or
//! slow to return.

use crate::problem::{Problem, Train};
use std::collections::HashMap;

fn propagate_est_forward(
    est: &mut [i32],
    travel: &[i32],
    trains: &[Train],
    train_offset: &[usize],
) {
    for (t_idx, train) in trains.iter().enumerate() {
        for v_idx in 1..train.visits.len() {
            let prev = train_offset[t_idx] + v_idx - 1;
            let cur = train_offset[t_idx] + v_idx;
            let bound = est[prev].saturating_add(travel[prev]);
            if est[cur] < bound {
                est[cur] = bound;
            }
        }
    }
}

/// Greedy feasible schedule for warm-start UB.
///
/// Returns per-train `[t_v0, t_v1, ..., t_last, t_last + travel_last]` as
/// expected by [`crate::problem::Problem::verify_solution`] /
/// [`crate::problem::Problem::cost`]: each train has `n_visits + 1`
/// entries (one per visit start + one final completion time).
///
/// The sweep uses minimum traversal times. A train can occupy a resource
/// longer while waiting for its next visit, so validate actual exit times
/// before returning the candidate. All callers also verify the final schedule.
pub fn greedy_schedule(problem: &Problem) -> Vec<Vec<i32>> {
    let candidate = greedy_candidate(problem);
    if respects_occupations(problem, &candidate) {
        return candidate;
    }

    // With fixed routes and release dates only, whole trains can always
    // run serially. Preserve the input order and allow exact handoffs.
    let mut free = 0;
    problem
        .trains
        .iter()
        .map(|train| {
            let mut times = Vec::with_capacity(train.visits.len() + 1);
            for visit in &train.visits {
                let start = free.max(visit.earliest);
                times.push(start);
                free = start.saturating_add(visit.travel_time);
            }
            times.push(free);
            times
        })
        .collect()
}

fn respects_occupations(problem: &Problem, schedule: &[Vec<i32>]) -> bool {
    let mut conflicts: HashMap<usize, Vec<usize>> = HashMap::new();
    for &(a, b) in &problem.conflicts {
        conflicts.entry(a).or_default().push(b);
        if a != b {
            conflicts.entry(b).or_default().push(a);
        }
    }
    let mut intervals = Vec::new();
    for (train, times) in problem.trains.iter().zip(schedule) {
        for (v, t) in train.visits.iter().zip(times.windows(2)) {
            if conflicts.contains_key(&v.resource_id) {
                intervals.push((t[0], t[1], v.resource_id));
            }
        }
    }
    // At equal entry times, an instantaneous visit can go first.
    intervals.sort_unstable();
    let mut last_exit = HashMap::<usize, i32>::new();
    for (start, end, resource) in intervals {
        if conflicts[&resource]
            .iter()
            .any(|r| last_exit.get(r).is_some_and(|&t| t > start))
        {
            return false;
        }
        let prev = last_exit.entry(resource).or_insert(end);
        *prev = (*prev).max(end);
    }
    true
}

fn greedy_candidate(problem: &Problem) -> Vec<Vec<i32>> {
    let n_trains = problem.trains.len();
    let mut train_offset: Vec<usize> = Vec::with_capacity(n_trains + 1);
    train_offset.push(0);
    for t in &problem.trains {
        train_offset.push(train_offset.last().unwrap() + t.visits.len());
    }
    let n = train_offset[n_trains];

    let mut resource: Vec<usize> = Vec::with_capacity(n);
    let mut travel: Vec<i32> = Vec::with_capacity(n);
    let mut est: Vec<i32> = Vec::with_capacity(n);
    for train in &problem.trains {
        for visit in &train.visits {
            resource.push(visit.resource_id);
            travel.push(visit.travel_time);
            est.push(visit.earliest);
        }
    }
    propagate_est_forward(&mut est, &travel, &problem.trains, &train_offset);

    let mut train_visit: Vec<(usize, usize)> = Vec::with_capacity(n);
    for (t_idx, train) in problem.trains.iter().enumerate() {
        for v_idx in 0..train.visits.len() {
            train_visit.push((t_idx, v_idx));
        }
    }

    let mut conflicts_of: HashMap<usize, Vec<usize>> = HashMap::new();
    for &(a, b) in &problem.conflicts {
        conflicts_of.entry(a).or_default().push(b);
        if a != b {
            conflicts_of.entry(b).or_default().push(a);
        }
    }

    let mut order: Vec<usize> = (0..n).collect();
    order.sort_by_key(|&v| (est[v], v));

    let mut t_greedy: Vec<i32> = vec![0; n];
    let mut last_finish: HashMap<usize, i32> = HashMap::new();

    for &v in &order {
        let r = resource[v];
        let (t_idx, v_idx) = train_visit[v];

        let chain_lb = if v_idx > 0 {
            let prev = train_offset[t_idx] + v_idx - 1;
            t_greedy[prev].saturating_add(travel[prev])
        } else {
            0
        };

        let resource_lb = conflicts_of
            .get(&r)
            .map(|rs| {
                rs.iter()
                    .map(|r2| last_finish.get(r2).copied().unwrap_or(0))
                    .max()
                    .unwrap_or(0)
            })
            .unwrap_or(0);

        let t_v = est[v].max(resource_lb).max(chain_lb);
        t_greedy[v] = t_v;
        let finish = t_v.saturating_add(travel[v]);

        if let Some(rs) = conflicts_of.get(&r) {
            for &r2 in rs {
                let cur = last_finish.entry(r2).or_insert(0);
                if finish > *cur {
                    *cur = finish;
                }
            }
        } else {
            let cur = last_finish.entry(r).or_insert(0);
            if finish > *cur {
                *cur = finish;
            }
        }
    }

    // Scatter linear `t_greedy` back into per-train `[t_v0, t_v1, ...,
    // t_last, t_last + travel_last]` shape.
    problem
        .trains
        .iter()
        .enumerate()
        .map(|(t_idx, train)| {
            let n_visits = train.visits.len();
            let mut times: Vec<i32> = Vec::with_capacity(n_visits + 1);
            for v_idx in 0..n_visits {
                times.push(t_greedy[train_offset[t_idx] + v_idx]);
            }
            if n_visits > 0 {
                let last = train_offset[t_idx] + n_visits - 1;
                times.push(t_greedy[last].saturating_add(travel[last]));
            } else {
                times.push(0);
            }
            times
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::problem::{DelayCostType, DelayMeasurementType, Visit};

    #[test]
    fn wait_until_successor_requires_serial_fallback() {
        let train = |entry, next| Train {
            visits: vec![
                Visit {
                    resource_id: 1,
                    earliest: entry,
                    travel_time: 1,
                    aimed: None,
                },
                Visit {
                    resource_id: 0,
                    earliest: next,
                    travel_time: 0,
                    aimed: Some(next),
                },
            ],
        };
        let p = Problem {
            name: "waiting".into(),
            trains: vec![train(0, 10), train(2, 3)],
            conflicts: vec![(1, 1)],
        };
        assert!(!respects_occupations(&p, &greedy_candidate(&p)));
        let times = greedy_schedule(&p);
        assert_eq!(times, vec![vec![0, 10, 10], vec![10, 11, 11]]);
        assert_eq!(
            p.verify_solution(&times, DelayCostType::Continuous),
            Some(8)
        );
        let (_, initial) =
            crate::solvers::ddd::bound_search::initial_bounds(&p, DelayCostType::Continuous)
                .unwrap();
        assert_eq!(initial, times);
    }

    #[test]
    fn benchmark_preserves_greedy_schedules() {
        for family in ["original", "addtracktime", "addstationtime"] {
            for line in ['A', 'B'] {
                for i in 1..=12 {
                    let path = format!(
                        "{}/instances/{family}/Instance{line}{i}.txt",
                        env!("CARGO_MANIFEST_DIR")
                    );
                    let (named, _) = crate::parser::read_txt_file(
                        &path,
                        DelayMeasurementType::FinalStationArrival,
                        false,
                        None,
                        |_| {},
                    );
                    let p = &named.problem;
                    let times = greedy_schedule(p);
                    assert_eq!(times, greedy_candidate(p), "{path}");
                    assert!(
                        p.verify_solution(&times, DelayCostType::Continuous)
                            .is_some(),
                        "{path}"
                    );
                }
            }
        }
    }
}
