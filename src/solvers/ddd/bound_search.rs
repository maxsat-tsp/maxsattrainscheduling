//! Oracle-free binary search using independently rebuilt SAT-DDD decisions.
use crate::{problem::{Problem,DelayCostType},solvers::SolverError};
use super::{maxsat_ladder_sc as sc,incumbent_polish,shared::{greedy,precedence}};
use super::shared::pair_budget::PairBudget;
use crate::solvers::util::{counting_solver,minisat_deadline,cadical_deadline::DeadlineReached};
use serde::Serialize;
use std::time::Instant;

pub use super::threshold_session::ThresholdSession;
mod replay;
pub use replay::replay_thresholds;

#[derive(Clone,Copy,Debug,PartialEq,Serialize)]
pub enum ThresholdPolicy {
    #[serde(rename="bisect")] Bisect,
    #[serde(rename="close-upper")] CloseUpper,
    #[serde(rename="upper")] Upper,
}
impl ThresholdPolicy {
    pub fn parse(value:&str)->Result<Self,String>{
        match value {"bisect"=>Ok(Self::Bisect),"close-upper"=>Ok(Self::CloseUpper),"upper"=>Ok(Self::Upper),
            _=>Err("unsupported threshold policy".into())}
    }
}

#[derive(Clone,Copy,Debug)]
pub struct SearchInterval {pub lower:i32,pub upper:i32}
impl SearchInterval {
    pub fn new(lower:i32,upper:i32)->Result<Self,String>{
        if lower<0 || lower>upper {return Err("invalid initial cost interval".into());}
        Ok(Self{lower,upper})
    }
    pub fn target(&self)->Option<i32>{
        self.target_for(ThresholdPolicy::Bisect)
    }
    pub fn target_for(&self,policy:ThresholdPolicy)->Option<i32>{
        if self.lower>=self.upper{return None;}
        if policy==ThresholdPolicy::Upper{return Some(self.upper-1);}
        // At a relative gap of at most 5%, ask for any strict improvement
        // over the incumbent. All arithmetic remains integral and overflow-safe.
        if policy==ThresholdPolicy::CloseUpper && 100i64*i64::from(self.upper-self.lower)<=5i64*i64::from(self.upper.max(1)) {
            return Some(self.upper-1);
        }
        (self.lower<self.upper).then(||self.lower+(self.upper-self.lower-1)/2)
    }
    pub fn sat(&mut self,target:i32,cost:i32)->Result<(),String>{
        self.sat_for(ThresholdPolicy::Bisect,target,cost)
    }
    pub fn sat_for(&mut self,policy:ThresholdPolicy,target:i32,cost:i32)->Result<(),String>{
        if self.target_for(policy)!=Some(target) || cost<self.lower || cost>target {
            return Err("SAT cost does not fit the current search interval".into());
        }
        self.upper=cost;Ok(())
    }
    pub fn unsat(&mut self,target:i32)->Result<(),String>{
        self.unsat_for(ThresholdPolicy::Bisect,target)
    }
    pub fn unsat_for(&mut self,policy:ThresholdPolicy,target:i32)->Result<(),String>{
        if self.target_for(policy)!=Some(target){return Err("UNSAT threshold was not selected by the search".into());}
        self.lower=target+1;Ok(())
    }
}

#[derive(Serialize)]
pub struct QueryRecord {
    pub lower_before:i32,pub upper_before:i32,pub target:i32,
    pub remaining_seconds:f64,pub seconds:f64,pub outcome:String,
    pub cost:Option<i32>,pub solution:Option<Vec<Vec<i32>>>,
    pub native_sat_calls:usize,pub native_sat_seconds:f64,
    pub native_budgeted_calls:usize,
    pub variables:usize,pub clauses:usize,
    pub threshold_evidence:serde_json::Map<String,serde_json::Value>,
    pub polish:Option<incumbent_polish::PolishRecord>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_generation: Option<usize>,
}

#[derive(Serialize)]
pub struct WarmupRecord {
    pub status:&'static str,pub budget_seconds:f64,pub seconds:f64,
    pub lower_before:i32,pub upper_before:i32,pub lb:i32,pub ub:i32,
    pub solution:Vec<Vec<i32>>,pub checkpoints:Vec<sc::Rc2Checkpoint>,
    pub native_sat_calls:usize,pub native_sat_seconds:f64,
    pub evidence:serde_json::Map<String,serde_json::Value>,
}

#[derive(Serialize)]
pub struct HandoffPolish {
    pub cost: i32,
    pub solution: Vec<Vec<i32>>,
    pub stats: incumbent_polish::PolishRecord,
    pub seconds: f64,
}

const HANDOFF_POLISH_CHECKS: usize = 4096;
const HANDOFF_POLISH_TIME: std::time::Duration = std::time::Duration::from_secs(5);

#[derive(Serialize)]
pub struct SearchResult {
    pub schema:&'static str,pub solver_name:&'static str,pub status:&'static str,
    pub uses_optimum_oracle:bool,pub maxsat_backend:&'static str,
    pub maxsat_backend_signature:String,pub timeout_seconds:f64,pub total_time:f64,
    pub lb:i32,pub ub:i32,pub cost:i32,pub solution:Vec<Vec<i32>>,
    pub initial_lb:i32,pub initial_ub:i32,pub initial_solution:Vec<Vec<i32>>,
    pub queries:Vec<QueryRecord>,
    pub threshold_policy:ThresholdPolicy,
    pub rc2_warmup_seconds:f64,pub warmup:Option<WarmupRecord>,
    pub incumbent_polish_checks:usize,
    pub threshold_session: ThresholdSession,
    pub sat_model_builds: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pair_budget_lower: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub handoff_polish: Option<HandoffPolish>,
}

/// Costs at chain-propagated earliest starts are an input-only lower bound.
pub fn initial_bounds(problem:&Problem,objective:DelayCostType)
    ->Result<(SearchInterval,Vec<Vec<i32>>),SolverError>{
    let earliest=precedence::chain_earliest(problem);
    let mut lower=0i32;
    for (ti,train) in problem.trains.iter().enumerate(){
        for vi in 0..train.visits.len(){
            let cost=i32::try_from(train.visit_delay_cost(objective,vi,earliest[ti][vi]))
                .map_err(|_|SolverError::InvalidSolution("initial cost exceeds i32".into()))?;
            lower=lower.checked_add(cost).ok_or_else(||SolverError::InvalidSolution("cost overflow".into()))?;
        }
    }
    let solution=greedy::greedy_schedule(problem);
    let upper=problem.verify_solution(&solution,objective)
        .ok_or_else(||SolverError::InvalidSolution("greedy initial schedule is invalid".into()))?;
    Ok((SearchInterval::new(lower,upper).map_err(SolverError::InvalidSolution)?,solution))
}

pub fn solve(problem:&Problem,objective:DelayCostType,timeout:f64,
    checkpoint:impl FnMut(&QueryRecord,i32,i32))->Result<SearchResult,SolverError>{
    solve_with_policy(problem,objective,timeout,ThresholdPolicy::Bisect,checkpoint)
}

