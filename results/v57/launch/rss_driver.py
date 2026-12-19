"""COR supplementary campaign. Use from the repository root on Linux."""
import csv, datetime, fcntl, hashlib, json, os, platform, resource, subprocess, sys, time
from pathlib import Path
import run_sat_bound_search as audit

ROOT = Path('results/sat_research/v57_cor_20261218')
PROJECTS = Path.home()/'projects'
CUTOFF, RAM, CPUS = 2400, 6000000, [0,1,4,5]
MEM = {
    'INC-Mod': ('v55a-modulo-nobounds','reuse-modulo-gac','9de093b9e1958094399f36a212fa2e46db87a62227d2f2683c3eaf42bb193d50'),
    'INC-Mod+B': ('v55-modulo-gac','reuse-modulo-gac-bounds','80c3638faa35fbb886c1865decc737d719e5aed6cef57199d45a0e42c21a65fd'),
    'INC-Radix3': ('v56-radix3-gac','reuse-radix3-gac-bounds','a070597c0aa5251177bf90a3c6abd8267f79c19bf9b8913d6430fa87dd20ffec')
}
SESSIONS = {'binary':'reuse-offset','adaptive':'reuse-modulo-gac'}
def plan(kind):
    if kind=='rss':
        for i,n in enumerate(('trackA8','stationA8','trackA11','trackA12','stationA11','stationA12')):
            for j in range(3):
                yield 'cont', n, list(MEM)[(i+j)%3]
    elif kind=='paired':
        for i,p in enumerate(sorted((ROOT/'handoff').glob('*/*.json'))):
            for m in list(SESSIONS)[::1 if i%2==0 else -1]:
                yield p.parent.name,p.stem,m
    else:
        raise ValueError(kind)

def require(condition, message):
    if not condition:
        raise ValueError(message)

def sha(p):
    return hashlib.sha256(p.read_bytes()).hexdigest()

def read(p):
    return json.loads(p.read_text())

def write(p,d):
    tmp=p.with_suffix('.tmp')
    tmp.write_text(json.dumps(d,indent=2,allow_nan=False)+'\n')
    tmp.replace(p)

def now():
    return datetime.datetime.now(datetime.timezone.utc).isoformat()

def run(kind,o,n,m):
    case=ROOT/kind/o/n/m
    path=audit.ex.common.instance_path(n)
    extra=[]
    if kind=='rss':
        version,session,digest=MEM[m]
        binary=PROJECTS/('sat-bound-search-'+version)/'results/aglr'/('sat-bound-search-'+version.split('-')[0]+'-20261212')/'solver/sat_bound_search'
    else:
        session=SESSIONS[m]
        binary=ROOT/'cor_replay'
        digest=(ROOT/'replay.sha256').read_text().split()[0]
        handoff=ROOT/'handoff'/o/(n+'.json')
        extra=['--handoff',str(handoff)]
    require(sha(binary)==digest,'wrong executable')
    result=case/'result.json'
    trace=case/'result.trace.jsonl'
    cmd=[str(binary),'--instance',str(path),'--objective',o,'--timeout',str(CUTOFF),
         '--threshold-policy','close-upper','--threshold-session',session,
         '--rc2-warmup-seconds','60','--incumbent-polish-checks','0','--output',str(result)]+extra
    if not (case/'completion.json').exists():
        case.mkdir(parents=True,exist_ok=False)
        write(case/'launch.json',dict(command=cmd,started=now(),system=platform.uname()._asdict(),
              cpus=CPUS,ram_kb=RAM,binary_sha256=digest,instance_sha256=sha(path),
              handoff_sha256=sha(handoff) if extra else None,load=os.getloadavg()))
        print(now(),'start',kind,o,n,m,flush=True)
        def limits():
            resource.setrlimit(resource.RLIMIT_AS,(RAM*1024,RAM*1024))
            os.setsid()
        with (case/'stdout.log').open('w') as out,(case/'stderr.log').open('w') as err:
            proc=subprocess.Popen(['/usr/bin/time','-f','%M %U %S %e %x','-o',str(case/'usage')]+cmd,
                                  stdout=out,stderr=err,preexec_fn=limits,env=dict(os.environ,LC_ALL='C'))
            try:
                rc=proc.wait(timeout=CUTOFF+45)
            except subprocess.TimeoutExpired:
                os.killpg(proc.pid,9)
                proc.wait()
                raise
        require(rc==0,'solver failed '+str(case))
        write(case/'completion.json',dict(ended=now(),rc=rc,load=os.getloadavg(),
              hashes={p.name:sha(p) for p in (case/'launch.json',result,trace,case/'usage')}))
    return verify(case,kind,o,n,m)

