use super::{
    bound_search::{QueryRecord, SearchInterval, ThresholdPolicy},
    maxsat_ladder_sc::{solve_threshold_session, MaxSatDddLadderScSettings, UnaryGacMode},
    shared::pair_budget::PairBudget,
};
use crate::{
    problem::{DelayCostType, Problem},
    solvers::{
        util::{cadical_deadline::DeadlineReached, counting_solver, minisat_deadline},
        SolverError,
    },
};
use serde::Serialize;
use serde_json::{Map, Value};
use std::{cell::RefCell, time::Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ThresholdSession {
    Restart,
    RestartAssumptions,
    Reuse,
    ReuseOffset,
    ReuseOffsetTree,
    ReuseSeed,
    ReusePairBudget,
    ReuseOrderSplit,
    ReuseHandoffPolish,
    ReuseUnaryGac,
    ReuseUnaryGacBounds,
    ReuseModuloGac,
    ReuseModuloGacBounds,
    ReuseRadix3GacBounds,
}

impl ThresholdSession {
    pub fn parse(text: &str) -> Result<Self, String> {
        match text {
            "restart" => Ok(Self::Restart),
            "restart-assumptions" => Ok(Self::RestartAssumptions),
            "reuse" => Ok(Self::Reuse),
            "reuse-offset" => Ok(Self::ReuseOffset),
            "reuse-offset-tree" => Ok(Self::ReuseOffsetTree),
            "reuse-seed" => Ok(Self::ReuseSeed),
            "reuse-pair-budget" => Ok(Self::ReusePairBudget),
            "reuse-order-split" => Ok(Self::ReuseOrderSplit),
            "reuse-handoff-polish" => Ok(Self::ReuseHandoffPolish),
            "reuse-unary-gac" => Ok(Self::ReuseUnaryGac),
            "reuse-unary-gac-bounds" => Ok(Self::ReuseUnaryGacBounds),
            "reuse-modulo-gac" => Ok(Self::ReuseModuloGac),
            "reuse-modulo-gac-bounds" => Ok(Self::ReuseModuloGacBounds),
            "reuse-radix3-gac-bounds" => Ok(Self::ReuseRadix3GacBounds),
            _ => Err("unsupported threshold session".into()),
        }
    }

    pub(super) fn supports_policy(self, policy: ThresholdPolicy) -> bool {
        matches!(
            self,
            Self::Restart
                | Self::Reuse
                | Self::ReuseUnaryGac
                | Self::ReuseUnaryGacBounds
                | Self::ReuseModuloGac
                | Self::ReuseModuloGacBounds
                | Self::ReuseRadix3GacBounds
        ) || policy == ThresholdPolicy::Upper
            || (matches!(self, Self::ReuseOrderSplit | Self::ReuseOffset) && policy == ThresholdPolicy::CloseUpper)
    }

    pub(super) fn solver_name(self, warmup: bool, policy: ThresholdPolicy) -> &'static str {
        if self == Self::Reuse {
            match (policy, warmup) {
                (ThresholdPolicy::Bisect, false) => return "SAT-Bisect-Reuse",
                (ThresholdPolicy::Bisect, true) => return "RC2-Warm-SAT-Bisect-Reuse",
                (ThresholdPolicy::CloseUpper, false) => return "SAT-CloseUpper-Reuse",
                (ThresholdPolicy::CloseUpper, true) => return "RC2-Warm-SAT-CloseUpper-Reuse",
                (ThresholdPolicy::Upper, _) => {}
            }
        }
        if self == Self::ReuseUnaryGac {
            return match (policy, warmup) {
                (ThresholdPolicy::Bisect, false) => "SAT-Bisect-ReuseUnaryGac",
                (ThresholdPolicy::Bisect, true) => "RC2-Warm-SAT-Bisect-ReuseUnaryGac",
                (ThresholdPolicy::CloseUpper, false) => "SAT-CloseUpper-ReuseUnaryGac",
                (ThresholdPolicy::CloseUpper, true) => "RC2-Warm-SAT-CloseUpper-ReuseUnaryGac",
                (ThresholdPolicy::Upper, false) => "SAT-Upper-ReuseUnaryGac",
                (ThresholdPolicy::Upper, true) => "RC2-Warm-SAT-Upper-ReuseUnaryGac",
            };
        }
        if self == Self::ReuseUnaryGacBounds {
            return match (policy, warmup) {
                (ThresholdPolicy::Bisect, false) => "SAT-Bisect-ReuseUnaryGacBounds",
                (ThresholdPolicy::Bisect, true) => "RC2-Warm-SAT-Bisect-ReuseUnaryGacBounds",
                (ThresholdPolicy::CloseUpper, false) => "SAT-CloseUpper-ReuseUnaryGacBounds",
                (ThresholdPolicy::CloseUpper, true) => "RC2-Warm-SAT-CloseUpper-ReuseUnaryGacBounds",
                (ThresholdPolicy::Upper, false) => "SAT-Upper-ReuseUnaryGacBounds",
                (ThresholdPolicy::Upper, true) => "RC2-Warm-SAT-Upper-ReuseUnaryGacBounds",
            };
        }
        if self == Self::ReuseModuloGac {
            return match (policy, warmup) {
                (ThresholdPolicy::Bisect, false) => "SAT-Bisect-ReuseModuloGac",
                (ThresholdPolicy::Bisect, true) => "RC2-Warm-SAT-Bisect-ReuseModuloGac",
                (ThresholdPolicy::CloseUpper, false) => "SAT-CloseUpper-ReuseModuloGac",
                (ThresholdPolicy::CloseUpper, true) => "RC2-Warm-SAT-CloseUpper-ReuseModuloGac",
                (ThresholdPolicy::Upper, false) => "SAT-Upper-ReuseModuloGac",
                (ThresholdPolicy::Upper, true) => "RC2-Warm-SAT-Upper-ReuseModuloGac",
            };
        }
        if self == Self::ReuseModuloGacBounds {
            return match (policy, warmup) {
                (ThresholdPolicy::Bisect, false) => "SAT-Bisect-ReuseModuloGacBounds",
                (ThresholdPolicy::Bisect, true) => "RC2-Warm-SAT-Bisect-ReuseModuloGacBounds",
                (ThresholdPolicy::CloseUpper, false) => "SAT-CloseUpper-ReuseModuloGacBounds",
                (ThresholdPolicy::CloseUpper, true) => "RC2-Warm-SAT-CloseUpper-ReuseModuloGacBounds",
                (ThresholdPolicy::Upper, false) => "SAT-Upper-ReuseModuloGacBounds",
                (ThresholdPolicy::Upper, true) => "RC2-Warm-SAT-Upper-ReuseModuloGacBounds",
            };
        }
        if self == Self::ReuseRadix3GacBounds {
            return match (policy, warmup) {
                (ThresholdPolicy::Bisect, false) => "SAT-Bisect-ReuseRadix3GacBounds",
                (ThresholdPolicy::Bisect, true) => "RC2-Warm-SAT-Bisect-ReuseRadix3GacBounds",
                (ThresholdPolicy::CloseUpper, false) => "SAT-CloseUpper-ReuseRadix3GacBounds",
                (ThresholdPolicy::CloseUpper, true) => "RC2-Warm-SAT-CloseUpper-ReuseRadix3GacBounds",
                (ThresholdPolicy::Upper, false) => "SAT-Upper-ReuseRadix3GacBounds",
                (ThresholdPolicy::Upper, true) => "RC2-Warm-SAT-Upper-ReuseRadix3GacBounds",
            };
        }
        if self == Self::ReuseOffset && policy == ThresholdPolicy::CloseUpper {
            return if warmup { "RC2-Warm-SAT-CloseUpper-ReuseOffset" }
                else { "SAT-CloseUpper-ReuseOffset" };
        }
        if self == Self::ReuseOrderSplit && policy == ThresholdPolicy::CloseUpper {
            return if warmup { "RC2-Warm-SAT-CloseUpper-ReuseOrderSplit" }
                else { "SAT-CloseUpper-ReuseOrderSplit" };
        }
        match (self, warmup) {
            (Self::Restart, false) => "SAT-Upper-Restart",
            (Self::Restart, true) => "RC2-Warm-SAT-Upper-Restart",
            (Self::RestartAssumptions, false) => "SAT-Upper-RestartAssumptions",
            (Self::RestartAssumptions, true) => "RC2-Warm-SAT-Upper-RestartAssumptions",
            (Self::Reuse, false) => "SAT-Upper-Reuse",
            (Self::Reuse, true) => "RC2-Warm-SAT-Upper-Reuse",
            (Self::ReuseOffset, false) => "SAT-Upper-ReuseOffset",
            (Self::ReuseOffset, true) => "RC2-Warm-SAT-Upper-ReuseOffset",
            (Self::ReuseOffsetTree, false) => "SAT-Upper-ReuseOffsetTree",
            (Self::ReuseOffsetTree, true) => "RC2-Warm-SAT-Upper-ReuseOffsetTree",
            (Self::ReuseSeed, false) => "SAT-Upper-ReuseSeed",
            (Self::ReuseSeed, true) => "RC2-Warm-SAT-Upper-ReuseSeed",
            (Self::ReusePairBudget, false) => "SAT-Upper-ReusePairBudget",
            (Self::ReusePairBudget, true) => "RC2-Warm-SAT-Upper-ReusePairBudget",
            (Self::ReuseOrderSplit, false) => "SAT-Upper-ReuseOrderSplit",
            (Self::ReuseOrderSplit, true) => "RC2-Warm-SAT-Upper-ReuseOrderSplit",
            (Self::ReuseHandoffPolish, false) => "SAT-Upper-ReuseHandoffPolish",
            (Self::ReuseHandoffPolish, true) => "RC2-Warm-SAT-Upper-ReuseHandoffPolish",
            (Self::ReuseUnaryGac, false) => "SAT-Upper-ReuseUnaryGac",
            (Self::ReuseUnaryGac, true) => "RC2-Warm-SAT-Upper-ReuseUnaryGac",
            (Self::ReuseUnaryGacBounds, false) => "SAT-Upper-ReuseUnaryGacBounds",
            (Self::ReuseUnaryGacBounds, true) => "RC2-Warm-SAT-Upper-ReuseUnaryGacBounds",
            (Self::ReuseModuloGac, false) => "SAT-Upper-ReuseModuloGac",
            (Self::ReuseModuloGac, true) => "RC2-Warm-SAT-Upper-ReuseModuloGac",
            (Self::ReuseModuloGacBounds, false) => "SAT-Upper-ReuseModuloGacBounds",
            (Self::ReuseModuloGacBounds, true) => "RC2-Warm-SAT-Upper-ReuseModuloGacBounds",
            (Self::ReuseRadix3GacBounds, false) => "SAT-Upper-ReuseRadix3GacBounds",
            (Self::ReuseRadix3GacBounds, true) => "RC2-Warm-SAT-Upper-ReuseRadix3GacBounds",
        }
    }

    pub(super) fn reuses_model(self) -> bool {
        matches!(
            self,
            Self::Reuse
                | Self::ReuseOffset
                | Self::ReuseOffsetTree
                | Self::ReuseSeed
                | Self::ReusePairBudget
                | Self::ReuseOrderSplit
                | Self::ReuseHandoffPolish
                | Self::ReuseUnaryGac
                | Self::ReuseUnaryGacBounds
                | Self::ReuseModuloGac
                | Self::ReuseModuloGacBounds
                | Self::ReuseRadix3GacBounds
        )
    }

    pub(super) fn unary_gac_mode(self) -> UnaryGacMode {
        match self {
            Self::ReuseUnaryGac => UnaryGacMode::UnaryGac,
            Self::ReuseUnaryGacBounds => UnaryGacMode::UnaryGacBounds,
            Self::ReuseModuloGac => UnaryGacMode::ModuloGac,
            Self::ReuseModuloGacBounds => UnaryGacMode::ModuloGacBounds,
            Self::ReuseRadix3GacBounds => UnaryGacMode::Radix3GacBounds,
            _ => UnaryGacMode::Off,
        }
    }
}

