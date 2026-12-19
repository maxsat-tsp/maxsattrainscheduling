#!/usr/bin/env python3
"""Run/audit autonomous SAT threshold search. Reference costs never reach the solver."""
from __future__ import annotations
import argparse
import json
import math
import os
from pathlib import Path
import resource
import subprocess
import time
import tarfile
import tempfile
from functools import lru_cache
from itertools import combinations

import diagnose_optimal_bounds as diagnostic
import extended_timeout_experiments as ex
import targeted_order_cycles as trial
import bound_quality

UNARY_GAC_SESSIONS = ('reuse-unary-gac', 'reuse-unary-gac-bounds', 'reuse-modulo-gac', 'reuse-modulo-gac-bounds', 'reuse-radix3-gac-bounds')
BOUNDS_SESSIONS = ('reuse-unary-gac-bounds', 'reuse-modulo-gac-bounds', 'reuse-radix3-gac-bounds')
OFFSET_SESSIONS = ('reuse-offset', 'reuse-offset-tree', *UNARY_GAC_SESSIONS)
REUSE_SESSIONS = ('reuse', *OFFSET_SESSIONS, 'reuse-seed', 'reuse-pair-budget', 'reuse-order-split',
                  'reuse-handoff-polish')
SESSIONS = ('restart', 'restart-assumptions', *REUSE_SESSIONS)
EXACT_UNARY_CAPACITY_LIMIT = 512
COARSE_UNARY_MAX_BUCKETS = 256


def radix3_base(capacity):
    target = capacity + 1
    b = 2
    while b * b * b < target:
        b += 1
    return b


def valid_session_policy(session, policy, polish_checks):
    return (policy in ('bisect', 'close-upper', 'upper') and session in SESSIONS
            and (session in ('restart', 'reuse', *UNARY_GAC_SESSIONS) or policy == 'upper'
                 or (session == 'reuse-order-split' and policy == 'close-upper'))
            and (session == 'restart' or polish_checks == 0))


def initial_lower(name,objective):
    total=0
    for train in ex.common.parse_txt_instance(name):
        following=None
        for visit in train:
            earliest=visit['earliest'] if following is None else max(visit['earliest'],following)
            if visit['aimed'] is not None:total+=ex.common.delay_cost(objective,earliest-visit['aimed'])
            following=earliest+visit['travel']
    return total


@lru_cache(maxsize=None)
def pair_budget_lower(name, objective):
    trains = ex.common.parse_txt_instance(name)
    earliest, uses = [], {}
    for i, train in enumerate(trains):
        times = []
        for j, visit in enumerate(train):
            start = visit['earliest']
            if j:
                start = max(start, times[-1] + train[j-1]['travel'])
            times.append(start)
            if visit['resource'] is not None:
                uses.setdefault(visit['resource'], []).append((i,j))
        earliest.append(times)

    def release(i, j):
        if j+1 < len(earliest[i]):
            return earliest[i][j+1]
        return earliest[i][j] + trains[i][j]['travel']

    def extra(i, j, t):
        increase = 0
        for start, visit in zip(earliest[i][j:], trains[i][j:]):
            t = max(t, start)
            aimed = visit['aimed']
            if aimed is not None:
                increase += ex.common.delay_cost(objective,t-aimed) - ex.common.delay_cost(objective,start-aimed)
            t += visit['travel']
        return increase

    weights = {}
    for visits in uses.values():
        for (i,j),(k,l) in combinations(visits,2):
            if i==k:
                continue
            # TXT instances use exclusive tracks and unshared station visits.
            weight = min(extra(i,j,release(k,l)),extra(k,l,release(i,j)))
            if weight:
                pair = (min(i,k),max(i,k))
                weights[pair] = max(weights.get(pair,0),weight)
    used = set()
    lower = initial_lower(name,objective)
    for (i,k), weight in sorted(weights.items(),key=lambda x:(-x[1],x[0])):
        if i not in used and k not in used:
            used.update((i,k))
            lower += weight
    return lower


def validate_schedule(name,objective,solution,cost):
    if type(cost) is not int or cost<0:raise ValueError('invalid schedule cost')
    errors=ex.common.independently_verify_solution(name,objective,dict(solution=solution,cost=cost))
    if errors:raise ValueError(str(errors))


def query_target(lower,upper,policy='bisect'):
    if policy not in ('bisect','close-upper','upper'):raise ValueError('unsupported threshold policy')
    if not 0<=lower<upper:raise ValueError('query interval is already closed or invalid')
    return upper-1 if policy=='upper' or (policy=='close-upper' and 100*(upper-lower)<=5*max(1,upper)) else lower+(upper-lower-1)//2


