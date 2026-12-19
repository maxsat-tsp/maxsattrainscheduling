"""Run with exhibits, instances and results/sat_research at 0b65aa2b."""
import sys, csv, json, tarfile
from pathlib import Path
from itertools import combinations
from collections import defaultdict
book,inputs,raw=map(Path,sys.argv[1:])
with (book/'case_records.csv').open() as f:
    rows=[r for r in csv.DictReader(f) if r['method']=='INC-Mod' and r['repeat']=='0']
assert len(rows)==216
out=[]
with tarfile.open(next(raw.glob('v55a*/complete_snapshot.tar.gz'))) as tar:
    for r in rows:
        name,obj=r['name'],r['objective']
        path=r['source'].split('/',1)[1]
        data=json.load(tar.extractfile(path))
        prefix=next(p for p in ['orig','station','track'] if name.startswith(p))
        folder=dict(orig='original',station='addstationtime',track='addtracktime')[prefix]
        lines=(inputs/folder/('Instance'+name[len(prefix):]+'.txt')).read_text().splitlines()
        trains=[]
        for line in lines:
            fields=line.split()
            if not fields:continue
            if fields[0].startswith('TrainId='):trains.append([])
            else:
                assert [x.split('=')[0] for x in fields[2:6]]==['AimedDepartureTime','WaitTime','BaseTime','RunTime']
                trains[-1].append((fields[0],*(int(x.split('=')[1]) for x in fields[2:6])))
        assert len(trains)==len(data['solution'])
        usage=defaultdict(list)
        cost=delay=sep=0
        for i,(t,tm) in enumerate(zip(trains,data['solution'])):
            assert len(tm)==2*len(t)+2 and tm[-1]>=tm[-2]
            for j,(track,aimed,wait,release,run) in enumerate(t):
                st,entry,exit_time=tm[j*2:j*2+3]
                assert st>=(release-wait if j==0 else t[j-1][3]+t[j-1][4])
                assert entry>=max(st+wait,release) and exit_time>=entry+run
                usage[track].append((i,entry,exit_time))
            d=max(0,entry-aimed)
            delay=max(d,delay)
            cost+=dict(cont=d,infsteps180=(d+179)//180,finsteps123=sum(d>x for x in (0,180,360)))[obj]
        for uses in usage.values():
            for (i,a,b),(j,c,d) in combinations(uses,2):
                if i==j:continue
                assert b<=c or d<=a
                sep=max(sep,b-c,d-a)
        assert cost==int(r['ub'])==data['ub']
        if obj=='finsteps123':
            assert cost==int(r['lb']) and delay<=43200
        assert sep<=43200
        out.append((obj,name,cost,delay,sep))
for obj in ['cont','infsteps180','finsteps123']:
    group=[item for item in out if item[0]==obj]
    print(obj,len(group),'maximum delay',max(x[3] for x in group),'maximum track separation',max(x[4] for x in group))
