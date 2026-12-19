"""Run with unpacked COR exhibits and the instances folder at 0b65aa2b."""
import csv, re, sys, statistics as st
from collections import Counter
from pathlib import Path
book, instances = map(Path, sys.argv[1:])
def rows(file):
    with (book/file).open() as f:
        return list(csv.DictReader(f))
def base(name):
    return re.search(r'[AB]\d+$', name).group()
def gap(r):
    return 100*(1-int(r['lb'])/int(r['ub']))
s=rows('supplementary.csv')
cases=rows('case_records.csv')
assert len(cases)==len(set((r['method'],r['name'],r['objective'],r['repeat']) for r in cases))==1152
assert len(s)==len(set((r['kind'],r['method'],r['name'],r['objective']) for r in s))==50
assert all(0<=int(r['lb'])<=int(r['ub']) for r in cases+s)
primary=[r for r in cases if r['repeat']=='0']
print("SAT unique rows",len(cases),"primary",len(primary),"supplement",len(s))
for method in sorted(set(r['method'] for r in primary)):
    g=[r for r in primary if r['method']==method]
    assert len(g)==216
    print(method, sum(r['proven']=='True' for r in g),round(st.mean(float(r['seconds']) if r['proven']=='True' else 4800 for r in g),2))
def pairs(method):
    return {(r['name'],r['objective']):r for r in s if r['kind']=='paired' and r['method']==method}
a,b=pairs('adaptive'),pairs('binary')
assert a.keys()==b.keys() and len(a)==16
assert all(a[k][f]==b[k][f] for k in a for f in ('L','U','first'))
for limit in [1200,2400]:
    def solved(d):
        return {k for k in d if d[k]['status']=='ok' and float(d[k]['seconds'])<=limit}
    x,y=solved(a),solved(b)
    print(limit,len(x),len(y),"additional",sorted(Counter(base(k[0]) for k in x-y).items()),"lost",y-x)
print('16 pairs',Counter(base(k[0]) for k in a))
for d in (a,b):
    print('jointly solved',len(x&y),'median incl init',st.median(float(d[k]['seconds']) for k in x&y))
for kind,group in [('primary',primary),('paired',list(a.values())),('rss',[r for r in s if r['kind']=='rss'])]:
    g=[gap(r) for r in group if r['objective']=='cont' and r['name'] in ['stationA11','stationA12'] and r['method'] in ('INC-Mod','adaptive')]
    assert len(g)==2
    print(kind,g,st.mean(g))
rosters={}
# Bound each train's last entry after subtracting unavoidable costs of other trains.
# Backpropagate to the exit of each exclusive track and compare only with
# earliest entries on the same track on another train. The final station
# can be entered immediately after the last traversal (no station conflict).
bounds={'cont':{},'infsteps180':{}}
for prefix,folder in [('orig','original'),('track','addtracktime'),('station','addstationtime')]:
    for p in sorted((instances/folder).glob('Instance[AB]*.txt')):
        bi=base(p.stem)
        tr={}
        tracks={}
        for l in p.read_text().splitlines():
            if l.startswith('TrainId='):
                i=int(l.split()[0].split('=')[1])
                assert i not in tr
                tr[i]=[]
                tracks[i]=[]
            elif 'AimedDepartureTime=' in l:
                tracks[i].append(l.split()[0])
                tr[i].append(tuple(map(int,re.findall(r'=(\-?\d+)',l)[:4])))
        if prefix=='orig':rosters[bi]=set(tr)
        if set(tr)!=rosters[bi]:
            print(prefix,bi,'original',len(rosters[bi]),'current',len(tr),'missing',rosters[bi]-set(tr),'added',set(tr)-rosters[bi])
        for obj,scale in (('cont',1),('infsteps180',180)):
            U,=[int(r['ub']) for r in primary if r['name']==prefix+bi and r['objective']==obj and r['method']=='INC-Mod']
            early={}
            penalties={}
            for i,t in tr.items():
                e=[]
                for j,(_,wait,release,run) in enumerate(t):
                    e.append(max(release,e[-1]+t[j-1][3]+wait) if j else release)
                early[i]=e
                penalties[i]=(max(0,e[-1]-t[-1][0])+scale-1)//scale
            slack=U-sum(penalties.values())
            assert slack>=0
            first={}
            for i,seq in tracks.items():
                for j,track in enumerate(seq):
                    first.setdefault(track,[]).append((i,early[i][j]))
            # Manuscript Eq. on pair extras. Select disjoint pairs excluding i.
            # At any track j, a delay in excess of route slack propagates to the last entry.
            times={}
            for i,t in tr.items():
                latest=early[i][-1]
                for j in reversed(range(len(t))):
                    times[i,j]=latest
                    if j: latest-=t[j][1]+t[j-1][3]
            def extra(i,j,after):
                delayed=early[i][-1]+max(0,after-times[i,j])
                return (max(0,delayed-tr[i][-1][0])+scale-1)//scale-penalties[i]
            by_track={}
            for i,seq in tracks.items():
                for j,track in enumerate(seq):
                    by_track.setdefault(track,[]).append((i,j))
            edges={}
            for visits in by_track.values():
                for i,j in visits:
                    for u,v in visits:
                        if i>=u: continue
                        cost=min(extra(i,j,early[u][v]+tr[u][v][3]),extra(u,v,early[i][j]+tr[i][j][3]))
                        if cost: edges[i,u]=max(cost,edges.get((i,u),0))
            order=sorted(edges,key=edges.get,reverse=True)
            def exclude(i):
                total=0
                used={i}
                for u,v in order:
                    if u not in used and v not in used:
                        used.update((u,v))
                        total+=edges[u,v]
                return total
            bound=0
            for i,t in tr.items():
                entry=t[-1][0]+scale*(slack+penalties[i]-exclude(i))
                for j in reversed(range(len(t))):
                    exit_time=entry+t[j][3]
                    assert entry>=early[i][j]
                    for other,lo in first[tracks[i][j]]:
                        if other!=i:
                            bound=max(bound,exit_time-lo)
                    if j: entry-=t[j][1]+t[j-1][3]
            bounds[obj][prefix+bi]=bound
for obj,d in bounds.items():
    assert len(d)==72
    print(obj,'max sufficient bound',max(d.values()),'exceeding 43200',[(k,v) for k,v in d.items() if v>43200], 'station A11 A12',d['stationA11'],d['stationA12'])
assert all(max(d.values())<=43200 for d in bounds.values())
assert Counter(base(k[0]) for k in x-y)=={'A8':2,'A11':3,'A12':3} and not y-x
assert len(set(base(k[0]) for k in a))==8 and sum(base(k[0]).startswith('B') for k in a)==1