def replay_warmup(result,name,objective,cutoff,lower,upper):
    requested=result.get('rc2_warmup_seconds',0.0)
    if isinstance(requested,bool) or not isinstance(requested,(int,float)) or not math.isfinite(requested) or requested<0:
        raise ValueError('invalid RC2 warmup allocation')
    warm=result.get('warmup')
    if warm is None:
        if requested>0 and lower<upper and (result['total_time']<cutoff or result.get('queries')):
            raise ValueError('missing RC2 warmup evidence')
        return lower,upper,0.0,0
    if requested<=0:raise ValueError('unrequested RC2 warmup')
    budget=warm.get('budget_seconds');seconds=warm.get('seconds')
    if not isinstance(budget,(int,float)) or not math.isfinite(budget) or not 0<budget<=min(requested,cutoff)+1e-6:
        raise ValueError('RC2 warmup exceeds the shared budget')
    if not isinstance(seconds,(int,float)) or not math.isfinite(seconds) or not 0<=seconds<=result['total_time']+1e-6 or seconds>budget+0.5:
        raise ValueError('invalid RC2 warmup elapsed time')
    if (warm.get('lower_before'),warm.get('upper_before'))!=(lower,upper):raise ValueError('warmup starts from changed bounds')
    evidence=warm.get('evidence',{})
    required=dict(aglr_policy='legacy',maxsat_assumptions='legacy',maxsat_resource_orders=True,
        maxsat_order_transitivity=True,maxsat_sparse_costs=False,maxsat_objective_bound=False,
        maxsat_extract_initial_cost=False,maxsat_residual_hardening=False,maxsat_order_master=False,
        maxsat_core_minimize_checks=4,maxsat_core_minimize_conflicts=100,maxsat_core_exhaust_checks=4,
        maxsat_core_trim_checks=0,maxsat_am1_checks=0,maxsat_order_cycle_cuts=False,maxsat_order_path_cuts=False)
    if any(evidence.get(k)!=v for k,v in required.items()) or any(k.startswith('diagnostic_') for k in evidence):
        raise ValueError('wrong RC2 warmup method or oracle metadata')
    raw_lower=0;raw_upper=2**31-1;last_time=0.0
    checkpoints=warm.get('checkpoints')
    if not isinstance(checkpoints,list):raise ValueError('missing RC2 checkpoint ledger')
    for c in checkpoints:
        t=c.get('seconds');lo=c.get('lb');hi=c.get('ub')
        if not isinstance(t,(int,float)) or not math.isfinite(t) or not last_time<=t<=seconds+1e-6:
            raise ValueError('invalid RC2 checkpoint clock')
        if type(lo) is not int or type(hi) is not int or not raw_lower<=lo<=hi<=raw_upper:
            raise ValueError('RC2 checkpoint bounds are inconsistent')
        cost=c.get('cost');solution=c.get('solution')
        if cost is None:
            if solution is not None or hi!=raw_upper:raise ValueError('RC2 upper bound has no witness')
        else:
            validate_schedule(name,objective,solution,cost)
            if cost!=hi or hi>=raw_upper:raise ValueError('wrong RC2 incumbent checkpoint')
        raw_lower=lo;raw_upper=hi;last_time=t
    lower=max(lower,raw_lower);upper=min(upper,raw_upper)
    if (warm.get('lb'),warm.get('ub'))!=(lower,upper) or lower>upper:raise ValueError('warmup bounds do not replay')
    validate_schedule(name,objective,warm.get('solution'),upper)
    if warm.get('status')=='optimal':
        if lower!=upper or evidence.get('lb')!=upper or evidence.get('ub')!=upper:
            raise ValueError('RC2 did not prove its claimed optimum')
    elif warm.get('status')=='timeout':
        if seconds<budget-0.5:raise ValueError('RC2 warmup stopped prematurely')
    else:raise ValueError('unsupported RC2 warmup outcome')
    calls=warm.get('native_sat_calls')
    if type(calls) is not int or calls<0:raise ValueError('invalid RC2 call count')
    return lower,upper,seconds,calls


def check_order_split(name, query):
    evidence = query['threshold_evidence'].get('threshold_order_split')
    if not isinstance(evidence, dict) or set(evidence) != {'pair', 'events'}:
        raise ValueError('missing order split evidence')
    pair, events = evidence['pair'], evidence['events']
    budgeted = query.get('native_budgeted_calls')
    if (type(budgeted) is not int or not 0 <= budgeted <= query['native_sat_calls']
            or not isinstance(events, list) or any(not isinstance(event, str) for event in events)):
        raise ValueError('invalid order split counter or events')
    if pair is None and events == []:
        return False
    visits = [(train, visit['resource']) for train, route in enumerate(ex.common.parse_txt_instance(name))
              for visit in route]
    if (not isinstance(pair, list) or len(pair) != 2 or any(type(index) is not int for index in pair)
            or not 0 <= pair[0] < pair[1] < len(visits)):
        raise ValueError('invalid pair in order split')
    left, right = (visits[index] for index in pair)
    if left[0] == right[0] or left[1] is None or left[1] != right[1]:
        raise ValueError('order split pair does not use the same resource')
    paths = (('probe-unknown', 'first-unsat', 'second-unsat'),
             ('probe-unknown', 'first-unknown', 'second-unsat'),
             ('probe-unknown', 'first-unknown', 'second-unknown'),
             ('probe-unknown', 'core-global'),
             ('probe-unknown', 'first-unsat', 'core-global'),
             ('probe-unknown', 'first-unknown', 'core-global'))
    suffix = tuple(events)
    if not suffix or not any(path[:len(suffix)] == suffix for path in paths):
        raise ValueError('impossible order split event sequence')
    if budgeted < sum(event.endswith('-unknown') for event in events):
        raise ValueError('order split timeouts lack native calls')
    terminal_proof = events[-1] == 'core-global' or suffix == paths[0]
    fallback = suffix in paths[1:3]
    if ((terminal_proof and query['outcome'] != 'unsat') or
            (query['outcome'] == 'unsat' and not terminal_proof and not fallback)):
        raise ValueError('order split does not establish global UNSAT')
    return True


def replay_handoff_polish(result, name, objective, cutoff, lower, upper, spent):
    polish = result.get('handoff_polish')
    if result.get('threshold_session') != 'reuse-handoff-polish':
        if 'handoff_polish' in result:
            raise ValueError('unrequested polishing before the first SAT query')
        return upper, spent
    if polish is None:
        if lower < upper and (result['total_time'] < cutoff or result.get('queries')):
            raise ValueError('missing polishing before the first SAT query')
        return upper, spent
    source = result.get('warmup')
    schedule = result['initial_solution'] if source is None else source['solution']
    stats = polish['stats']
    if lower >= upper or stats['source_cost'] != upper or stats['source_solution'] != schedule:
        raise ValueError('handoff polish changed the source incumbent')
    checks, moves = stats['checks'], stats['accepted_moves']
    if (type(checks) is not int or type(moves) is not int or not 0 <= moves <= checks <= 4096
            or not lower <= polish['cost'] <= stats['retimed_cost'] <= upper):
        raise ValueError('handoff polish has inconsistent costs or move counts')
    seconds, inner_seconds = polish['seconds'], stats['seconds']
    if (type(seconds) not in (int, float) or type(inner_seconds) not in (int, float)
            or not 0 <= inner_seconds <= seconds <= min(5.0, cutoff - spent) + 0.05):
        raise ValueError('handoff polish exceeds its shared time budget')
    validate_schedule(name, objective, polish['solution'], polish['cost'])
    return polish['cost'], spent + seconds


