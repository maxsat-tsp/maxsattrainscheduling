//! Controlled post-RC2 experiment only. The archive checker authenticates
//! the lower bound and time allowance before running either treatment.
use super::*;
use serde_json::{json, Value};

pub fn replay_thresholds(
    problem: &Problem,
    objective: DelayCostType,
    session: ThresholdSession,
    init: &Value,
    mut checkpoint: impl FnMut(&QueryRecord, i32, i32),
) -> Result<Value, SolverError> {
    let invalid = || SolverError::InvalidSolution("invalid archived RC2 initialization".into());
    let integer = |v: &Value| {
        v.as_i64()
            .and_then(|x| i32::try_from(x).ok())
            .ok_or_else(invalid)
    };
    let policy = ThresholdPolicy::CloseUpper;
    let w = &init["warmup"];
    let mut interval = SearchInterval::new(integer(&w["lb"])?, integer(&w["ub"])?)
        .map_err(SolverError::InvalidSolution)?;
    let mut incumbent: Vec<Vec<i32>> =
        serde_json::from_value(w["solution"].clone()).map_err(|_| invalid())?;
    let budget = init["remaining_seconds"].as_f64().ok_or_else(invalid)?;
    let (initial, greedy) = initial_bounds(problem, objective)?;
    if !matches!(
        session,
        ThresholdSession::ReuseOffset | ThresholdSession::ReuseModuloGac
    ) || init["initial_solution"] != json!(greedy)
        || init["initial_lb"] != initial.lower
        || init["initial_ub"] != initial.upper
        || w["status"] != "timeout"
        || w["budget_seconds"].as_f64() != Some(60.0)
        || !(0.0..=2400.0).contains(&budget)
        || budget == 0.0
        || budget + w["seconds"].as_f64().ok_or_else(invalid)? > 2400.000001
        || interval.lower < initial.lower
        || interval.upper > initial.upper
        || interval.lower == interval.upper
        || problem.verify_solution(&incumbent, objective) != Some(interval.upper)
    {
        return Err(invalid());
    }
    let mut queries = Vec::new();
    let signature = minisat::Solver::new().solver_name().to_string();
    let start = Instant::now();
    let deadline = start + std::time::Duration::from_secs_f64(budget);
    let builds = super::super::threshold_session::search(
        problem,
        objective,
        deadline,
        session,
        policy,
        None,
        &mut interval,
        &mut incumbent,
        &mut queries,
        &mut checkpoint,
    )?;
    let elapsed = start.elapsed().as_secs_f64();
    if problem.verify_solution(&incumbent, objective) != Some(interval.upper)
        || interval.lower > interval.upper
    {
        return Err(invalid());
    }
    let status = if interval.lower == interval.upper && elapsed <= budget {
        "ok"
    } else {
        "timeout"
    };
    Ok(json!({
        "schema":"cor-threshold-replay-v1", "solver_name":session.solver_name(true,policy),
        "objective":init["objective"],"name":init["name"], "status":status,
        "uses_optimum_oracle":false,"maxsat_backend":"minisat","maxsat_backend_signature":signature,
        "timeout_seconds":2400,"total_time":2400.0-budget+elapsed,
        "replay_budget":budget,"replay_seconds":elapsed,
        "lb":interval.lower,"ub":interval.upper,"cost":interval.upper,"solution":incumbent,
        "queries":queries,"threshold_policy":policy,"rc2_warmup_seconds":60,
        "incumbent_polish_checks":0,"threshold_session":session,"sat_model_builds":builds
    }))
}