struct Decision {
    target: i32,
    started: Instant,
    remaining_seconds: f64,
    native_before: minisat_deadline::NativeStats,
}

impl Decision {
    fn start(target: i32, deadline: Instant) -> Self {
        let started = Instant::now();
        Self {
            target,
            started,
            remaining_seconds: deadline.saturating_duration_since(started).as_secs_f64(),
            native_before: minisat_deadline::native_stats(),
        }
    }

    fn record(
        self,
        before: SearchInterval,
        model_generation: usize,
        outcome: &str,
        witness: Option<(i32, Vec<Vec<i32>>)>,
        mut evidence: Map<String, Value>,
    ) -> QueryRecord {
        let native = minisat_deadline::native_stats();
        let (variables, clauses) = counting_solver::get_counts();
        let (cost, solution) =
            witness.map_or((None, None), |(cost, times)| (Some(cost), Some(times)));
        if outcome == "unknown" {
            evidence.remove("threshold_outcome");
        }
        QueryRecord {
            lower_before: before.lower,
            upper_before: before.upper,
            target: self.target,
            remaining_seconds: self.remaining_seconds,
            seconds: self.started.elapsed().as_secs_f64(),
            outcome: outcome.into(),
            cost,
            solution,
            native_sat_calls: native.calls - self.native_before.calls,
            native_sat_seconds: native
                .sat_time
                .saturating_sub(self.native_before.sat_time)
                .as_secs_f64(),
            native_budgeted_calls: native.budgeted_calls - self.native_before.budgeted_calls,
            variables,
            clauses,
            threshold_evidence: evidence,
            polish: None,
            model_generation: Some(model_generation),
        }
    }
}