def check_result(result,name,objective,cutoff,known_optimum=None):
    polish_checks=result.get('incumbent_polish_checks',0)
    if type(polish_checks) is not int or polish_checks<0:raise ValueError('invalid incumbent polish check limit')
    policy=result.get('threshold_policy','bisect')
    session=result.get('threshold_session','restart')
    solver={'bisect':'SAT-Bisect-Restart','close-upper':'SAT-CloseUpper-Restart','upper':'SAT-Upper-Restart'}.get(policy)
    if not valid_session_policy(session, policy, polish_checks):
        raise ValueError('invalid SAT threshold session')
    if session != 'restart':
        solver = {'reuse': 'SAT-Upper-Reuse', 'reuse-offset': 'SAT-Upper-ReuseOffset',
                  'reuse-offset-tree': 'SAT-Upper-ReuseOffsetTree',
                  'reuse-seed': 'SAT-Upper-ReuseSeed',
                  'reuse-pair-budget': 'SAT-Upper-ReusePairBudget',
                  'reuse-order-split': 'SAT-Upper-ReuseOrderSplit',
                  'reuse-handoff-polish': 'SAT-Upper-ReuseHandoffPolish',
                  'reuse-unary-gac': 'SAT-Upper-ReuseUnaryGac',
                  'reuse-unary-gac-bounds': 'SAT-Upper-ReuseUnaryGacBounds',
                  'reuse-modulo-gac': 'SAT-Upper-ReuseModuloGac',
                  'reuse-modulo-gac-bounds': 'SAT-Upper-ReuseModuloGacBounds',
                  'reuse-radix3-gac-bounds': 'SAT-Upper-ReuseRadix3GacBounds',
                  'restart-assumptions': 'SAT-Upper-RestartAssumptions'}[session]
        if session == 'reuse':
            solver = {'bisect':'SAT-Bisect-Reuse', 'close-upper':'SAT-CloseUpper-Reuse', 'upper':'SAT-Upper-Reuse'}[policy]
        if session == 'reuse-unary-gac':
            solver = {'bisect':'SAT-Bisect-ReuseUnaryGac', 'close-upper':'SAT-CloseUpper-ReuseUnaryGac', 'upper':'SAT-Upper-ReuseUnaryGac'}[policy]
        if session == 'reuse-unary-gac-bounds':
            solver = {'bisect':'SAT-Bisect-ReuseUnaryGacBounds', 'close-upper':'SAT-CloseUpper-ReuseUnaryGacBounds', 'upper':'SAT-Upper-ReuseUnaryGacBounds'}[policy]
        if session == 'reuse-modulo-gac':
            solver = {'bisect':'SAT-Bisect-ReuseModuloGac', 'close-upper':'SAT-CloseUpper-ReuseModuloGac', 'upper':'SAT-Upper-ReuseModuloGac'}[policy]
        if session == 'reuse-modulo-gac-bounds':
            solver = {'bisect':'SAT-Bisect-ReuseModuloGacBounds', 'close-upper':'SAT-CloseUpper-ReuseModuloGacBounds', 'upper':'SAT-Upper-ReuseModuloGacBounds'}[policy]
        if session == 'reuse-radix3-gac-bounds':
            solver = {'bisect':'SAT-Bisect-ReuseRadix3GacBounds', 'close-upper':'SAT-CloseUpper-ReuseRadix3GacBounds', 'upper':'SAT-Upper-ReuseRadix3GacBounds'}[policy]
        if session == 'reuse-order-split' and policy == 'close-upper':
            solver = 'SAT-CloseUpper-ReuseOrderSplit'
    requested=result.get('rc2_warmup_seconds',0)
    if isinstance(requested,bool) or not isinstance(requested,(int,float)) or not math.isfinite(requested) or requested<0:raise ValueError('invalid RC2 warmup allocation')
    if requested>0 and solver is not None:solver='RC2-Warm-'+solver
    if (solver is None or result.get('schema')!='sat-bound-search-v1' or result.get('solver_name')!=solver
            or result.get('uses_optimum_oracle') is not False or result.get('objective')!=objective):
        raise ValueError('wrong optimizer or oracle provenance')
    if result.get('maxsat_backend')!='minisat' or 'MiniSAT' not in result.get('maxsat_backend_signature',''):
        raise ValueError('wrong SAT backend')
    if result.get('timeout_seconds')!=cutoff:raise ValueError('wrong cutoff')
    seconds=result.get('total_time')
    if not isinstance(seconds,(float,int)) or not math.isfinite(seconds) or seconds<0:
        raise ValueError('invalid elapsed time')
    chain_bound=initial_lower(name,objective);lower=chain_bound;upper=result.get('initial_ub')
    if session in ('reuse-pair-budget', *BOUNDS_SESSIONS):
        lower=pair_budget_lower(name,objective)
        if type(result.get('pair_budget_lower')) is not int or result['pair_budget_lower']!=lower:
            raise ValueError('wrong train pair cost lower bound')
    elif 'pair_budget_lower' in result:
        raise ValueError('unrequested train pair cost lower bound')
    if result.get('initial_lb')!=lower:raise ValueError('initial LB differs from the input-only bound')
    validate_schedule(name,objective,result.get('initial_solution'),upper)
    if lower>upper:raise ValueError('initial bounds cross')
    lower,upper,spent,warm_calls=replay_warmup(result,name,objective,cutoff,lower,upper)
    if known_optimum is not None and not lower<=known_optimum<=upper:raise ValueError('RC2 warmup contradicts a known optimum')
    handoff_source_cost = upper
    upper,spent = replay_handoff_polish(result, name, objective, cutoff, lower, upper, spent)
    if known_optimum is not None and upper < known_optimum:
        raise ValueError('handoff polish contradicts a known optimum')
    handoff_cost = upper
    queries=result.get('queries');unknown=False;last_remaining=float('inf');trace=[]
    if not isinstance(queries,list):raise ValueError('missing query ledger')
    reuse = session in REUSE_SESSIONS
    expected_builds = min(1, len(queries)) if reuse else len(queries)
    if (session != 'restart' or 'sat_model_builds' in result) and (
            type(result.get('sat_model_builds')) is not int or result['sat_model_builds'] != expected_builds):
        raise ValueError('wrong SAT model build count')
    capacity = upper - 1
    model_size = (0, 0)
    encoding_seconds = 0.0
    seeded_points = None
    pair_rows = 0
    order_splits = 0
    unary_clauses = 0
    unary_vars = 0
    unary_mode = None
    unary_delta = None
    bounds_early_unsat = 0
    for index, q in enumerate(queries, 1):
        if unknown:raise ValueError('continued after UNKNOWN')
        if lower>=upper:raise ValueError('queried after the gap closed')
        target=query_target(lower,upper,policy)
        if (q.get('lower_before'),q.get('upper_before'),q.get('target'))!=(lower,upper,target):
            raise ValueError('threshold or pre-query interval changed')
        remaining=q.get('remaining_seconds');elapsed=q.get('seconds')
        if (not isinstance(remaining,(int,float)) or not math.isfinite(remaining) or remaining<=0
                or remaining>cutoff-spent+0.05 or remaining>=last_remaining):
            raise ValueError('per-instance time budget was reset or invalid')
        if not isinstance(elapsed,(int,float)) or not math.isfinite(elapsed) or elapsed<0:
            raise ValueError('invalid query time')
        spent+=elapsed;last_remaining=remaining
        evidence=q.get('threshold_evidence',{})
        if session == 'reuse-order-split':
            order_splits += check_order_split(name, q)
        elif q.get('native_budgeted_calls') != 0 or 'threshold_order_split' in evidence:
            raise ValueError('threshold decision used an unrequested conflict budget or order split')
        required=dict(threshold_target=target,maxsat_objective_bound=True,
            maxsat_resource_orders=True,maxsat_order_transitivity=True,maxsat_sparse_costs=False)
        if any(evidence.get(k)!=v for k,v in required.items()):raise ValueError('wrong fixed-bound query definition')
        if session != 'restart':
            generation = 1 if reuse else index
            if (q.get('model_generation') != generation or
                    evidence.get('threshold_budget_assumptions') is not True or
                    evidence.get('threshold_budget_capacity') != capacity):
                raise ValueError('wrong assumption budget or SAT model generation')
            size = (q.get('variables'), q.get('clauses'))
            if any(type(n) is not int or n < 0 for n in size) or (
                    reuse and any(n < old for n, old in zip(size, model_size))):
                raise ValueError('SAT model size decreased within a reused session')
            model_size = size
        if session in OFFSET_SESSIONS:
            offset = evidence.get('maxsat_initial_cost_offset')
            residual = evidence.get('threshold_residual_target')
            if (evidence.get('maxsat_extract_initial_cost') is not True
                    or type(offset) is not int or offset != chain_bound
                    or type(residual) is not int or residual != target-offset or residual < 0):
                raise ValueError('incorrect input-only objective offset or residual target')
        elif (evidence.get('maxsat_extract_initial_cost', False) is not False
              or evidence.get('maxsat_initial_cost_offset', 0) != 0
              or 'threshold_residual_target' in evidence):
            raise ValueError('unrequested threshold cost offset')
        if session == 'reuse-offset-tree':
            t = evidence.get('threshold_objective_encoding_seconds')
            if (evidence.get('threshold_objective_encoding') != 'balanced-tree'
                    or type(t) not in (float,int) or not math.isfinite(t)
                    or not 0 <= t - encoding_seconds <= elapsed + 0.05):
                raise ValueError('invalid balanced objective encoding evidence')
            encoding_seconds = t
        elif 'threshold_objective_encoding' in evidence or 'threshold_objective_encoding_seconds' in evidence:
            raise ValueError('unrequested balanced objective encoding')
        if session == 'reuse-seed':
            points = evidence.get('threshold_seeded_points')
            if (type(points) is not int or not 0 < points <= q['variables']
                    or type(evidence.get('threshold_seed_cost')) is not int
                    or evidence['threshold_seed_cost'] != capacity + 1
                    or (seeded_points is not None and seeded_points != points)):
                raise ValueError('wrong incumbent seed or inconsistent initial point count')
            seeded_points = points
        elif 'threshold_seed_cost' in evidence or 'threshold_seeded_points' in evidence:
            raise ValueError('unrequested incumbent seeding')
        if session=='reuse-pair-budget':
            rows=evidence.get('threshold_pair_budget_rows')
            if (type(rows) is not int or not pair_rows<=rows<=q['clauses']
                    or evidence.get('threshold_pair_budget_lower')!=result['pair_budget_lower']):
                raise ValueError('wrong train pair budget evidence')
            pair_rows=rows
        elif 'threshold_pair_budget_rows' in evidence or 'threshold_pair_budget_lower' in evidence:
            raise ValueError('unrequested train pair budget evidence')
        if session in UNARY_GAC_SESSIONS:
            residual_cap = capacity - chain_bound
            if residual_cap <= EXACT_UNARY_CAPACITY_LIMIT:
                expected_mode = 'exact'
                expected_delta = 1
            elif session in ('reuse-modulo-gac', 'reuse-modulo-gac-bounds'):
                expected_mode = 'modulo'
                expected_delta = max(2, math.isqrt(residual_cap) + 1)
            elif session == 'reuse-radix3-gac-bounds':
                expected_mode = 'radix3'
                expected_delta = radix3_base(residual_cap)
            else:
                expected_mode = 'coarse'
                expected_delta = (residual_cap + COARSE_UNARY_MAX_BUCKETS - 1) // COARSE_UNARY_MAX_BUCKETS
            u_clauses = evidence.get('threshold_unary_clauses')
            u_vars = evidence.get('threshold_unary_vars')
            if (evidence.get('threshold_unary_mode') != expected_mode
                    or type(evidence.get('threshold_unary_delta')) is not int
                    or evidence.get('threshold_unary_delta') != expected_delta
                    or type(u_clauses) is not int or not unary_clauses <= u_clauses <= q['clauses']
                    or type(u_vars) is not int or not unary_vars <= u_vars <= q['variables']):
                raise ValueError('wrong unary GAC objective evidence')
            unary_mode = expected_mode
            unary_delta = expected_delta
            unary_clauses = u_clauses
            unary_vars = u_vars
        elif any(k.startswith('threshold_unary_') for k in evidence):
            raise ValueError('unrequested unary GAC objective evidence')
        answer=q.get('outcome')
        sat_calls = q.get('native_sat_calls')
        if type(sat_calls) is not int or sat_calls < 0:
            raise ValueError('invalid native SAT call count')
        early_unsat_hit = False
        if session in BOUNDS_SESSIONS:
            early = evidence.get('threshold_bounds_early_unsat')
            ub_a = evidence.get('threshold_bounds_ub_assumptions')
            lb_a = evidence.get('threshold_bounds_lb_assumptions')
            ord_a = evidence.get('threshold_bounds_order_assumptions')
            if (type(early) is not int or not 0 <= early - bounds_early_unsat <= 1
                    or any(type(v) is not int or v < 0 for v in (ub_a, lb_a, ord_a))):
                raise ValueError('wrong threshold bounds evidence')
            if early > bounds_early_unsat:
                if answer != 'unsat' or sat_calls != 0:
                    raise ValueError('wrong threshold bounds early-unsat evidence')
                early_unsat_hit = True
            bounds_early_unsat = early
        elif any(k.startswith('threshold_bounds_') for k in evidence):
            raise ValueError('unrequested threshold bounds evidence')
        if any(k.startswith('diagnostic_') for k in evidence):raise ValueError('diagnostic oracle metadata leaked into optimizer')
        polish=q.get('polish')
        if polish is not None and (answer!='sat' or polish_checks==0):
            raise ValueError('unrequested polishing or polishing without a SAT witness')
        if answer=='sat':
            cost=q.get('cost');validate_schedule(name,objective,q.get('solution'),cost)
            if not lower<=cost<=target:raise ValueError('SAT schedule does not fit its threshold')
            if evidence.get('threshold_outcome')!='sat':raise ValueError('SAT outcome missing')
            if polish_checks>0:
                if not isinstance(polish,dict):raise ValueError('missing incumbent polishing evidence')
                before=polish.get('source_cost');retimed=polish.get('retimed_cost')
                validate_schedule(name,objective,polish.get('source_solution'),before)
                if type(retimed) is not int or not cost<=retimed<=before<=target:
                    raise ValueError('polishing worsened the incumbent or changed the SAT threshold')
                checks=polish.get('checks');moves=polish.get('accepted_moves');t=polish.get('seconds')
                if type(checks) is not int or type(moves) is not int or not 0<=moves<=checks<=polish_checks:
                    raise ValueError('polishing exceeds its check limit')
                if isinstance(t,bool) or not isinstance(t,(int,float)) or not math.isfinite(t) or not 0<=t<=elapsed:
                    raise ValueError('polishing time is outside the shared query budget')
            upper=cost
        elif answer=='unsat':
            if evidence.get('threshold_outcome')!='unsat' or q.get('cost') is not None or q.get('solution') is not None:
                raise ValueError('UNSAT evidence is invalid')
            if not early_unsat_hit and sat_calls < 1:
                raise ValueError('UNSAT decision reported zero SAT calls without early bound refutation')
            if known_optimum is not None and target>=known_optimum:
                raise ValueError('UNSAT contradicts an independently proved reference optimum')
            lower=target+1
        elif answer=='unknown':
            if q.get('cost') is not None or q.get('solution') is not None:
                raise ValueError('UNKNOWN cannot update an incumbent')
            unknown=True
        else:raise ValueError('unsupported decision result')
        if answer!='unknown' and evidence.get('maxsat_core_literals')!=0:
            raise ValueError('threshold decision entered RC2 core optimization')
        trace.append(dict(query=q,lb=lower,ub=upper))
    if spent>seconds+0.1:raise ValueError('query times exceed the global elapsed time')
    validate_schedule(name,objective,result.get('solution'),result.get('cost'))
    if (result.get('lb'),result.get('ub'),result.get('cost'))!=(lower,upper,upper):
        raise ValueError('reported final bounds do not replay from the proofs')
    if known_optimum is not None and not lower<=known_optimum<=upper:
        raise ValueError('bounds contradict the reference optimum')
    status=result.get('status')
    if status=='ok':
        if lower!=upper or unknown or seconds>cutoff:raise ValueError('unproved or late optimum')
    elif status=='timeout':
        if seconds<cutoff-0.5:raise ValueError('premature timeout')
    else:raise ValueError('fatal optimizer status: '+str(status))
    record = dict(objective=objective,name=name,status=status,proven=status=='ok',seconds=seconds,
        lb=lower,ub=upper,cost=upper,queries=len(queries),sat_calls=warm_calls+sum(q['native_sat_calls'] for q in queries),
        threshold_policy=policy,rc2_warmup_seconds=result.get('rc2_warmup_seconds',0),incumbent_polish_checks=polish_checks,
        threshold_session=session,sat_model_builds=expected_builds,
        first_query_outcome=queries[0]['outcome'] if queries else None,
        first_query_seconds=queries[0]['seconds'] if queries else None,
        later_query_seconds=sum(q['seconds'] for q in queries[1:]))
    if session == 'reuse-offset-tree':
        record.update(objective_encoding_seconds=encoding_seconds,
            threshold_sat_seconds=sum(q['native_sat_seconds'] for q in queries))
    if session == 'reuse-seed':
        record['seeded_points'] = seeded_points
    if session == 'reuse-pair-budget':
        record.update(pair_budget_lower=result['pair_budget_lower'],pair_budget_rows=pair_rows)
    if session == 'reuse-order-split':
        record.update(order_splits=order_splits, budgeted_calls=sum(q['native_budgeted_calls'] for q in queries))
    if session == 'reuse-handoff-polish' and result.get('handoff_polish') is not None:
        record.update(handoff_source_cost=handoff_source_cost, handoff_cost=handoff_cost,
                      handoff_polish_seconds=result['handoff_polish']['seconds'])
    if session in UNARY_GAC_SESSIONS:
        record.update(unary_mode=unary_mode, unary_delta=unary_delta,
                      unary_clauses=unary_clauses, unary_vars=unary_vars)
    if session in BOUNDS_SESSIONS:
        record.update(pair_budget_lower=result['pair_budget_lower'],
                      bounds_early_unsat=bounds_early_unsat)
    return record,trace


