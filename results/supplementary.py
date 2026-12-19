"""Recreate the supplementary COR tables from the audited 50-run export."""
import csv
import json
import re
from pathlib import Path
from statistics import mean, median

HERE=Path(__file__).resolve().parent
methods=('INC-Radix3','INC-Mod+B','INC-Mod')
groups=(('infsteps180','Rounded','Unary',4),('cont','Linear','Modulo',12))
names=('trackA8','stationA8','trackA11','trackA12','stationA11','stationA12')

def load():
    data=json.loads((HERE/'cor_results.json').read_text())['runs']
    selected={k for k,v in data['INC-Mod'].items() if v['queries']}
    expected={('paired',k,m) for k in selected for m in ('binary','adaptive')}
    expected.update(('rss',k,m) for k in selected if k.startswith('cont/') and not data['INC-Bin'][k]['proven'] for m in methods)
    rows={}
    with (HERE/'supplementary.csv').open() as f:
        for r in csv.DictReader(f):
            for x in ('lb','ub','L','U','first','rss_kib','queries'):
                r[x]=int(r[x])
            for x in ('seconds','cpu','wall'):
                r[x]=float(r[x])
            k=r['objective']+'/'+r['name']
            key=(r['kind'],k,r['method'])
            if key in rows or key not in expected:
                raise ValueError(key)
            assert r['rss_kib']>0 and r['queries']>0 and r['L']<=r['lb']<=r['ub']<=r['U']
            assert (r['status']=='ok' and r['lb']==r['ub'] and 0<r['seconds']<=2400) or (
                r['status']=='timeout' and 2399.5<=r['seconds']<2445)
            if r['kind']=='paired':
                v=data['INC-Mod'][k]
                assert (r['L'],r['U'])==(v['handoff_lb'],v['handoff_ub'])
                assert r['mode']==('binary' if r['method']=='binary' else v['mode'])
                assert r['first']==(r['U']-1 if 100*(r['U']-r['L'])<=5*r['U'] else (r['U']+r['L']-1)//2)
            rows[key]=r
    if set(rows)!=expected or len(rows)!=50:
        raise ValueError('The export must contain all 32 paired and 18 RSS observations.')
    return rows

def render(rows, report):
    detail=[]
    summary=[]
    for o,label,mode,n in groups:
        keys=sorted((k for kind,k,m in rows if kind=='paired' and k.startswith(o+'/') and m=='binary'),
                    key=lambda k: (k.rstrip('0123456789'), int(re.search(r'\d+$',k).group())))
        assert len(keys)==n
        detail.append(r'\multicolumn{6}{@{}l}{\emph{'+label+' delay ('+mode.lower()+r')}} \\')
        pairs=[[rows['paired',k,m] for m in ('binary','adaptive')] for k in keys]
        both=[p for p in pairs if all(r['status']=='ok' for r in p)]
        counts=[sum(r['status']=='ok' for r in col) for col in zip(*pairs)]
        par=[mean(r['seconds'] if r['status']=='ok' else 4800 for r in col) for col in zip(*pairs)]
        report[label]=dict(solved=counts,par2=par,both=len(both),
            median_joint=[median(r['seconds'] for r in col) for col in zip(*both)])
        summary.append(' & '.join([label,mode]+
            [(r'\bfseries ' if c==max(counts) and max(counts)>min(counts) else '')+f'{c}/{n}' for c in counts]+
            [(r'\bfseries ' if v==min(par) and max(par)>min(par) else '')+f'{v:.2f}' for v in par])+r' \\')
        for k,p in zip(keys,pairs):
            def result(r):
                if r['status']=='ok':
                    return f"{r['seconds']:.2f}"
                return r'\multicolumn{1}{c}{--}'
            def gap(r):
                return f"{100*(r['ub']-r['lb'])/r['ub']:.2f}"
            detail.append(' & '.join([r'\texttt{'+k.split('/')[1]+'}',str(p[0]['first'])]+
                         [result(r) for r in p]+[gap(r) for r in p])+r' \\')
        if o=='infsteps180':
            detail.append(r'\addlinespace[3pt]')
    rss={m:[rows['rss','cont/'+n,m]['rss_kib']/1024 for n in names] for m in methods}
    report['peak_MiB']={m:dict(median=median(v),minimum=min(v),maximum=max(v)) for m,v in rss.items()}
    memory=[]
    for i,n in enumerate(names):
        memory.append(' & '.join([r'\texttt{'+n+'}']+[f'{rss[m][i]:.1f}' for m in methods])+r' \\')
    memory.append(r'\midrule')
    memory.append(' & '.join(['Median']+[f'{median(v):.1f}' for v in rss.values()])+r' \\')
    for name,lines in [('encodingRows',detail),('memoryRows',memory),('controlRows',summary)]:
        yield r'\newcommand{' + chr(92) + name+'}{%\n'+'\n'.join(lines)+'\n}\n'


if __name__=='__main__':
    report={}
    tex=''.join(render(load(),report))
    (HERE/'supplementary_rows.tex').write_text(tex)
    (HERE/'supplementary_stats.json').write_text(json.dumps(report,indent=2)+'\n')