pub(super) fn search(
    problem: &Problem,
    objective: DelayCostType,
    deadline: Instant,
    session: ThresholdSession,
    policy: ThresholdPolicy,
    pair_budget: Option<&PairBudget>,
    interval: &mut SearchInterval,
    incumbent: &mut Vec<Vec<i32>>,
    queries: &mut Vec<QueryRecord>,
    checkpoint: &mut impl FnMut(&QueryRecord, i32, i32),
) -> Result<usize, SolverError> {
    if interval.lower == interval.upper {
        return Ok(0);
    }
    // A refutation at a midpoint can be followed by a higher target.
    // All budget settings must fit in the same model from the beginning.
    let capacity = interval.upper - 1;
    let settings = MaxSatDddLadderScSettings {
        resource_orders: true,
        order_transitivity: true,
        core_minimize_checks: 4,
        core_minimize_conflicts: 100,
        core_exhaust_checks: 4,
        extract_initial_cost: matches!(
            session,
            ThresholdSession::ReuseOffset
                | ThresholdSession::ReuseOffsetTree
                | ThresholdSession::ReuseUnaryGac
                | ThresholdSession::ReuseUnaryGacBounds
                | ThresholdSession::ReuseModuloGac
                | ThresholdSession::ReuseModuloGacBounds
                | ThresholdSession::ReuseRadix3GacBounds
        ),
        ..Default::default()
    };
    let mut models = 0;
    let mut save = |record, interval: SearchInterval| {
        checkpoint(&record, interval.lower, interval.upper);
        queries.push(record);
    };
    while let Some(target) = interval.target_for(policy) {
        let remaining = deadline
            .saturating_duration_since(Instant::now())
            .as_secs_f64();
        if remaining == 0.0 {
            break;
        }
        counting_solver::reset_counts();
        let solver = minisat_deadline::Solver::new(remaining);
        let decision = Decision::start(target, deadline);
        if decision.remaining_seconds == 0.0 {
            break;
        }
        let mut pending = Some(decision);
        models += 1;
        let evidence = RefCell::new(Map::new());
        let seed = (session == ThresholdSession::ReuseSeed).then(|| incumbent.clone());
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            solve_threshold_session(
                counting_solver::CountingSolver::new(solver),
                problem,
                remaining,
                objective,
                settings,
                capacity,
                target,
                session == ThresholdSession::ReuseOffsetTree,
                seed.as_deref(),
                pair_budget,
                session == ThresholdSession::ReuseOrderSplit,
                session.unary_gac_mode(),
                |solved_target, answer| {
                    let decision = pending.take().expect("active threshold");
                    if decision.target != solved_target {
                        return Err(SolverError::InvalidSolution("solver answered a different threshold".into()));
                    }
                    let before = *interval;
                    let (outcome, witness) = if let Some((cost, schedule)) = answer {
                        interval.sat_for(policy, solved_target, cost).map_err(SolverError::InvalidSolution)?;
                        *incumbent = schedule.to_vec();
                        ("sat", Some((cost, schedule.to_vec())))
                    } else {
                        interval.unsat_for(policy, solved_target).map_err(SolverError::InvalidSolution)?;
                        ("unsat", None)
                    };
                    save(
                        decision.record(
                            before,
                            models,
                            outcome,
                            witness,
                            evidence.borrow().clone(),
                        ),
                        *interval,
                    );
                    if session.reuses_model() {
                        if let Some(next) = interval.target_for(policy) {
                            let decision = Decision::start(next, deadline);
                            if decision.remaining_seconds > 0.0 {
                                pending = Some(decision);
                                return Ok(Some(next));
                            }
                        }
                    }
                    Ok(None)
                },
                |key, value| {
                    evidence.borrow_mut().insert(key, value);
                },
            )
        }));
        let outcome = match result {
            Ok(Ok(())) => continue,
            Ok(Err(SolverError::NoSolution)) if pending.is_none() => break,
            Ok(Err(SolverError::Timeout)) => "unknown",
            Err(payload) if payload.is::<DeadlineReached>() => "unknown",
            Ok(Err(error)) => return Err(error),
            Err(payload) => std::panic::resume_unwind(payload),
        };
        let decision = pending.expect("active threshold");
        save(
            decision.record(*interval, models, outcome, None, evidence.into_inner()),
            *interval,
        );
        break;
    }
    Ok(models)
}
