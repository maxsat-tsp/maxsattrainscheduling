"""Rebuild the auxiliary validation CSVs from the export and raw runs. Python 3.9+."""
import argparse, csv, hashlib, json, statistics as st, tarfile, re
from pathlib import Path
from collections import Counter

parser = argparse.ArgumentParser()
parser.add_argument('package', type=Path, help='extracted reproduction package')
parser.add_argument('raw', type=Path, help='results/sat_research at 0b65aa2')
args=parser.parse_args()
out=Path(__file__).resolve().parent
def read(p):
    with p.open(newline='') as f: return list(csv.DictReader(f))
def write(p,rows):
    with (out/p).open('w',newline='') as f:
        w=csv.DictWriter(f,fieldnames=rows[0].keys())
        w.writeheader()
        w.writerows(rows)
def proven(row):
    return row['proven']=='True'
def par2(rows):
    return st.mean(float(r['seconds']) if proven(r) else 4800 for r in rows)
def sha(x):
    return hashlib.sha256(x).hexdigest()

rows=read(args.package/'case_records.csv')
r={(s['method'],s['repeat'],s['objective']+'/'+s['name']):s for s in rows}
assert len(r)==len(rows)
methods=['INC-Radix3','INC-Mod+B','INC-Mod']
allkeys=sorted({k for m,t,k in r if t=='0'})
hard=sorted(k for k in allkeys if proven(r['INC-Mod','0',k]) and not proven(r['INC-Bin','0',k]))
six=[k for k in allkeys if k.startswith('cont/') and not proven(r['INC-Bin','0',k])]
assert len(allkeys)==216 and len(hard)==7 and len(six)==6
sensitivity=[]
a2={(q['method'],q['cutoff_s']):q for q in read(args.package/'tableA2.csv')}
for m in methods:
    for t in '0123':
        sample=[r[m,t if k in hard else '0',k] for k in allkeys]
        row=dict(method=m,seven_case_set=t,par2_seconds=round(par2(sample),6))
        for cutoff in [300,600,1200,2400]:
            n=sum(proven(x) and float(x['seconds'])<=cutoff for x in sample)
            assert n==int(a2[m,str(cutoff)]['primary' if t=='0' else 'repeat'+t])
            row['solved_'+str(cutoff)]=n
        sensitivity.append(row)
scores={q['method']:q for q in read(args.package/'tableA2_par2.csv')}
for q in sensitivity:
    key='primary' if q['seven_case_set']=='0' else 'repeat'+q['seven_case_set']
    assert scores[q['method']][key]==format(q['par2_seconds'],'.2f')
write('sensitivity.csv',sensitivity)
print('PAR-2',[(m,[round(x['par2_seconds'],2) for x in sensitivity if x['method']==m]) for m in methods])
for m in methods:
    avg=st.mean(float(r[m,t,k]['seconds']) for k in hard for t in '0123')
    print(m, '7-case mean', avg)
diff=[st.mean(float(r['INC-Mod+B',t,k]['seconds'])-float(r['INC-Mod',t,k]['seconds']) for t in '0123') for k in hard]
print('differences',list(zip(hard,diff)),sum(x for x in diff if x<0), sum(x for x in diff if x>0))
base=[k for k in allkeys if int(r['INC-Mod','0',k]['queries'])>0]
for m in ['INC-Bin','INC-Coarse']+methods:
    assert base==[k for k in allkeys if int(r[m,'0',k]['queries'])>0]
    print(m, 'same handoff bounds as Mod',sum(all(r[m,'0',k][f]==r['INC-Mod','0',k][f] for f in ['handoff_lb','handoff_ub']) for k in base),'of',len(base))
print(Counter((s['init'],s['mode'],s['proven']) for s in rows if s['method']=='INC-Mod' and s['repeat']=='0'))
summary=[]
for m,ver in zip(methods,['v56','v55','v55a']):
    path,=args.raw.glob(ver+'_*/complete_snapshot.tar.gz')
    assert sha(path.read_bytes())==json.loads((path.parent/'archive_hashes.json').read_text())[path.name]
    obs=[]; commits=set(); resource_keys=set()
    with tarfile.open(path) as archive:
        def extract(name):return archive.extractfile(name).read()
        for k in six:
            s=r[m,'0',k]
            name=s['source'].split('/',1)[1]
            raw=extract(name)
            assert sha(raw)==json.loads(extract(name.replace('result.json','completion.json')))['result_sha256']
            j=json.loads(raw)
            launch=json.loads(extract(name.replace('result.json','launch.json')))
            commits.add(launch['commit'])
            resource_keys.update(x for x in re.findall(r'"([^"\s]+)"\s*:',raw.decode()) if re.search(r'memory|peak|rss|cpu_time|user_time|system_time|propagations|decisions',x))
            q=j['queries']
            e=q[-1]['threshold_evidence']
            assert len(q)==int(s['queries']) and int(s['clauses'])==e['threshold_unary_clauses']
            obs.append(dict(method=m,case=k,revision=launch['commit'],objective_clauses=e['threshold_unary_clauses'],
                            objective_vars=e['threshold_unary_vars'],queries=len(q),native_calls=sum(t['native_sat_calls'] for t in q),
                            native_seconds=round(sum(t['native_sat_seconds'] for t in q),6),last_target=q[-1]['target'],
                            solved=proven(s),handoff_lb=s['handoff_lb'],handoff_ub=s['handoff_ub']))
    print(m,commits,'resource fields',resource_keys)
    print('medians',[(f,st.median(x[f] for x in obs)) for f in ['objective_clauses','objective_vars','queries','native_calls','native_seconds']])
    summary.extend(obs)
write('six_linear.csv',summary)
inst=read(out/'instances.csv')
assert len(inst)==72
for group in ['A','B','all']:
    data=[q for q in inst if group=='all' or q['line']==group]
    print(group,[(f,min(int(q[f]) for q in data),max(int(q[f]) for q in data)) for f in list(inst[0])[3:]])
    print('negative release, target, either',*[sum(any(int(q[f])<0 for f in which) for q in data) for which in [('min_release',),('min_target',),('min_release','min_target')]])
