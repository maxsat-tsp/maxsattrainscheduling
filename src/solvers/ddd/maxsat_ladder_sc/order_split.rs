use crate::solvers::util::minisat_deadline::{with_core_check_limit, CoreCheckInconclusive};
use satcoder::{Bool, Lit, SatResultWithCore, SatSolverWithCore};
use std::panic::{catch_unwind, resume_unwind, AssertUnwindSafe};

pub(super) const PROBE_CONFLICTS: usize = 200_000;
pub(super) const BRANCH_CONFLICTS: usize = 1_000_000;

type Candidate<L> = ((u32, u32), Bool<L>);

#[derive(Default)]
enum Phase<L: Lit> {
    #[default]
    Probe,
    First(Bool<L>),
    Second {
        literal: Bool<L>,
        first_unsat: bool,
    },
    Fallback,
}

/// Each threshold may split once. DDD refinements remain global, while
/// the two orientations are assumptions of individual SAT calls.
pub(super) struct OrderSplit<L: Lit> {
    phase: Phase<L>,
    pair: Option<(u32, u32)>,
    events: Vec<&'static str>,
}

impl<L: Lit> Default for OrderSplit<L> {
    fn default() -> Self {
        Self {
            phase: Phase::Probe,
            pair: None,
            events: Vec::new(),
        }
    }
}

impl<L: Lit> OrderSplit<L> {
    pub(super) fn limits(&self, has_pairs: bool) -> (Option<Bool<L>>, usize) {
        match self.phase {
            Phase::Probe if has_pairs => (None, PROBE_CONFLICTS),
            Phase::First(literal) => (Some(literal), BRANCH_CONFLICTS),
            Phase::Second {
                literal,
                first_unsat,
            } => (
                Some(literal),
                if first_unsat { 0 } else { BRANCH_CONFLICTS },
            ),
            Phase::Probe | Phase::Fallback => (None, 0),
        }
    }

    pub(super) fn limit_reached(&mut self, candidate: impl FnOnce() -> Option<Candidate<L>>) {
        self.phase = match self.phase {
            Phase::Probe => {
                if let Some((pair, literal)) = candidate() {
                    self.pair = Some(pair);
                    self.events.push("probe-unknown");
                    Phase::First(literal)
                } else {
                    Phase::Fallback
                }
            }
            Phase::First(literal) => {
                self.events.push("first-unknown");
                Phase::Second {
                    literal: !literal,
                    first_unsat: false,
                }
            }
            Phase::Second { .. } => {
                self.events.push("second-unknown");
                Phase::Fallback
            }
            Phase::Fallback => unreachable!("fallback has no local conflict limit"),
        };
    }

    /// Classify a refutation. If the core includes the order, the result
    /// concerns that branch only. Two complementary refutations close it.
    pub(super) fn refuted(&mut self, assumption: Bool<L>, core: &[L]) -> Refutation {
        if !core.iter().any(|&literal| Bool::Lit(literal) == assumption) {
            self.events.push("core-global");
            return Refutation::Global;
        }
        self.phase = match self.phase {
            Phase::First(literal) => {
                self.events.push("first-unsat");
                Phase::Second {
                    literal: !literal,
                    first_unsat: true,
                }
            }
            Phase::Second {
                first_unsat: true, ..
            } => {
                self.events.push("second-unsat");
                return Refutation::Both;
            }
            Phase::Second {
                first_unsat: false, ..
            } => {
                self.events.push("second-unsat");
                Phase::Fallback
            }
            Phase::Probe | Phase::Fallback => unreachable!("no active order assumption"),
        };
        Refutation::BranchOnly
    }

    pub(super) fn evidence(&self) -> serde_json::Value {
        serde_json::json!({"pair": self.pair, "events": self.events})
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Refutation {
    BranchOnly,
    Global,
    Both,
}

/// Handle only the native conflict-limit signal. The instance-wide watchdog
/// and unexpected failures still propagate to the outer search.
pub(super) fn limited_solve<'a, L: Lit + 'a>(
    solver: &'a mut impl SatSolverWithCore<Lit = L>,
    assumptions: impl IntoIterator<Item = Bool<L>>,
    limit: usize,
) -> Option<SatResultWithCore<'a, L>> {
    match catch_unwind(AssertUnwindSafe(move || {
        with_core_check_limit(limit, move || solver.solve_with_assumptions(assumptions))
    })) {
        Ok(result) => Some(result),
        Err(payload) if payload.is::<CoreCheckInconclusive>() => None,
        Err(payload) => resume_unwind(payload),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use satcoder::{solvers::minisat::Solver, SatInstance};

    #[test]
    fn two_complementary_refutations_are_needed() {
        let mut solver = Solver::new();
        let Bool::Lit(order) = solver.new_var() else {
            panic!("expected variable")
        };
        let mut split = OrderSplit::default();
        assert_eq!(split.limits(false), (None, 0));
        assert_eq!(split.limits(true), (None, PROBE_CONFLICTS));
        split.limit_reached(|| Some(((1, 3), Bool::Lit(order))));
        assert_eq!(
            split.limits(true),
            (Some(Bool::Lit(order)), BRANCH_CONFLICTS)
        );
        assert_eq!(
            split.refuted(Bool::Lit(order), &[order]),
            Refutation::BranchOnly
        );
        assert_eq!(split.limits(true), (Some(Bool::Lit(!order)), 0));
        assert_eq!(
            split.refuted(Bool::Lit(!order), &[!order]),
            Refutation::Both
        );
        assert_eq!(
            split.evidence()["events"],
            serde_json::json!(["probe-unknown", "first-unsat", "second-unsat"])
        );
    }

    #[test]
    fn unknown_and_single_refutation_leave_global_search_open() {
        let mut solver = Solver::new();
        let Bool::Lit(order) = solver.new_var() else {
            panic!("expected variable")
        };
        let mut split = OrderSplit::default();
        split.limit_reached(|| Some(((1, 3), Bool::Lit(order))));
        split.limit_reached(|| unreachable!());
        assert_eq!(
            split.refuted(Bool::Lit(!order), &[!order]),
            Refutation::BranchOnly
        );
        assert_eq!(split.limits(true), (None, 0));
        let mut split = OrderSplit::default();
        split.limit_reached(|| Some(((1, 3), Bool::Lit(order))));
        assert_eq!(split.refuted(Bool::Lit(order), &[]), Refutation::Global);
    }

    #[test]
    fn native_conflict_limit_preserves_the_model_and_reports_unknown() {
        let mut solver = crate::solvers::util::minisat_deadline::Solver::new(5.0);
        let pigeons: Vec<Vec<_>> = (0..5)
            .map(|_| (0..4).map(|_| solver.new_var()).collect())
            .collect();
        for choices in &pigeons {
            solver.add_clause(choices.iter().copied());
        }
        for hole in 0..4 {
            for a in 0..pigeons.len() {
                for b in a + 1..pigeons.len() {
                    solver.add_clause([!pigeons[a][hole], !pigeons[b][hole]]);
                }
            }
        }
        assert!(limited_solve(&mut solver, [], 1).is_none());
        assert!(matches!(
            solver.solve_with_assumptions([]),
            SatResultWithCore::Unsat(_)
        ));
    }
}