def reference_costs(reference,diagnostic_root):
    costs={(r['objective'],r['name']):r['cost'] for r in
        json.load(open(reference/'full_audit.json'))['case_bounds'] if r['proven']}
    if diagnostic_root is not None:
        report=diagnostic.audit(diagnostic_root/'trial',reference)
        if not report['complete']:raise ValueError('V39 is not complete')
        for row in json.load(open(diagnostic_root/'trial/manifest.json'))['oracles']:
            costs[row['objective'],row['name']]=row['optimum']
    return costs


def tasks_for(reference):
    _,selection,_=trial.load_reference(reference)
    # The same method is run on every unresolved pair. Promising cont cases
    # come first so a controlled round can expose a gain early.
    pairs=[(o,n) for o in ('cont','infsteps180','finsteps123') for n in selection[o]]
    priority={('cont','origA8'):0,('cont','stationA1'):1,('cont','stationA2'):2}
    return sorted(pairs,key=lambda p:(priority.get(p,3),pairs.index(p)))


def hard_tasks(reference,extras=(),baseline=None):
    existing=tasks_for(reference) if baseline is None else [(r['objective'],r['name']) for r in baseline if not r['proven']]
    extras=[tuple(p) for p in extras]
    if len(extras)!=len(set(extras)) or any(p in existing or p[0] not in ex.audit.OBJECTIVES or p[1] not in ex.common.EXPECTED_NAMES for p in extras):
        raise ValueError('extra cases must be distinct supported pairs outside the original hard set')
    return extras+existing


