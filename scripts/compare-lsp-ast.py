#!/usr/bin/env python3
"""Aggregate paired independent AST-only sessions, preserving raw sample count."""
import argparse, json, math
from pathlib import Path
p=argparse.ArgumentParser(description=__doc__)
p.add_argument('directory',type=Path);a=p.parse_args()
def percentile(xs,q):
    xs=sorted(xs);return xs[math.ceil(len(xs)*q)-1] if xs else None
result={}
for corpus in ('tokio','astlens'):
    modes={}
    for mode in ('baseline','candidate'):
        dirs=sorted(d for d in a.directory.glob(f'{corpus}-{mode}-*') if d.is_dir())
        warm=[];digests=[];shas=set();peaks=[];analyzers=[];residuals=[]
        for d in dirs:
            m=json.loads((d/'manifest.json').read_text());shas.add(m['binary_sha256'])
            rows=[json.loads(l) for l in (d/'samples.jsonl').read_text().splitlines()]
            warm.extend(r['ms'] for r in rows if r['phase']=='ast-warm' and r['status']=='ok')
            digests.extend(r['sha256'] for r in rows if r['phase'] in ('ast-cold','ast-warm'))
            summary=json.loads((d/'summary.json').read_text());peaks.append(summary['peak_sampled_astlens_rss_kib']);analyzers.append(summary['peak_sampled_analyzers']);residuals.extend(summary['residual_processes'])
        modes[mode]=dict(sessions=len(dirs),warm_samples=len(warm),outputs=len(digests),digests=sorted(set(digests)),binary_shas=sorted(shas),p50_ms=percentile(warm,.5),p95_ms=percentile(warm,.95),peak_boundary_astlens_rss_mib=max(peaks,default=0)/1024,peak_boundary_analyzers=max(analyzers,default=0),residual_processes=residuals)
    b,c=modes['baseline'],modes['candidate']
    modes['gate']={'p95_ratio': c['p95_ms']/b['p95_ms'] if b['p95_ms'] and c['p95_ms'] else None,
                   'p95_pass': bool(b['p95_ms'] and c['p95_ms'] and c['p95_ms']<=1.1*b['p95_ms']),
                   'identical_outputs':len(b['digests'])==1 and b['digests']==c['digests'],
                   'adequate_samples':b['warm_samples']>=400 and c['warm_samples']>=400,
                   'rss_pass':c['peak_boundary_astlens_rss_mib']<=128,
                   'no_sampled_analyzer':b['peak_boundary_analyzers']==0 and c['peak_boundary_analyzers']==0 and not b['residual_processes'] and not c['residual_processes']}
    result[corpus]=modes
print(json.dumps(result,indent=2))