pub fn solve_with_policy(problem:&Problem,objective:DelayCostType,timeout:f64,policy:ThresholdPolicy,
    checkpoint:impl FnMut(&QueryRecord,i32,i32))->Result<SearchResult,SolverError>{
    solve_with_warmup(problem,objective,timeout,policy,0.0,checkpoint)
}

pub fn solve_with_warmup(problem:&Problem,objective:DelayCostType,timeout:f64,policy:ThresholdPolicy,
    warmup_seconds:f64,
    checkpoint:impl FnMut(&QueryRecord,i32,i32))->Result<SearchResult,SolverError>{
    solve_with_polish(problem,objective,timeout,policy,warmup_seconds,0,checkpoint)
}

pub fn solve_with_polish(problem:&Problem,objective:DelayCostType,timeout:f64,policy:ThresholdPolicy,
    warmup_seconds:f64,polish_checks:usize,
    checkpoint:impl FnMut(&QueryRecord,i32,i32))->Result<SearchResult,SolverError>{
    solve_with_session(problem, objective, timeout, policy, warmup_seconds, polish_checks,
        ThresholdSession::Restart, checkpoint)
}

pub fn solve_with_session(problem:&Problem,objective:DelayCostType,timeout:f64,policy:ThresholdPolicy,
    warmup_seconds:f64,polish_checks:usize,session:ThresholdSession,
    mut checkpoint:impl FnMut(&QueryRecord,i32,i32))->Result<SearchResult,SolverError>{
    if !timeout.is_finite() || timeout<=0.0 {
        return Err(SolverError::InvalidSolution("search timeout must be finite and positive".into()));
    }
    if !warmup_seconds.is_finite() || warmup_seconds<0.0 {
        return Err(SolverError::InvalidSolution("warmup budget must be finite and nonnegative".into()));
    }
    if !session.supports_policy(policy) || (session != ThresholdSession::Restart && polish_checks != 0) {
        return Err(SolverError::InvalidSolution(
            "unsupported threshold policy or polishing for this session".into()));
    }
    let started=Instant::now();
    let duration=std::time::Duration::try_from_secs_f64(timeout)
        .map_err(|_|SolverError::InvalidSolution("search timeout exceeds Duration range".into()))?;
    let deadline=started.checked_add(duration)
        .ok_or_else(||SolverError::InvalidSolution("search deadline exceeds Instant range".into()))?;
    let (mut interval,mut incumbent)=initial_bounds(problem,objective)?;
    let pair_budget = matches!(
        session,
        ThresholdSession::ReusePairBudget
            | ThresholdSession::ReuseUnaryGacBounds
            | ThresholdSession::ReuseModuloGacBounds
            | ThresholdSession::ReuseRadix3GacBounds
    ).then(|| PairBudget::new(problem, objective, interval.lower));
    let pair_budget_lower = if let Some(bound) = &pair_budget {
        let lower = i32::try_from(bound.lower())
            .map_err(|_| SolverError::InvalidSolution("train pair lower bound exceeds i32".into()))?;
        interval = SearchInterval::new(lower, interval.upper).map_err(SolverError::InvalidSolution)?;
        Some(lower)
    } else { None };
    let initial_lb=interval.lower;let initial_ub=interval.upper;let initial_solution=incumbent.clone();
    let mut queries=Vec::new();
    let mut signature=minisat::Solver::new().solver_name().to_string();
    let budget=warmup_seconds.min((timeout-started.elapsed().as_secs_f64()).max(0.0));
    let warmup=if budget>0.0 && interval.lower<interval.upper {
        let before=interval;let warm_started=Instant::now();
        counting_solver::reset_counts();
        let solver=minisat_deadline::Solver::new(budget);signature=solver.signature().to_string();
        let mut settings=sc::MaxSatDddLadderScSettings::default();
        settings.resource_orders=true;settings.order_transitivity=true;
        settings.core_minimize_checks=4;settings.core_minimize_conflicts=100;settings.core_exhaust_checks=4;
        let mut progress=sc::Rc2Progress::default();let mut evidence=serde_json::Map::new();
        let result=std::panic::catch_unwind(std::panic::AssertUnwindSafe(||
            sc::solve_with_progress(counting_solver::CountingSolver::new(solver),problem,budget,objective,settings,&mut progress,
                |key,value|{evidence.insert(key,value);} )));
        let status=match result {
            Ok(Ok((solution,_)))=>{
                let cost=problem.verify_solution(&solution,objective)
                    .ok_or_else(||SolverError::InvalidSolution("RC2 optimum schedule failed validation".into()))?;
                if evidence.get("lb").and_then(|v|v.as_i64())!=Some(i64::from(cost)) {
                    return Err(SolverError::InvalidSolution("RC2 optimum has no matching proved lower bound".into()));
                }
                progress.observe(problem,objective,cost,Some(&(cost,solution)),warm_started.elapsed().as_secs_f64())?;
                "optimal"
            },
            Ok(Err(SolverError::Timeout))=>"timeout",
            Err(payload) if payload.is::<DeadlineReached>()=>"timeout",
            Ok(Err(error))=>return Err(error),
            Err(payload)=>std::panic::resume_unwind(payload),
        };
        interval.lower=interval.lower.max(progress.lower);
        if progress.upper<interval.upper {
            incumbent=progress.solution.ok_or_else(||SolverError::InvalidSolution("RC2 upper bound has no schedule".into()))?;
            interval.upper=progress.upper;
        }
        if interval.lower>interval.upper{return Err(SolverError::InvalidSolution("warmup contradicts the initial feasible interval".into()));}
        let stats=minisat_deadline::native_stats();
        Some(WarmupRecord{status,budget_seconds:budget,seconds:warm_started.elapsed().as_secs_f64(),
            lower_before:before.lower,upper_before:before.upper,lb:interval.lower,ub:interval.upper,
            solution:incumbent.clone(),checkpoints:progress.checkpoints,native_sat_calls:stats.calls,
            native_sat_seconds:stats.sat_time.as_secs_f64(),evidence})
    }else{None};
    let handoff_polish = if session == ThresholdSession::ReuseHandoffPolish
        && interval.lower < interval.upper && Instant::now() < deadline
    {
        let polish_start = Instant::now();
        let polish_deadline = deadline.min(polish_start + HANDOFF_POLISH_TIME);
        let (solution, cost, stats) = incumbent_polish::improve(
            problem, objective, incumbent, interval.upper, HANDOFF_POLISH_CHECKS, polish_deadline,
        )?;
        if cost < interval.lower || cost > interval.upper {
            return Err(SolverError::InvalidSolution("handoff polish contradicts the proved interval".into()));
        }
        interval.upper = cost;
        incumbent = solution;
        Some(HandoffPolish {
            cost,
            solution: incumbent.clone(),
            stats,
            seconds: polish_start.elapsed().as_secs_f64(),
        })
    } else {
        None
    };
    let sat_model_builds = if session == ThresholdSession::Restart {
    while let Some(target)=interval.target_for(policy){
        let remaining=timeout-started.elapsed().as_secs_f64();
        if remaining<=0.0 {break;}
        let before=interval;
        counting_solver::reset_counts();
        let query_started=Instant::now();
        let solver=minisat_deadline::Solver::new(remaining);
        signature=solver.signature().to_string();
        let mut settings=sc::MaxSatDddLadderScSettings::default();
        settings.resource_orders=true;settings.order_transitivity=true;
        // These legacy core settings are inert: no RC2 assumptions are used.
        settings.core_minimize_checks=4;settings.core_minimize_conflicts=100;settings.core_exhaust_checks=4;
        let mut evidence=serde_json::Map::new();
        let result=std::panic::catch_unwind(std::panic::AssertUnwindSafe(||
            sc::solve_cost_threshold(counting_solver::CountingSolver::new(solver),problem,
                remaining,objective,settings,target,|key,value|{evidence.insert(key,value);})));
        let mut polish=None;
        let (outcome,cost,solution)=match result {
            Ok(Ok((schedule,_)))=>{
                if evidence.get("threshold_outcome").and_then(|x|x.as_str())!=Some("sat") {
                    return Err(SolverError::InvalidSolution("threshold SAT evidence missing".into()));
                }
                let cost=problem.verify_solution(&schedule,objective)
                    .ok_or_else(||SolverError::InvalidSolution("threshold schedule is invalid".into()))?;
                if cost<before.lower || cost>target {
                    return Err(SolverError::InvalidSolution("raw SAT witness does not fit its search interval".into()));
                }
                let (schedule,cost)=if polish_checks>0 {
                    let (schedule,cost,record)=incumbent_polish::improve(problem,objective,schedule,cost,polish_checks,deadline)?;
                    polish=Some(record);(schedule,cost)
                }else{(schedule,cost)};
                interval.sat_for(policy,target,cost).map_err(SolverError::InvalidSolution)?;
                incumbent=schedule.clone();("sat",Some(cost),Some(schedule))
            },
            Ok(Err(SolverError::NoSolution))=>{
                if evidence.get("threshold_outcome").and_then(|x|x.as_str())!=Some("unsat") {
                    return Err(SolverError::InvalidSolution("threshold UNSAT evidence missing".into()));
                }
                interval.unsat_for(policy,target).map_err(SolverError::InvalidSolution)?;
                ("unsat",None,None)
            },
            Ok(Err(SolverError::Timeout))=>("unknown",None,None),
            Err(payload) if payload.is::<DeadlineReached>()=>("unknown",None,None),
            Ok(Err(error))=>return Err(error),
            Err(payload)=>std::panic::resume_unwind(payload),
        };
        let stats=minisat_deadline::native_stats();let (variables,clauses)=counting_solver::get_counts();
        let record=QueryRecord{lower_before:before.lower,upper_before:before.upper,target,
            remaining_seconds:remaining,seconds:query_started.elapsed().as_secs_f64(),
            outcome:outcome.into(),cost,solution,native_sat_calls:stats.calls,
            native_sat_seconds:stats.sat_time.as_secs_f64(),native_budgeted_calls:stats.budgeted_calls,
            variables,clauses,threshold_evidence:evidence,polish,model_generation:None};
        checkpoint(&record,interval.lower,interval.upper);queries.push(record);
        if outcome=="unknown" {break;}
    }
    queries.len()
    } else {
        super::threshold_session::search(problem, objective, deadline, session, policy,
            pair_budget.as_ref(), &mut interval, &mut incumbent, &mut queries, &mut checkpoint)?
    };
    let elapsed=started.elapsed().as_secs_f64();
    let cost=problem.verify_solution(&incumbent,objective)
        .ok_or_else(||SolverError::InvalidSolution("final incumbent failed validation".into()))?;
    if cost!=interval.upper || interval.lower>cost {
        return Err(SolverError::InvalidSolution("search bounds disagree with incumbent".into()));
    }
    let solver_name = if session == ThresholdSession::Restart { match (warmup_seconds>0.0,policy) {
        (false,ThresholdPolicy::Bisect)=>"SAT-Bisect-Restart",(false,ThresholdPolicy::CloseUpper)=>"SAT-CloseUpper-Restart",
        (false,ThresholdPolicy::Upper)=>"SAT-Upper-Restart",
        (true,ThresholdPolicy::Bisect)=>"RC2-Warm-SAT-Bisect-Restart",(true,ThresholdPolicy::CloseUpper)=>"RC2-Warm-SAT-CloseUpper-Restart",
        (true,ThresholdPolicy::Upper)=>"RC2-Warm-SAT-Upper-Restart"}
    } else { session.solver_name(warmup_seconds > 0.0, policy) };
    Ok(SearchResult{schema:"sat-bound-search-v1",solver_name,
        status:if interval.lower==interval.upper && elapsed<=timeout {"ok"}else{"timeout"},
        uses_optimum_oracle:false,maxsat_backend:"minisat",maxsat_backend_signature:signature,
        timeout_seconds:timeout,total_time:elapsed,lb:interval.lower,ub:interval.upper,cost,solution:incumbent,
        initial_lb,initial_ub,initial_solution,queries,threshold_policy:policy,rc2_warmup_seconds:warmup_seconds,warmup,
        incumbent_polish_checks:polish_checks,threshold_session:session,sat_model_builds,pair_budget_lower,handoff_polish})
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::problem::{Train,Visit};

    #[test]
    fn disjoint_pair_budget_preserves_every_feasible_small_schedule() {
        let problem = Problem {
            name: "train-pair-budget".into(),
            conflicts: vec![(1,1),(2,2)],
            trains: [(1,2),(1,1),(1,1),(2,2),(2,1)].into_iter().map(|(resource_id,travel_time)| Train {
                visits: vec![Visit { resource_id,earliest:0,aimed:Some(0),travel_time }],
            }).collect(),
        };
        for objective in [DelayCostType::Continuous, DelayCostType::FiniteSteps123, DelayCostType::InfiniteSteps180] {
            let bound=PairBudget::new(&problem,objective,0);
            assert_eq!(bound.lower(),2);
            let mut optimum=i32::MAX;
            for mut code in 0..6usize.pow(5) {
                let mut times=Vec::new();
                for train in &problem.trains {
                    let time=(code%6) as i32;
                    code/=6;
                    times.push(vec![time,time+train.visits[0].travel_time]);
                }
                if let Some(cost)=problem.verify_solution(&times,objective) {
                    optimum=optimum.min(cost);
                    for (i, route) in times.iter().enumerate() {
                        assert!(bound.point_lower(&problem,objective,i,0,route[0])<=cost as u64);
                    }
                }
            }
            for session in [ThresholdSession::Reuse,ThresholdSession::ReusePairBudget] {
                let result=solve_with_session(&problem,objective,5.0,ThresholdPolicy::Upper,
                    0.0,0,session,|_,_,_| {}).unwrap();
                assert_eq!((result.status,result.lb,result.ub),("ok",optimum,optimum));
                if session==ThresholdSession::ReusePairBudget {
                    assert_eq!(result.pair_budget_lower,Some(2));
                }
            }
        }
    }

    #[test]
    fn threshold_sessions_match_exhaustive_optima_and_count_models() {
        let problem = Problem {
            name: "threshold-sessions".into(),
            conflicts: vec![(1, 1)],
            trains: [2, 1].into_iter().map(|travel_time| Train {
                visits: vec![Visit { resource_id: 1, earliest: 0, aimed: Some(0), travel_time }],
            }).collect(),
        };
        for objective in [DelayCostType::Continuous, DelayCostType::FiniteSteps123, DelayCostType::InfiniteSteps180] {
            let optimum = (0..=5).flat_map(|a| (0..=5).map(move |b| (a,b)))
                .filter_map(|(a,b)| problem.verify_solution(&[vec![a,a+2],vec![b,b+1]],objective))
                .min().unwrap();
            for session in [ThresholdSession::Restart, ThresholdSession::RestartAssumptions,
                ThresholdSession::Reuse, ThresholdSession::ReuseOffset, ThresholdSession::ReuseOffsetTree,
                ThresholdSession::ReuseSeed, ThresholdSession::ReuseOrderSplit] {
                let result = solve_with_session(&problem, objective, 5.0, ThresholdPolicy::Upper,
                    0.0, 0, session, |_,_,_| {}).unwrap();
                assert_eq!((result.status, result.lb, result.ub), ("ok", optimum, optimum));
                let builds = if session.reuses_model() {
                    1
                } else {
                    result.queries.len()
                };
                assert_eq!(result.sat_model_builds, builds);
                assert_eq!(result.queries.last().unwrap().target, optimum - 1);
                assert_eq!(result.queries.last().unwrap().outcome, "unsat");
                if matches!(objective, DelayCostType::Continuous) {
                    if session != ThresholdSession::ReuseSeed {
                        assert!(result.queries.len() >= 2);
                    }
                    assert_eq!(result.queries.last().unwrap().target, 0);
                }
                if session == ThresholdSession::ReuseSeed {
                    for query in &result.queries {
                        assert_eq!(query.threshold_evidence["threshold_seed_cost"], result.initial_ub);
                        assert!(query.threshold_evidence["threshold_seeded_points"].as_u64().unwrap() > 0);
                    }
                }
            }
        }
    }

    #[test]
    fn handoff_polish_improves_a_greedy_incumbent_before_the_first_reused_query() {
        let problem = Problem {
            name: "handoff-polish".into(),
            conflicts: vec![(1, 1)],
            trains: [2, 1].into_iter().map(|travel_time| Train {
                visits: vec![Visit { resource_id: 1, earliest: 0, aimed: Some(0), travel_time }],
            }).collect(),
        };
        let r = solve_with_session(&problem, DelayCostType::Continuous, 5.0, ThresholdPolicy::Upper,
            0.0, 0, ThresholdSession::ReuseHandoffPolish, |_, _, _| {}).unwrap();
        let polish = r.handoff_polish.unwrap();
        assert_eq!(polish.stats.source_cost, r.initial_ub);
        assert_eq!(polish.stats.source_solution, r.initial_solution);
        assert_eq!(polish.cost, 1);
        assert_eq!(problem.verify_solution(&polish.solution, DelayCostType::Continuous), Some(1));
        assert_eq!(r.queries[0].target, polish.cost - 1);
        assert_eq!(r.sat_model_builds, 1);
        assert_eq!((r.status, r.lb, r.ub), ("ok", 1, 1));
    }

    #[test]
    fn reused_offset_threshold_matches_exhaustive_optima_with_unavoidable_cost() {
        let problem = Problem {
            name: "threshold-offset".into(),
            conflicts: vec![(1, 1)],
            trains: [180, 181].into_iter().map(|travel_time| Train {
                visits: vec![
                    Visit { resource_id: 0, earliest: 179, aimed: None, travel_time: 1 },
                    Visit { resource_id: 1, earliest: 0, aimed: Some(0), travel_time },
                ],
            }).collect(),
        };
        for objective in [DelayCostType::Continuous, DelayCostType::FiniteSteps123, DelayCostType::InfiniteSteps180] {
            let optimum = (180..=361).flat_map(|a| (180..=361).map(move |b| (a,b)))
                .filter_map(|(a,b)| problem.verify_solution(&[vec![179,a,a+180],vec![179,b,b+181]],objective))
                .min().unwrap();
            for session in [ThresholdSession::ReuseOffset, ThresholdSession::ReuseOffsetTree] {
                let result = solve_with_session(&problem, objective, 5.0, ThresholdPolicy::Upper,
                    0.0, 0, session, |_,_,_| {}).unwrap();
                assert_eq!((result.status, result.lb, result.ub), ("ok", optimum, optimum));
                let offset = result.initial_lb;
                assert!(offset > 0);
                assert_eq!(result.sat_model_builds, 1);
                for query in &result.queries {
                    assert_eq!(query.threshold_evidence["maxsat_initial_cost_offset"], offset);
                    assert_eq!(query.threshold_evidence["threshold_residual_target"], query.target - offset);
                }
                let closing = result.queries.last().unwrap();
                assert_eq!(closing.outcome, "unsat");
                assert_eq!(closing.target, optimum - 1);
            }
        }
    }

    #[test]
    fn unsupported_session_combinations_fail_before_search() {
        let problem=Problem{name:"empty".into(),conflicts:vec![],trains:vec![]};
        for (policy, polish) in [(ThresholdPolicy::Bisect, 0), (ThresholdPolicy::Upper, 1)] {
            assert!(matches!(solve_with_session(&problem, DelayCostType::Continuous, 1.0,
                policy, 0.0, polish, ThresholdSession::ReuseSeed, |_,_,_| {}), Err(SolverError::InvalidSolution(_))));
        }
    }

    #[test]
    fn midpoint_refutations_allow_larger_budgets_in_one_model() {
        let problem = Problem {
            name: "reused-midpoint".into(),
            conflicts: vec![(1, 1)],
            trains: [10, 9].into_iter().map(|travel_time| Train {
                visits: vec![Visit { resource_id: 1, earliest: 0, aimed: Some(0), travel_time }],
            }).collect(),
        };
        let optimum = (0..=10).flat_map(|a| (0..=10).map(move |b| (a, b)))
            .filter_map(|(a,b)| problem.verify_solution(&[vec![a,a+10],vec![b,b+9]], DelayCostType::Continuous))
            .min().unwrap();
        for (policy, session) in [
            (ThresholdPolicy::Bisect, ThresholdSession::Reuse),
            (ThresholdPolicy::CloseUpper, ThresholdSession::Reuse),
            (ThresholdPolicy::CloseUpper, ThresholdSession::ReuseOrderSplit),
            (ThresholdPolicy::CloseUpper, ThresholdSession::ReuseOffset),
            (ThresholdPolicy::CloseUpper, ThresholdSession::ReuseModuloGac),
        ] {
            let r = solve_with_session(&problem, DelayCostType::Continuous, 5.0, policy, 0.0, 0,
                session, |_, _, _| {}).unwrap();
            assert_eq!((r.status, r.lb, r.ub), ("ok", optimum, optimum));
            assert_eq!(r.sat_model_builds, 1);
            assert_eq!(r.queries[0].outcome, "unsat");
            assert!(r.queries.windows(2).any(|q| q[0].outcome == "unsat" && q[1].target > q[0].target));
            assert!(r.queries.iter().any(|q| q.outcome == "sat" && q.cost == Some(optimum)));
            assert!(r.queries.iter().all(|q| q.model_generation == Some(1)));
            if session == ThresholdSession::ReuseOrderSplit {
                assert_eq!(r.solver_name, "SAT-CloseUpper-ReuseOrderSplit");
                assert!(r.queries.iter().all(|q| q.threshold_evidence.contains_key("threshold_order_split")));
            }
        }
    }
    #[test]
    fn polished_search_matches_exhaustive_optima_and_never_raises_a_sat_cost(){
        let p=Problem{name:"polished-search".into(),conflicts:vec![(0,0)],trains:vec![
            Train{visits:vec![Visit{resource_id:0,earliest:0,aimed:Some(0),travel_time:2}]},
            Train{visits:vec![Visit{resource_id:0,earliest:0,aimed:Some(0),travel_time:1}]}]};
        for objective in [DelayCostType::Continuous,DelayCostType::FiniteSteps123,DelayCostType::InfiniteSteps180]{
            let expected=(0..=5).flat_map(|a|(0..=5).map(move|b|(a,b)))
                .filter_map(|(a,b)|p.verify_solution(&[vec![a,a+2],vec![b,b+1]],objective)).min().unwrap();
            for policy in [ThresholdPolicy::Bisect,ThresholdPolicy::CloseUpper,ThresholdPolicy::Upper]{
                let r=solve_with_polish(&p,objective,5.0,policy,0.0,32,|q,_,_|{
                    if q.outcome=="sat" {let x=q.polish.as_ref().unwrap();assert!(q.cost.unwrap()<=x.source_cost);}
                    else {assert!(q.polish.is_none());}
                }).unwrap();
                assert_eq!(r.status,"ok");assert_eq!(r.lb,expected);assert_eq!(r.ub,expected);
            }
        }
    }
    #[test]
    fn upper_policy_descends_on_sat_and_closes_the_gap_on_unsat(){
        assert_eq!(SearchInterval::new(0,i32::MAX).unwrap().target_for(ThresholdPolicy::Upper),Some(i32::MAX-1));
        assert_eq!(SearchInterval::new(0,0).unwrap().target_for(ThresholdPolicy::Upper),None);
        for lower in 0..12 {for upper in lower..30 {for optimum in lower..=upper {
            let mut s=SearchInterval::new(lower,upper).unwrap();let mut calls=0;
            while let Some(t)=s.target_for(ThresholdPolicy::Upper){
                let old_upper=s.upper;
                if t<optimum{s.unsat_for(ThresholdPolicy::Upper,t).unwrap();assert_eq!(s.lower,old_upper);}
                else{s.sat_for(ThresholdPolicy::Upper,t,t).unwrap();assert!(s.upper<old_upper);}
                assert!(s.lower<=optimum && optimum<=s.upper);calls+=1;assert!(calls<=30);
            }
            assert_eq!(s.lower,optimum);
        }}}
        let mut s=SearchInterval::new(0,100).unwrap();
        assert!(s.unsat_for(ThresholdPolicy::Upper,49).is_err());
        assert!(s.sat_for(ThresholdPolicy::Upper,99,100).is_err());
    }
    #[test]
    fn rc2_warmup_preserves_exhaustive_optima_for_every_objective(){
        for count in 1..=3 {
            let p=Problem{name:"warmup-exhaustive".into(),conflicts:vec![(0,0)],
                trains:(0..count).map(|_|Train{visits:vec![Visit{resource_id:0,earliest:0,aimed:Some(0),travel_time:2}]}).collect()};
            for objective in [DelayCostType::Continuous,DelayCostType::FiniteSteps123,DelayCostType::InfiniteSteps180]{
                let pure=solve_with_policy(&p,objective,5.0,ThresholdPolicy::CloseUpper,|_,_,_|{}).unwrap();
                let warm=solve_with_warmup(&p,objective,5.0,ThresholdPolicy::CloseUpper,1.0,|_,_,_|{}).unwrap();
                assert_eq!(warm.status,"ok");assert_eq!(warm.cost,pure.cost);assert_eq!(warm.lb,warm.ub);
                if let Some(record)=warm.warmup {
                    assert!(record.lb>=warm.initial_lb && record.ub<=warm.initial_ub);
                    assert_eq!(p.verify_solution(&record.solution,objective),Some(record.ub));
                }
            }
        }
    }
    #[test]
    fn interrupted_rc2_warmup_never_claims_an_unproved_optimum(){
        let p=Problem{name:"warmup-timeout".into(),conflicts:vec![(0,0)],
            trains:(0..4).map(|_|Train{visits:vec![Visit{resource_id:0,earliest:0,aimed:Some(0),travel_time:2}]}).collect()};
        let r=solve_with_warmup(&p,DelayCostType::Continuous,1e-9,ThresholdPolicy::CloseUpper,1.0,|_,_,_|{}).unwrap();
        assert_eq!(r.status,"timeout");assert!(r.queries.is_empty());
        assert_eq!(p.verify_solution(&r.solution,DelayCostType::Continuous),Some(r.ub));
        assert!(solve_with_warmup(&p,DelayCostType::Continuous,1.0,ThresholdPolicy::CloseUpper,-1.0,|_,_,_|{}).is_err());
    }
    #[test]
    fn sat_search_continues_after_an_interrupted_short_warmup(){
        let p=Problem{name:"warmup-handoff".into(),conflicts:vec![(0,0)],
            trains:(0..4).map(|_|Train{visits:vec![Visit{resource_id:0,earliest:0,aimed:Some(0),travel_time:2}]}).collect()};
        let r=solve_with_warmup(&p,DelayCostType::Continuous,5.0,ThresholdPolicy::CloseUpper,1e-9,|_,_,_|{}).unwrap();
        assert_eq!(r.status,"ok");assert_eq!(r.cost,12);assert!(!r.queries.is_empty());
        let warm=r.warmup.as_ref().unwrap();assert_eq!(warm.status,"timeout");
        assert!(r.queries[0].remaining_seconds<=5.0-warm.seconds);
    }
    #[test]
    fn close_upper_policy_switches_only_at_small_gap_and_closes_proved_intervals(){
        assert_eq!(SearchInterval::new(8949,9245).unwrap().target_for(ThresholdPolicy::CloseUpper),Some(9244));
        assert_eq!(SearchInterval::new(12,118).unwrap().target_for(ThresholdPolicy::CloseUpper),Some(64));
        assert_eq!(SearchInterval::new(i32::MAX-4,i32::MAX).unwrap().target_for(ThresholdPolicy::CloseUpper),Some(i32::MAX-1));
        assert_eq!(SearchInterval::new(0,0).unwrap().target_for(ThresholdPolicy::CloseUpper),None);
        for lower in 0..40 {for upper in lower..60 {for optimum in lower..=upper {
            let mut s=SearchInterval::new(lower,upper).unwrap();let mut calls=0;
            while let Some(t)=s.target_for(ThresholdPolicy::CloseUpper){
                if t<optimum{s.unsat_for(ThresholdPolicy::CloseUpper,t).unwrap();}
                else{s.sat_for(ThresholdPolicy::CloseUpper,t,t).unwrap();}
                assert!(s.lower<=optimum && s.upper>=optimum);calls+=1;assert!(calls<=60);
            }
            assert_eq!(s.lower,optimum);
        }}}
    }
    #[test]
    fn close_upper_native_queries_handle_both_sat_improvement_and_unsat_optimality(){
        let unavoidable=Problem{name:"close-upper-unsat".into(),conflicts:vec![(0,0)],
            trains:(0..3).map(|_|Train{visits:vec![Visit{resource_id:0,earliest:0,
                aimed:Some(-100),travel_time:2}]}).collect()};
        let result=solve_with_policy(&unavoidable,DelayCostType::Continuous,5.0,ThresholdPolicy::CloseUpper,|_,_,_|{}).unwrap();
        // Each train pays at least 100; three length-two visits must start
        // no earlier than 0,2,4, giving an exhaustive lower bound of 306.
        assert_eq!(result.cost,306);assert_eq!(result.status,"ok");
        assert_eq!(result.queries[0].target,305);assert_eq!(result.queries[0].outcome,"unsat");
        let improve=Problem{name:"close-upper-sat".into(),conflicts:vec![(0,0),(1,1)],trains:vec![
            Train{visits:vec![Visit{resource_id:0,earliest:0,aimed:Some(100),travel_time:4}]},
            Train{visits:vec![Visit{resource_id:0,earliest:0,aimed:Some(0),travel_time:1}]},
            Train{visits:vec![Visit{resource_id:1,earliest:200,aimed:Some(0),travel_time:1}]},
        ]};
        let result=solve_with_policy(&improve,DelayCostType::Continuous,5.0,ThresholdPolicy::CloseUpper,|_,_,_|{}).unwrap();
        assert_eq!(result.initial_ub,204);assert_eq!(result.cost,200);assert_eq!(result.status,"ok");
        assert_eq!(result.queries[0].target,203);assert_eq!(result.queries[0].outcome,"sat");
    }
    #[test]
    fn interval_search_handles_holes_boundaries_and_verified_improvements(){
        for lower in 0..15 {for upper in lower..30 {for optimum in lower..=upper {
            let mut s=SearchInterval::new(lower,upper).unwrap();let mut calls=0;
            while let Some(t)=s.target(){
                if t<optimum{s.unsat(t).unwrap();}else{s.sat(t,t).unwrap();}
                assert!(s.lower<=optimum && s.upper>=optimum);calls+=1;assert!(calls<=5);
            }
            assert_eq!(s.lower,optimum);
        }}}
        let mut s=SearchInterval::new(i32::MAX-4,i32::MAX).unwrap();
        assert_eq!(s.target(),Some(i32::MAX-3));s.sat(i32::MAX-3,i32::MAX-4).unwrap();
        assert_eq!(s.lower,s.upper);
    }
    #[test]
    fn interval_search_rejects_unproved_or_inconsistent_updates(){
        assert!(SearchInterval::new(-1,2).is_err());assert!(SearchInterval::new(3,2).is_err());
        let mut s=SearchInterval::new(2,10).unwrap();
        for (target,cost) in [(5,1),(5,6),(6,4)]{assert!(s.sat(target,cost).is_err());}
        assert!(s.unsat(6).is_err());assert_eq!((s.lower,s.upper),(2,10));
    }
    #[test]
    fn bound_search_matches_exhaustive_tiny_schedules_and_zero_cost(){
        for count in 1..=3 {
            let problem=Problem{name:"search-exhaustive".into(),conflicts:vec![(0,0)],
                trains:(0..count).map(|_|Train{visits:vec![Visit{resource_id:0,
                    earliest:0,aimed:Some(0),travel_time:2}]}).collect()};
            for objective in [DelayCostType::Continuous,DelayCostType::FiniteSteps123,DelayCostType::InfiniteSteps180]{
                let mut optimum=i32::MAX;
                for a in 0..=6 {for b in 0..=6 {for c in 0..=6 {
                    let schedule=[a,b,c][..count].iter().map(|&t|vec![t,t+2]).collect::<Vec<_>>();
                    if let Some(cost)=problem.verify_solution(&schedule,objective){optimum=optimum.min(cost);}
                }}}
                for policy in [ThresholdPolicy::Bisect,ThresholdPolicy::CloseUpper,ThresholdPolicy::Upper]{
                let result=solve_with_policy(&problem,objective,5.0,policy,|_,_,_|{}).unwrap();
                assert_eq!(result.status,"ok");assert_eq!(result.cost,optimum);
                assert_eq!(result.lb,result.ub);assert!(!result.uses_optimum_oracle);
                assert_eq!(problem.verify_solution(&result.solution,objective),Some(optimum));
                }
            }
        }
    }
    #[test]
    fn bound_search_improves_a_suboptimal_greedy_incumbent(){
        let problem=Problem{name:"greedy-is-suboptimal".into(),conflicts:vec![(0,0)],trains:vec![
            Train{visits:vec![Visit{resource_id:0,earliest:0,aimed:Some(100),travel_time:4}]},
            Train{visits:vec![Visit{resource_id:0,earliest:0,aimed:Some(0),travel_time:1}]},
        ]};
        for objective in [DelayCostType::Continuous,DelayCostType::FiniteSteps123,DelayCostType::InfiniteSteps180]{
            let result=solve(&problem,objective,5.0,|_,_,_|{}).unwrap();
            assert!(result.initial_ub>result.cost);assert_eq!(result.cost,0);
            assert_eq!(result.status,"ok");assert!(result.queries.iter().any(|q|q.outcome=="sat"));
        }
    }
    #[test]
    fn unary_gac_sessions_match_exhaustive_optima_across_objectives_and_policies() {
        let problem = Problem {
            name: "unary-gac-exhaustive".into(),
            conflicts: vec![(1, 1)],
            trains: [10, 9].into_iter().map(|travel_time| Train {
                visits: vec![Visit { resource_id: 1, earliest: 0, aimed: Some(0), travel_time }],
            }).collect(),
        };
        for objective in [
            DelayCostType::Continuous,
            DelayCostType::FiniteSteps123,
            DelayCostType::InfiniteSteps180,
        ] {
            let optimum = (0..=12)
                .flat_map(|a| (0..=12).map(move |b| (a, b)))
                .filter_map(|(a, b)| problem.verify_solution(&[vec![a, a + 10], vec![b, b + 9]], objective))
                .min()
                .unwrap();
            for session in [
                ThresholdSession::ReuseUnaryGac,
                ThresholdSession::ReuseUnaryGacBounds,
            ] {
                for policy in [
                    ThresholdPolicy::Upper,
                    ThresholdPolicy::Bisect,
                    ThresholdPolicy::CloseUpper,
                ] {
                    let r = solve_with_session(&problem, objective, 5.0, policy, 0.0, 0, session, |_, _, _| {})
                        .unwrap();
                    assert_eq!((r.status, r.lb, r.ub), ("ok", optimum, optimum));
                    assert_eq!(problem.verify_solution(&r.solution, objective), Some(optimum));
                    assert_eq!(r.sat_model_builds, usize::from(!r.queries.is_empty()));
                    if session == ThresholdSession::ReuseUnaryGacBounds {
                        assert!(r.pair_budget_lower.is_some());
                    } else {
                        assert!(r.pair_budget_lower.is_none());
                    }
                    for q in &r.queries {
                        assert_eq!(q.model_generation, Some(1));
                        assert_eq!(q.threshold_evidence["threshold_unary_mode"], "exact");
                        assert_eq!(q.threshold_evidence["threshold_unary_delta"], 1);
                        assert_eq!(q.threshold_evidence["maxsat_extract_initial_cost"], true);
                        assert!(!q.threshold_evidence.contains_key("threshold_pair_budget_rows"));
                        if session == ThresholdSession::ReuseUnaryGacBounds {
                            assert!(q.threshold_evidence.contains_key("threshold_bounds_early_unsat"));
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn unary_gac_coarse_mode_handles_large_continuous_capacity_and_rising_thresholds() {
        // Construct a Continuous problem whose greedy residual capacity exceeds 512
        // so both ReuseUnaryGac and ReuseUnaryGacBounds enter coarse unary mode
        // (delta > 1) alongside BinaryObjective and prove optimality across
        // rising thresholds (Bisect / CloseUpper) in a single SAT model.
        let problem = Problem {
            name: "unary-gac-coarse".into(),
            conflicts: vec![(1, 1)],
            trains: vec![
                Train {
                    visits: vec![Visit { resource_id: 1, earliest: 0, aimed: Some(0), travel_time: 700 }],
                },
                Train {
                    visits: vec![Visit { resource_id: 1, earliest: 0, aimed: Some(0), travel_time: 600 }],
                },
            ],
        };
        let optimum = 600;
        for session in [
            ThresholdSession::ReuseUnaryGac,
            ThresholdSession::ReuseUnaryGacBounds,
        ] {
            for policy in [ThresholdPolicy::Upper, ThresholdPolicy::Bisect, ThresholdPolicy::CloseUpper] {
                let r = solve_with_session(
                    &problem,
                    DelayCostType::Continuous,
                    5.0,
                    policy,
                    0.0,
                    0,
                    session,
                    |_, _, _| {},
                )
                .unwrap();
                assert_eq!((r.status, r.lb, r.ub), ("ok", optimum, optimum));
                assert_eq!(problem.verify_solution(&r.solution, DelayCostType::Continuous), Some(optimum));
                assert_eq!(r.sat_model_builds, usize::from(!r.queries.is_empty()));
                for q in &r.queries {
                    assert_eq!(q.model_generation, Some(1));
                    assert_eq!(q.threshold_evidence["threshold_unary_mode"], "coarse");
                    assert!(q.threshold_evidence["threshold_unary_delta"].as_u64().unwrap() >= 2);
                }
            }
        }
    }

    #[test]
    fn unary_gac_bounds_reuses_single_model_with_unavoidable_offset_and_rising_targets() {
        // Problem with positive chain_bound offset AND non-trivial pair conflict where
        // CloseUpper/Bisect refutes a low midpoint and then raises the target on the same model.
        let problem = Problem {
            name: "unary-gac-offset-rise".into(),
            conflicts: vec![(1, 1)],
            trains: vec![
                Train {
                    visits: vec![
                        Visit { resource_id: 0, earliest: 100, aimed: None, travel_time: 50 },
                        Visit { resource_id: 1, earliest: 0, aimed: Some(100), travel_time: 30 },
                    ],
                },
                Train {
                    visits: vec![
                        Visit { resource_id: 0, earliest: 100, aimed: None, travel_time: 50 },
                        Visit { resource_id: 1, earliest: 0, aimed: Some(100), travel_time: 20 },
                    ],
                },
                Train {
                    visits: vec![
                        Visit { resource_id: 0, earliest: 100, aimed: None, travel_time: 50 },
                        Visit { resource_id: 1, earliest: 0, aimed: Some(100), travel_time: 10 },
                    ],
                },
            ],
        };
        // Chain earliest at resource 1 is 150 for all 3 trains (aimed 100 => offset = 3 * 50 = 150).
        // Optimal ordering on resource 1 is shortest-first: 10, 20, 30 => delays 0, 10, 30 => extra 40, opt = 190.
        let optimum = 190;
        for session in [
            ThresholdSession::ReuseUnaryGac,
            ThresholdSession::ReuseUnaryGacBounds,
        ] {
            let r = solve_with_session(
                &problem,
                DelayCostType::Continuous,
                5.0,
                ThresholdPolicy::CloseUpper,
                0.0,
                0,
                session,
                |_, _, _| {},
            )
            .unwrap();
            assert_eq!((r.status, r.lb, r.ub), ("ok", optimum, optimum));
            assert_eq!(r.sat_model_builds, 1);
            assert!(r.queries.iter().all(|q| q.threshold_evidence["maxsat_initial_cost_offset"] == 150));
            assert!(r.queries.iter().all(|q| q.model_generation == Some(1)));
            assert!(r.queries.windows(2).any(|w| w[0].outcome == "unsat" && w[1].target > w[0].target));
        }
    }

    #[test]
    fn modulo_gac_bounds_handles_large_continuous_multi_train_carries_and_rising_targets() {
        // 3 trains on one resource with travel times 400, 300, 200 and offset 150.
        // Greedy order (400, 300, 200): delays (0, 400, 700) + offset 150 => initial_ub = 1250
        // (residual capacity = 1249 - 150 = 1099 > 512 => exact modulo mode, M = 34).
        // Optimal order (200, 300, 400): delays (0, 200, 500) + offset 150 => optimum = 850.
        // PairBudget matches (0, 1) with weight min(400, 300) = 300 => pair_budget_lower = 450.
        // CloseUpper starts at midpoint (450 + 1250 - 1)/2 = 849 (1 below opt 850!) -> UNSAT,
        // then raises target above 849 and closes exactly to 850 in a single SAT model!
        let problem = Problem {
            name: "modulo-gac-3trains".into(),
            conflicts: vec![(1, 1)],
            trains: [400, 300, 200]
                .into_iter()
                .map(|travel_time| Train {
                    visits: vec![
                        Visit { resource_id: 0, earliest: 100, aimed: None, travel_time: 50 },
                        Visit { resource_id: 1, earliest: 0, aimed: Some(100), travel_time },
                    ],
                })
                .collect(),
        };
        let optimum = 850;
        for policy in [
            ThresholdPolicy::Upper,
            ThresholdPolicy::Bisect,
            ThresholdPolicy::CloseUpper,
        ] {
            let r = solve_with_session(
                &problem,
                DelayCostType::Continuous,
                5.0,
                policy,
                0.0,
                0,
                ThresholdSession::ReuseModuloGacBounds,
                |_, _, _| {},
            )
            .unwrap();
            assert_eq!((r.status, r.lb, r.ub), ("ok", optimum, optimum));
            assert_eq!(
                problem.verify_solution(&r.solution, DelayCostType::Continuous),
                Some(optimum)
            );
            assert_eq!(r.sat_model_builds, 1);
            assert_eq!(r.pair_budget_lower, Some(450));
            for q in &r.queries {
                assert_eq!(q.model_generation, Some(1));
                assert_eq!(q.threshold_evidence["threshold_unary_mode"], "modulo");
                assert_eq!(q.threshold_evidence["threshold_unary_delta"], 34);
                assert_eq!(q.threshold_evidence["maxsat_initial_cost_offset"], 150);
            }
            if policy != ThresholdPolicy::Upper {
                assert!(r
                    .queries
                    .windows(2)
                    .any(|w| w[0].outcome == "unsat" && w[1].target > w[0].target));
            }
        }
    }

    #[test]
    fn modulo_gac_bounds_uses_exact_unary_mode_below_capacity_limit() {
        let problem = Problem {
            name: "modulo-exact-fallback".into(),
            conflicts: vec![(1, 1)],
            trains: [10, 9]
                .into_iter()
                .map(|travel_time| Train {
                    visits: vec![Visit { resource_id: 1, earliest: 0, aimed: Some(0), travel_time }],
                })
                .collect(),
        };
        for objective in [
            DelayCostType::Continuous,
            DelayCostType::FiniteSteps123,
            DelayCostType::InfiniteSteps180,
        ] {
            let optimum = (0..=12)
                .flat_map(|a| (0..=12).map(move |b| (a, b)))
                .filter_map(|(a, b)| {
                    problem.verify_solution(&[vec![a, a + 10], vec![b, b + 9]], objective)
                })
                .min()
                .unwrap();
            let r = solve_with_session(
                &problem,
                objective,
                5.0,
                ThresholdPolicy::CloseUpper,
                0.0,
                0,
                ThresholdSession::ReuseModuloGacBounds,
                |_, _, _| {},
            )
            .unwrap();
            assert_eq!((r.status, r.lb, r.ub), ("ok", optimum, optimum));
            assert_eq!(r.solver_name, "SAT-CloseUpper-ReuseModuloGacBounds");
            for q in &r.queries {
                assert_eq!(q.threshold_evidence["threshold_unary_mode"], "exact");
                assert_eq!(q.threshold_evidence["threshold_unary_delta"], 1);
            }
        }
    }

    #[test]
    fn radix3_gac_bounds_handles_large_continuous_multi_train_carries_and_rising_targets() {
        // Same 3-train problem (residual_cap = 1099 > 512 => exact radix3 mode, B = 11 since 10^3 < 1100 <= 11^3).
        let problem = Problem {
            name: "radix3-gac-3trains".into(),
            conflicts: vec![(1, 1)],
            trains: [400, 300, 200]
                .into_iter()
                .map(|travel_time| Train {
                    visits: vec![
                        Visit { resource_id: 0, earliest: 100, aimed: None, travel_time: 50 },
                        Visit { resource_id: 1, earliest: 0, aimed: Some(100), travel_time },
                    ],
                })
                .collect(),
        };
        let optimum = 850;
        for policy in [
            ThresholdPolicy::Upper,
            ThresholdPolicy::Bisect,
            ThresholdPolicy::CloseUpper,
        ] {
            let r = solve_with_session(
                &problem,
                DelayCostType::Continuous,
                5.0,
                policy,
                0.0,
                0,
                ThresholdSession::ReuseRadix3GacBounds,
                |_, _, _| {},
            )
            .unwrap();
            assert_eq!((r.status, r.lb, r.ub), ("ok", optimum, optimum));
            assert_eq!(
                problem.verify_solution(&r.solution, DelayCostType::Continuous),
                Some(optimum)
            );
            assert_eq!(r.sat_model_builds, 1);
            assert_eq!(r.pair_budget_lower, Some(450));
            for q in &r.queries {
                assert_eq!(q.model_generation, Some(1));
                assert_eq!(q.threshold_evidence["threshold_unary_mode"], "radix3");
                assert_eq!(q.threshold_evidence["threshold_unary_delta"], 11);
                assert_eq!(q.threshold_evidence["maxsat_initial_cost_offset"], 150);
            }
            if policy != ThresholdPolicy::Upper {
                assert!(r
                    .queries
                    .windows(2)
                    .any(|w| w[0].outcome == "unsat" && w[1].target > w[0].target));
            }
        }
    }

    #[test]
    fn radix3_gac_bounds_uses_exact_unary_mode_below_capacity_limit() {
        let problem = Problem {
            name: "radix3-exact-fallback".into(),
            conflicts: vec![(1, 1)],
            trains: [10, 9]
                .into_iter()
                .map(|travel_time| Train {
                    visits: vec![Visit { resource_id: 1, earliest: 0, aimed: Some(0), travel_time }],
                })
                .collect(),
        };
        for objective in [
            DelayCostType::Continuous,
            DelayCostType::FiniteSteps123,
            DelayCostType::InfiniteSteps180,
        ] {
            let optimum = (0..=12)
                .flat_map(|a| (0..=12).map(move |b| (a, b)))
                .filter_map(|(a, b)| {
                    problem.verify_solution(&[vec![a, a + 10], vec![b, b + 9]], objective)
                })
                .min()
                .unwrap();
            let r = solve_with_session(
                &problem,
                objective,
                5.0,
                ThresholdPolicy::CloseUpper,
                0.0,
                0,
                ThresholdSession::ReuseRadix3GacBounds,
                |_, _, _| {},
            )
            .unwrap();
            assert_eq!((r.status, r.lb, r.ub), ("ok", optimum, optimum));
            assert_eq!(r.solver_name, "SAT-CloseUpper-ReuseRadix3GacBounds");
            for q in &r.queries {
                assert_eq!(q.threshold_evidence["threshold_unary_mode"], "exact");
                assert_eq!(q.threshold_evidence["threshold_unary_delta"], 1);
            }
        }
    }

    #[test]
    fn bound_search_timeout_preserves_incumbent_and_never_claims_unknown_unsat(){
        let problem=Problem{name:"timeout".into(),conflicts:vec![(0,0)],
            trains:(0..3).map(|_|Train{visits:vec![Visit{resource_id:0,
                earliest:0,aimed:Some(0),travel_time:2}]}).collect()};
        let result=solve(&problem,DelayCostType::Continuous,f64::MIN_POSITIVE,|_,_,_|{}).unwrap();
        // If the input lower bound already equals the greedy UB, no query is
        // needed. Otherwise the expired budget must preserve both bounds.
        assert_eq!(result.status,"timeout");assert!(result.queries.is_empty());
        assert_eq!(result.lb,result.initial_lb);assert_eq!(result.ub,result.initial_ub);
        assert_eq!(problem.verify_solution(&result.solution,DelayCostType::Continuous),Some(result.ub));
    }
}