def selected_hard_tasks(manifest, reference, baseline):
    eligible = hard_tasks(reference, manifest.get('extra_instances', ()),
                          baseline if manifest.get('selection_archive') else None)
    if 'hard_pairs' not in manifest:
        return eligible
    selected = [tuple(pair) for pair in manifest['hard_pairs']]
    if not selected or len(selected) != len(set(selected)) or not set(selected) <= set(eligible):
        raise ValueError('screening pairs must be distinct unresolved reference pairs')
    return selected


@lru_cache(maxsize=4)
def _selection_records(path,digest,reference,diagnostic_root,reference_digest):
    """Reaudit a frozen previous full run once per archive/reference hash."""
    with tempfile.TemporaryDirectory(prefix='search-selection-') as folder:
        root=Path(folder)
        with tarfile.open(path) as archive:
            for member in archive.getmembers():
                dest=(root/member.name).resolve()
                if root.resolve() not in dest.parents or member.issym() or member.islnk():raise ValueError('unsafe selection archive')
            archive.extractall(root)
        hm=json.loads((root/'hard/manifest.json').read_text());fm=json.loads((root/'followup/manifest.json').read_text())
        same_method(hm,fm)
        hard=audit(root/'hard',reference,diagnostic_root);follow=audit(root/'followup',reference,diagnostic_root)
        older,_=baseline_for_manifest(hm,reference,diagnostic_root)
        records,_=bound_quality.combine_full(hard,follow,older)
        return records,'SAT search '+hm['commit'][:7]+' full'+str(hm['timeout_seconds'])


