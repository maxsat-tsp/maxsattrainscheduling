"""Check the benchmark byte contents and archived campaign settings."""
from collections import Counter
from pathlib import Path
from hashlib import sha256
import json
import re
import sys
import tarfile

repo = Path(sys.argv[1]).resolve()
raw = repo/'results/sat_research'
def archive(prefix, filename='complete_snapshot.tar.gz'):
    path, = raw.glob(prefix + '_*/' + filename)
    hashes = json.loads((path.parent/'archive_hashes.json').read_text())
    assert sha256(path.read_bytes()).hexdigest() == hashes[filename]
    return tarfile.open(path)

dataset = sha256()
for prefix, folder in [('orig','original'),('track','addtracktime'),('station','addstationtime')]:
    for line in 'AB':
        for number in range(1,13):
            name = f'{line}{number}'
            data = (repo/'instances'/folder/f'Instance{name}.txt').read_bytes()
            dataset.update(f'{prefix}{name}:{sha256(data).hexdigest()}'.encode())
digest = dataset.hexdigest()
print('72 TXT files', digest)
for campaign in ('v45_long600','v54b','v55','v55a','v56'):
    with archive(campaign) as tar:
        for phase in ('hard','followup'):
            assert json.load(tar.extractfile(phase+'/manifest.json'))['dataset_sha256']==digest
        print(campaign, 'hard and followup match')

coefficients = dict(trackA11=166645, trackA12=176302, stationA11=185827, stationA12=195784)
executables = {}
for campaign, filename in [('v47_cutoff1200','completed_snapshot.tar.gz'),('v49_cutoff2400','blocked_snapshot.tar.gz')]:
    with archive(campaign,filename) as tar:
        manifest = json.load(tar.extractfile('manifest.json'))
        assert manifest['dataset_sha256']==digest
        assert manifest['threads_milp']==4 and manifest['ram_kb']==6000000
        for method, key in [('BigM-Gurobi','ddd'),('BigM-CPLEX','BigM-CPLEX')]:
            binary = manifest['binaries'][key]
            assert binary == executables.setdefault(method,binary)
            reused = manifest['methods'][method]['reused']
            assert len(reused)==len(set((r['name'],r['objective']) for r in reused))==208
            assert all(r['proven'] for r in reused)
            print(campaign,method,binary,sorted(Counter(int(r['timeout_seconds']) for r in reused).items()))
        for name,expected in coefficients.items():
            for obj in ('cont','infsteps180'):
                folder = f'{obj}/{name}'
                lp = tar.extractfile(f'cases/BigM-CPLEX/{folder}/model.lp').read().decode()
                assert set(map(int,re.findall(r'(\d+) y_',lp)))=={expected}
                log = tar.extractfile(f'cases/BigM-CPLEX/{folder}/cplex.log').read().decode()
                assert '22.2.0.0' in log and 'parallel thread count: 4' in log
                path=f'cases/BigM-Gurobi/{folder}/logs/manifest.txt'
                if campaign=='v47_cutoff1200' and obj=='cont':
                    with archive(campaign,'interrupted_snapshot.tar.gz') as first:
                        meta=first.extractfile(path).read().decode().splitlines()
                else:
                    meta=tar.extractfile(path).read().decode().splitlines()
                assert 'solver=bigm_lazy' in meta and 'binary_sha256='+executables['BigM-Gurobi'] in meta
        print(campaign, 'LP coefficients for both objectives',coefficients)
        if campaign=='v49_cutoff2400':
            diag=json.load(tar.extractfile('diagnostics/manifest.json'))
extra=json.loads(next(raw.glob('gurobi_14gb_*/summary.json')).read_text())
assert extra['binary_sha256']==diag['binary_sha256']
assert extra['solver']=='bigm_lazy' and extra['ram_limit_kb']==14000000 and extra['threads']==4
print('Diagnostic Gurobi binary',extra['binary_sha256'])