def verify(case,kind,o,n,m):
    done=read(case/'completion.json')
    require(done['rc']==0 and set(done['hashes'])=={'result.json','result.trace.jsonl','usage','launch.json'}
            and all(sha(case/k)==v for k,v in done['hashes'].items()),'changed record')
    launch=read(case/'launch.json')
    r=read(case/'result.json')
    require(launch['cpus']==CPUS and launch['ram_kb']==RAM and launch['system']['system']=='Linux'
            and launch['instance_sha256']==sha(audit.ex.common.instance_path(n)),'setup')
    if kind=='rss':
        _,session,digest=MEM[m]
        require(launch['binary_sha256']==digest and not launch['handoff_sha256'],'original binary')
    else:
        session=SESSIONS[m]
        h=ROOT/'handoff'/o/(n+'.json')
        require(launch['binary_sha256']==(ROOT/'replay.sha256').read_text().split()[0]
                and sha(h)==launch['handoff_sha256'],'replay provenance')
        init=read(h)
        require(all(r[k]==init[k] for k in ('initial_lb','initial_ub','initial_solution','warmup'))
                and r['replay_budget']==init['remaining_seconds']
                and abs(r['total_time']-(CUTOFF-r['replay_budget']+r['replay_seconds']))<1e-6
                and r['queries'][0]['remaining_seconds']<=r['replay_budget']+1e-6,'shared start')
    row,trace=audit.check_result(r,n,o,CUTOFF)
    require(trace==[json.loads(line) for line in (case/'result.trace.jsonl').read_text().splitlines()],'trace')
    require(row['threshold_session']==session and row['threshold_policy']=='close-upper'
            and row['rc2_warmup_seconds']==60 and row['incumbent_polish_checks']==0,'settings')
    rss,user,system,wall,rc=(case/'usage').read_text().split()
    require(int(rss)>0 and int(rc)==0 and abs(float(wall)-r.get('replay_seconds',row['seconds']))<45,'usage')
    return dict(kind=kind,method=m,objective=o,name=n,lb=row['lb'],ub=row['ub'],status=row['status'],
                seconds=row['seconds'],wall=float(wall),cpu=float(user)+float(system),
                rss_kib=int(rss),queries=row['queries'],mode=row.get('unary_mode','binary'),
                L=r['warmup']['lb'],U=r['warmup']['ub'],first=r['queries'][0]['target'])

def campaign(kind):
    jobs=list(plan(kind))
    require(len(set(jobs))==len(jobs)==(18 if kind=='rss' else 32),'wrong sample')
    with (ROOT/'campaign.lock').open('a') as lock:
        fcntl.flock(lock,fcntl.LOCK_EX)
        require(sorted(os.sched_getaffinity(0))==CPUS,'cpu affinity')
        rows=[]
        for job in jobs:
            row=run(kind,*job)
            rows.append(row)
            write(ROOT/(kind+'.json'),rows)
            print(now(),len(rows),row,flush=True)
        print(now(),kind,'COMPLETE',flush=True)

if __name__=='__main__':
    campaign(sys.argv[1])