def same_method(a,b):
    keys=('commit','binary_sha256','build_manifest_sha256','dataset_sha256','timeout_seconds','ram_kb','cpu_affinity')
    if any(a[k]!=b[k] for k in keys) or any(a.get(k,d)!=b.get(k,d) for k,d in
            [('threshold_policy','bisect'),('rc2_warmup_seconds',0),('incumbent_polish_checks',0),
             ('threshold_session','restart'),('selection_archive',None),('selection_archive_sha256',None),
             ('cutoff_replay',None),('cutoff_replay_sha256',None),('hard_pairs',None)]):
        raise ValueError('full evaluation mixes methods, selection sources or resource limits')


def cutoff_replay(manifest):
    if 'cutoff_replay' not in manifest:
        return None
    path = (ex.REPO / manifest['cutoff_replay']).resolve()
    if ex.REPO.resolve() not in path.parents or ex.focus.sha(path) != manifest['cutoff_replay_sha256']:
        raise ValueError('cutoff replay is outside the repo or changed')
    hashes = json.loads((path.parent / 'archive_hashes.json').read_text())
    data = json.loads(path.read_text())
    if (hashes.get(path.name) != manifest['cutoff_replay_sha256'] or data['audit_passed'] is not True
            or data['dataset_sha256'] != ex.focus.dataset_hash()
            or data['timeout_seconds'] != manifest['timeout_seconds'] or data['sat_method'] != 'V45'
            or data['summary']['SAT']['complete'] is not True):
        raise ValueError('cutoff replay has mismatched or incomplete SAT evidence')
    return data


def baseline_for_manifest(manifest,reference,diagnostic_root):
    relative=manifest.get('selection_archive')
    if relative is None:
        if 'cutoff_replay' in manifest:
            raise ValueError('cutoff replay requires the full selection archive')
        return json.loads((reference/'full_audit.json').read_text())['case_bounds'],'V17 full300'
    path=(ex.REPO/relative).resolve()
    if ex.REPO.resolve() not in path.parents or not path.is_file() or ex.focus.sha(path)!=manifest.get('selection_archive_sha256'):
        raise ValueError('selection archive is missing, outside the repo or changed')
    older, label = _selection_records(path,manifest['selection_archive_sha256'],reference,diagnostic_root,
        (ex.focus.sha(reference/'manifest.json'),ex.focus.sha(reference/'full_audit.json'),ex.focus.dataset_hash()))
    replay = cutoff_replay(manifest)
    if replay is None:
        return older, label
    tail = replay['measurements']['SAT']
    by_pair = {(row['objective'], row['name']): row for row in tail}
    if (len(by_pair) != len(tail) or set(by_pair) != {(r['objective'], r['name']) for r in older if not r['proven']}
            or any(r['threshold_session'] != 'reuse' or r['repeat'] != 0 for r in tail)):
        raise ValueError('cutoff replay differs from the unresolved selection archive pairs')
    combined = [by_pair.get((r['objective'], r['name']), r) for r in older]
    if sum(r['proven'] for r in combined) != replay['summary']['SAT']['proven']:
        raise ValueError('cutoff replay does not reproduce the SAT coverage')
    return combined, f"V45 full{manifest['timeout_seconds']}"


def audit_case(case,manifest,objective,name,repeat,known_optimum):
    result=case/'result.json'
    launch=json.load(open(case/'launch.json'))
    expected=dict(binary_sha256=manifest['binary_sha256'],commit=manifest['commit'],
        objective=objective,name=name,repeat=repeat,timeout=manifest['timeout_seconds'],
        ram_kb=manifest['ram_kb'],instance_sha256=ex.focus.sha(ex.common.instance_path(name)))
    if 'threshold_policy' in manifest:expected['threshold_policy']=manifest['threshold_policy']
    if 'rc2_warmup_seconds' in manifest:expected['rc2_warmup_seconds']=manifest['rc2_warmup_seconds']
    if 'incumbent_polish_checks' in manifest:expected['incumbent_polish_checks']=manifest['incumbent_polish_checks']
    if 'threshold_session' in manifest:expected['threshold_session']=manifest['threshold_session']
    if launch!=expected:raise ValueError('launch provenance changed')
    done=json.load(open(case/'completion.json'))
    if done.get('returncode')!=0 or done.get('result_sha256')!=ex.focus.sha(result):
        raise ValueError('failed process or changed result')
    if done.get('trace_sha256')!=ex.focus.sha(case/'result.trace.jsonl'):raise ValueError('trace changed')
    row,trace=check_result(json.load(open(result)),name,objective,manifest['timeout_seconds'],known_optimum)
    if row['threshold_policy']!=manifest.get('threshold_policy','bisect'):raise ValueError('query policy differs from campaign')
    if row['rc2_warmup_seconds']!=manifest.get('rc2_warmup_seconds',0):raise ValueError('warmup allocation differs from campaign')
    if row['incumbent_polish_checks']!=manifest.get('incumbent_polish_checks',0):raise ValueError('polish check limit differs from campaign')
    if row['threshold_session']!=manifest.get('threshold_session','restart'):raise ValueError('SAT session differs from campaign')
    if trace!=[json.loads(line) for line in (case/'result.trace.jsonl').read_text().splitlines()]:
        raise ValueError('progress trace does not match replayed results')
    return dict(row,repeat=repeat)


def audit(root,reference,diagnostic_root=None):
    manifest=json.loads((root/'manifest.json').read_text(encoding='utf-8'))
    if manifest.get('schema')!='sat-bound-search-campaign-v1' or manifest.get('uses_optimum_oracle') is not False:
        raise ValueError('invalid campaign definition or oracle provenance')
    if manifest['dataset_sha256']!=ex.focus.dataset_hash():raise ValueError('dataset changed')
    if manifest['reference_manifest_sha256']!=ex.focus.sha(reference/'manifest.json'):
        raise ValueError('reference changed')
    build=json.loads((root/'build_manifest.json').read_text(encoding='utf-8'))
    if (ex.focus.sha(root/'build_manifest.json')!=manifest['build_manifest_sha256']
            or build['git_commit']!=manifest['commit'] or build['binary_sha256']!=manifest['binary_sha256']):
        raise ValueError('build evidence differs from the locked source/binary')
    keys=[(t['objective'],t['name'],t['repeat']) for t in manifest['tasks']]
    if len(keys)!=len(set(keys)):raise ValueError('duplicate campaign tasks')
    baseline,_=baseline_for_manifest(manifest,reference,diagnostic_root)
    selected=selected_hard_tasks(manifest,reference,baseline)
    if manifest.get('followup') is None and keys!=[(o,n,0) for o,n in selected]:
        raise ValueError('hard-set selection differs from the unresolved reference pairs')
    known=reference_costs(reference,diagnostic_root)
    known.update({(r['objective'],r['name']):r['cost'] for r in baseline if r['proven']})
    replay = cutoff_replay(manifest)
    if replay is not None:
        for key, cost in replay['verified_optima'].items():
            pair = tuple(key.split('/'))
            if pair in known and known[pair] != cost:
                raise ValueError('audited reference optima disagree')
            known[pair] = cost
    records=[]
    for task in manifest['tasks']:
        objective,name,repeat=task['objective'],task['name'],task['repeat']
        case=root/'cases'/objective/name/str(repeat);result=case/'result.json'
        if not result.exists():continue
        records.append(audit_case(case,manifest,objective,name,repeat,known.get((objective,name))))
    hard={(r['objective'],r['name']) for r in baseline if not r['proven']}
    quality=bound_quality.summarize([dict(r,bounds_verified=True) for r in records if r['repeat']==0])
    return dict(schema='sat-bound-search-audit-v1',audit_passed=True,complete=len(records)==len(manifest['tasks']),
        completed_runs=len(records),expected_runs=len(manifest['tasks']),records=records,
        newly_solved=[r for r in records if r['proven'] and r['repeat']==0 and
                      (r['objective'],r['name']) in hard],
        evaluation_priorities=list(bound_quality.PRIORITIES),bound_quality=quality,
        bound_quality_scope='completed nonrepeat cases in this phase; confirmations are separate',
        submission_passed=False,scope='selected pairs only; full coverage requires regression')


def run_case(binary,cutoff,ram_kb,commit,case,objective,name,repeat,policy=None,warmup=None,polish_checks=None,session=None):
    case.mkdir(parents=True,exist_ok=True)
    if (case/'result.json').exists():return
    if (case/'launch.json').exists():raise ValueError('interrupted case needs review; never overwrite it')
    launch=dict(binary_sha256=ex.focus.sha(binary),commit=commit,objective=objective,
        name=name,repeat=repeat,timeout=cutoff,ram_kb=ram_kb,instance_sha256=ex.focus.sha(ex.common.instance_path(name)))
    if policy is not None:launch['threshold_policy']=policy
    if warmup is not None:launch['rc2_warmup_seconds']=warmup
    if polish_checks is not None:launch['incumbent_polish_checks']=polish_checks
    if session is not None:launch['threshold_session']=session
    ex.save(case/'launch.json',launch)
    def limits():resource.setrlimit(resource.RLIMIT_AS,(ram_kb*1024,ram_kb*1024))
    command=[str(binary.resolve()),'--instance',str(ex.common.instance_path(name)),
        '--objective',objective,'--timeout',str(cutoff),'--output',str(case/'result.json')]
    if policy is not None:command+=['--threshold-policy',policy]
    if warmup is not None:command+=['--rc2-warmup-seconds',str(warmup)]
    if polish_checks is not None:command+=['--incumbent-polish-checks',str(polish_checks)]
    if session is not None:command+=['--threshold-session',session]
    with (case/'stdout.log').open('w') as out,(case/'stderr.log').open('w') as err:
        result=subprocess.run(command,cwd=ex.REPO,stdout=out,stderr=err,preexec_fn=limits,timeout=cutoff+45)
    ex.save(case/'completion.json',dict(returncode=result.returncode,
        result_sha256=ex.focus.sha(case/'result.json'),trace_sha256=ex.focus.sha(case/'result.trace.jsonl')))


def run(args):
    session = getattr(args, 'threshold_session', None)
    source,_,_=trial.load_reference(args.reference)
    cutoff = getattr(args, 'timeout', None) or source['timeout_seconds']
    selection = dict(timeout_seconds=cutoff, extra_instances=args.extra_instance)
    for key in ('selection_archive', 'cutoff_replay'):
        source_path = getattr(args, key)
        if source_path is not None:
            path = source_path.resolve()
            if ex.REPO.resolve() not in path.parents:
                raise ValueError('use a committed selection input inside the repo')
            selection[key] = str(path.relative_to(ex.REPO))
            selection[key + '_sha256'] = ex.focus.sha(path)
    if args.hard_pair:
        selection['hard_pairs'] = args.hard_pair
    baseline,_=baseline_for_manifest(selection,args.reference,args.diagnostic_root)
    tasks=[dict(objective=o,name=n,repeat=0) for o,n in selected_hard_tasks(selection,args.reference,baseline)]
    if args.followup is not None:
        previous=audit(args.followup,args.reference,args.diagnostic_root)
        if not previous['complete'] or not previous['newly_solved']:raise ValueError('followup needs an audited complete gain')
        tasks=[dict(objective=r['objective'],name=r['name'],repeat=i) for r in previous['newly_solved'] for i in (1,2,3)]
        previous_manifest=json.loads((args.followup/'manifest.json').read_text())
        if any(previous_manifest.get(k)!=selection.get(k) for k in ('selection_archive','selection_archive_sha256')):
            raise ValueError('followup changed the selection source')
        old=baseline
        measured={(r['objective'],r['name']) for r in previous['records'] if not r['repeat']}
        tasks += [dict(objective=r['objective'],name=r['name'],repeat=0) for r in old
                  if (r['objective'],r['name']) not in measured]
    commit=subprocess.check_output(['git','rev-parse','HEAD'],cwd=ex.REPO,text=True).strip()
    if subprocess.check_output(['git','status','--porcelain','--untracked-files=all'],cwd=ex.REPO).strip():
        raise ValueError('commit the search before running')
    build=json.load(open(args.build_manifest))
    if build['git_commit']!=commit or build['binary_sha256']!=ex.focus.sha(args.binary):raise ValueError('build mismatch')
    root=args.results.resolve();root.mkdir(parents=True,exist_ok=True)
    manifest=dict(schema='sat-bound-search-campaign-v1',commit=commit,binary_sha256=ex.focus.sha(args.binary),
        build_manifest_sha256=ex.focus.sha(args.build_manifest),dataset_sha256=ex.focus.dataset_hash(),
        reference_manifest_sha256=ex.focus.sha(args.reference/'manifest.json'),tasks=tasks,
        ram_kb=source['ram_kb'],cpu_affinity=sorted(os.sched_getaffinity(0)),
        source_script_sha256=ex.focus.sha(Path(__file__)),followup=str(args.followup) if args.followup else None,
        uses_optimum_oracle=False,threshold_policy=args.threshold_policy,rc2_warmup_seconds=args.rc2_warmup_seconds,incumbent_polish_checks=args.incumbent_polish_checks,**selection)
    if session is not None:manifest['threshold_session']=session
    if args.followup is not None:same_method(previous_manifest,manifest)
    if (root/'manifest.json').exists() and json.load(open(root/'manifest.json'))!=manifest:raise ValueError('unsafe resume')
    ex.save(root/'manifest.json',manifest);(root/'build_manifest.json').write_bytes(args.build_manifest.read_bytes())
    deadline=time.monotonic()+args.round_seconds
    for task in tasks:
        o,n,i=task['objective'],task['name'],task['repeat'];case=root/'cases'/o/n/str(i)
        if not (case/'result.json').exists() and deadline-time.monotonic()<cutoff+60:break
        print(f'SAT search ({args.threshold_policy}, {session or "restart"}) {o}/{n} repeat={i}',flush=True)
        run_case(args.binary,cutoff,source['ram_kb'],commit,case,o,n,i,args.threshold_policy,args.rc2_warmup_seconds,args.incumbent_polish_checks,session)
        report=audit(root,args.reference,args.diagnostic_root);ex.save(root/'audit.json',report)
        if args.followup is not None and i > 0:
            confirmed = next(r for r in report['records'] if (r['objective'], r['name'], r['repeat']) == (o, n, i))
            original_cost = next(r['cost'] for r in previous['newly_solved'] if (r['objective'],r['name']) == (o,n))
            if not confirmed['proven'] or confirmed['cost'] != original_cost:
                ex.save(root/'followup_stopped.json',dict(reason='a newly solved pair did not repeat',objective=o,name=n,repeat=i))
                break
    ex.save(root/'audit.json',audit(root,args.reference,args.diagnostic_root))


def main():
    p=argparse.ArgumentParser(description=__doc__);p.add_argument('action',choices=['run','audit'])
    p.add_argument('--reference',type=Path,required=True);p.add_argument('--results',type=Path,required=True)
    p.add_argument('--diagnostic-root',type=Path);p.add_argument('--binary',type=Path)
    p.add_argument('--build-manifest',type=Path);p.add_argument('--followup',type=Path)
    p.add_argument('--threshold-policy',choices=['bisect','close-upper','upper'],default='bisect')
    p.add_argument('--extra-instance',nargs=2,action='append',default=[],metavar=('OBJECTIVE','NAME'))
    p.add_argument('--rc2-warmup-seconds',type=float,default=0)
    p.add_argument('--incumbent-polish-checks',type=int,default=0)
    p.add_argument('--threshold-session',choices=SESSIONS)
    p.add_argument('--timeout', type=int, choices=(300,600,1200,2400), help='override the measured cutoff')
    p.add_argument('--selection-archive',type=Path,help='audited previous full search; test only its unresolved pairs')
    p.add_argument('--cutoff-replay', type=Path, help='audited V45 cutoff extension for updating the selection archive')
    p.add_argument('--hard-pair', nargs=2, action='append', default=[], metavar=('OBJECTIVE','NAME'),
                   help='screen specific unresolved pairs in the given order')
    p.add_argument('--round-seconds',type=int,default=18000);a=p.parse_args()
    if a.action=='audit':print(json.dumps(audit(a.results,a.reference,a.diagnostic_root),indent=2));return
    if a.binary is None or a.build_manifest is None or not 0<a.round_seconds<=21600 or not math.isfinite(a.rc2_warmup_seconds) or a.rc2_warmup_seconds<0 or a.incumbent_polish_checks<0:p.error('missing build or invalid round/warmup budget')
    if not valid_session_policy(a.threshold_session or 'restart', a.threshold_policy, a.incumbent_polish_checks):
        p.error('unsupported threshold policy or polishing for this session')
    try:run(a)
    except BaseException as error:
        if a.results.exists():ex.save(a.results/'failure.json',dict(error=str(error) or type(error).__name__))
        raise


if __name__=='__main__':main()
