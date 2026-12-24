#!/usr/bin/env python3
"""N07 Linux stdlib-only MCP benchmark. No compilation/installation/network.
Run only on a trusted disposable cloud corpus with preinstalled explicit tools.
All timed operations are real MCP tools/call, with validation included in server latency.
The independently specified labels are checked after the timer stops.
"""
import argparse, collections, hashlib, json, math, os, pathlib, re, select, signal
import subprocess, sys, tempfile, threading, time

def sha(b): return hashlib.sha256(b).hexdigest()
def file_sha(p): return sha(p.read_bytes())
def percentiles(values):
    v = sorted(values)
    return {"n": len(v), "p50": v[math.ceil(len(v)*.5)-1] if v else None,
            "p95": v[math.ceil(len(v)*.95)-1] if v else None, "max": v[-1] if v else None}
def stat(pid):
    try:
        data = pathlib.Path(f'/proc/{pid}/stat').read_text()
        end = data.rfind(')')
        s = data[end+2:].split()
        return dict(pid=pid, name=data[data.index('(')+1:end], ppid=int(s[1]),
                    start_ticks=int(s[19]), group=int(s[2]), cpu_ticks=int(s[11])+int(s[12]),
                    rss_kib=int(s[21])*os.sysconf('SC_PAGE_SIZE')//1024)
    except (OSError, ValueError, IndexError):
        return None
def pss(pid):
    try:
        with open(f'/proc/{pid}/smaps_rollup') as f:
            for line in f:
                if line.startswith('Pss:'): return int(line.split()[1])
    except (OSError, ValueError): pass
    return None

class Sampler:
    def __init__(self,pid,path,interval):
        self.pid, self.path, self.interval = pid,path,interval
        self.known, self.samples = {}, []
        self.phase, self.stop = 'startup', threading.Event()
        self.lock=threading.Lock()
        self.thread = None
    def snapshot(self, include_pss=False):
        with self.lock:return self._snapshot(include_pss)
    def _snapshot(self, include_pss=False):
        allprocs={p['pid']:p for q in os.listdir('/proc') if q.isdigit() and (p:=stat(int(q)))}
        initial = allprocs.get(self.pid)
        root_keys={self.pid} if initial and self.pid not in self.known else set()
        root_keys.update(pid for pid,start in self.known.items() if pid in allprocs and allprocs[pid]['start_ticks']==start)
        while True:
            more={p['pid'] for p in allprocs.values() if p['ppid'] in root_keys}
            if more <= root_keys: break
            root_keys |= more
        rows=[allprocs[p] for p in sorted(root_keys) if p in allprocs]
        for row in rows:
            self.known[row['pid']]=row['start_ticks']
            if include_pss: row['pss_kib']=pss(row['pid'])
        analyzer_groups={x['group'] for x in rows if x['name']=='rust-analyzer'}
        analyzer=[x for x in rows if x['group'] in analyzer_groups]
        parent=next((x for x in rows if x['pid']==self.pid),None)
        snap=dict(time_ns=time.monotonic_ns(),phase=self.phase,processes=rows,
                  astlens_rss_kib=parent['rss_kib'] if parent else 0,
                  analyzer_rss_kib=sum(x['rss_kib'] for x in analyzer),
                  analyzer_pss_kib=(sum(x['pss_kib'] for x in analyzer) if analyzer and all(x.get('pss_kib') is not None for x in analyzer) else None),
                  rss_kib=sum(x['rss_kib'] for x in rows),descendants=sum(x['pid']!=self.pid for x in rows),
                  analyzer_count=sum(x['name']=='rust-analyzer' for x in rows),
                  pss_kib=(sum(x['pss_kib'] for x in rows) if rows and all(x.get('pss_kib') is not None for x in rows) else None))
        self.samples.append(snap)
        return snap
    def start(self):
        self.snapshot(True)
        if self.interval:
            def loop():
                count=0
                while not self.stop.wait(self.interval):
                    count+=1
                    self.snapshot(count%max(1,int(1/self.interval))==0)
            self.thread=threading.Thread(target=loop,daemon=True); self.thread.start()
    def finish(self):
        self.stop.set()
        if self.thread:self.thread.join(timeout=4)
        last=self.snapshot(True)
        self.path.write_text(''.join(json.dumps(x)+'\n' for x in self.samples))
        return last

class MCP:
    def __init__(self, binary, root, env, output, interval):
        self.err=open(output/'stderr.log','wb')
        cmd=[str(binary),'--serve']+([] if 'ASTLENS_ROOT_FILE' in env else [str(root)])
        self.p=subprocess.Popen(cmd,env=env,cwd=root,stdin=subprocess.PIPE,stdout=subprocess.PIPE,stderr=self.err,start_new_session=True)
        self.seq=0; self.buf=b''; self.sampler=Sampler(self.p.pid,output/'process-samples.jsonl',interval);self.sampler.start()
        self.transcript=open(output/'rpc.jsonl','w')
        self.root=root
        self.call('initialize',dict(protocolVersion='2025-06-18',capabilities={},clientInfo={'name':'n07-benchmark','version':'1'}))
        self.send({'jsonrpc':'2.0','method':'notifications/initialized'})
    def send(self, msg):
        self.transcript.write(json.dumps({'direction':'send','t_ns':time.monotonic_ns(),'message':msg})+'\n'); self.transcript.flush()
        self.p.stdin.write((json.dumps(msg)+'\n').encode());self.p.stdin.flush()
    def call(self,method,params,timeout=20):
        self.seq+=1; seq=self.seq; started=time.monotonic_ns()
        self.send(dict(jsonrpc='2.0',id=seq,method=method,params=params))
        end=time.monotonic()+timeout
        while time.monotonic()<end:
            if b'\n' in self.buf:
                line,self.buf=self.buf.split(b'\n',1);msg=json.loads(line)
                received=time.monotonic_ns()
                self.transcript.write(json.dumps({'direction':'receive','t_ns':time.monotonic_ns(),'message':msg})+'\n');self.transcript.flush()
                if 'method' in msg and 'id' in msg:
                    if msg['method']=='roots/list':
                        self.send(dict(jsonrpc='2.0',id=msg['id'],result={'roots':[{'uri':self.root.as_uri(),'name':self.root.name}]}))
                    else:self.send(dict(jsonrpc='2.0',id=msg['id'],error={'code':-32601,'message':'not supported by benchmark client'}))
                elif msg.get('id')==seq:
                    return msg,(received-started)/1e6
                continue
            if select.select([self.p.stdout],[],[],max(0,end-time.monotonic()))[0]:
                data=os.read(self.p.stdout.fileno(),65536)
                if not data: raise RuntimeError('MCP EOF')
                self.buf+=data
        raise TimeoutError(f'MCP {method}')
    def tool(self,name,args):
        r,ms=self.call('tools/call',{'name':name,'arguments':args})
        result=r.get('result',{})
        body='\n'.join(x.get('text','') for x in result.get('content',[]) if x.get('type')=='text')
        return body,ms,bool(result.get('isError') or 'error' in r)
    def phase(self,name):
        self.sampler.phase=name
        # No /proc scans around each timed query in latency mode.
        self.sampler.snapshot(True)
    def close(self):
        self.sampler.phase='exit'
        try:
            self.p.stdin.close(); self.p.wait(timeout=12)
        except subprocess.TimeoutExpired:
            os.killpg(self.p.pid,signal.SIGKILL); self.p.wait()
        time.sleep(1)
        last=self.sampler.finish()
        self.transcript.close();self.err.close()
        return self.p.returncode, last

def fixture(root):
    root.mkdir(parents=True,exist_ok=False); (root/'src').mkdir()
    (root/'Cargo.toml').write_text('[package]\nname="n07-fixture"\nversion="0.1.0"\nedition="2024"\n')
    (root/'Cargo.lock').write_text('version = 4\n\n[[package]]\nname = "n07-fixture"\nversion = "0.1.0"\n')
    for name,content in {
        'main.rs':'mod app; mod facade; mod first; mod other;\nfn main() { app::run(); }\n',
        'app.rs':'pub fn run()->usize { crate::facade::choose() }\npub fn second()->usize { crate::other::choose() }\npub fn third()->usize { helper() }\nfn helper()->usize { 3 }\n',
        'facade.rs':'pub use crate::first::choose;\n',
        'first.rs':'pub fn choose()->usize {1}\n',
        'other.rs':'pub fn choose()->usize {2}\n',
    }.items(): (root/'src'/name).write_text(content)

def location(root,loc):
    path,line,token=loc; raw=(root/path).read_bytes(); lines=raw.splitlines(keepends=True)
    matches=list(re.finditer(rb'\b'+token.encode()+rb'\b',lines[line-1]))
    if len(matches)!=1:raise ValueError(f'nonunique label: {loc}')
    m=matches[0]; before=sum(map(len,lines[:line-1]))
    return dict(path=path,line=line,column=m.start()+1,start_byte=before+m.start(),end_byte=before+m.end(),sha256=sha(raw))

def define_result(text,error,case):
    try:r=json.loads(text)
    except (ValueError,TypeError):return dict(status='rpc_error' if error else 'invalid_response',correct=False,resolved=False)
    if not isinstance(r,dict):return dict(status='invalid_response',correct=False,resolved=False)
    status=r.get('status','invalid_response')
    resolved=status=='resolved'
    # No permissive name matching: exact source & target path and byte range.
    source, target = r.get('source') or {}, r.get('target') or {}
    expected_source,expected_target=case['source'],case['target']
    same=lambda actual,exp: all(actual.get(k)==exp[k] for k in ('path','start_byte','end_byte'))
    correct=(resolved and not error and r.get('provider')=='rust-analyzer'
             and same(source,expected_source) and same(target,expected_target)
             and source.get('sha256',source.get('source_sha256',r.get('source_sha256')))==expected_source['sha256']
             and target.get('sha256',target.get('source_sha256',r.get('target_sha256')))==expected_target['sha256']
             and isinstance(r.get('generation'),int) and isinstance(r.get('document_version'),int))
    return dict(status=status,correct=correct,resolved=resolved,actual=r)

def run(a):
    labels=json.loads(a.labels.read_text())['corpora'][a.corpus]
    out=a.output.resolve();out.mkdir(parents=True,exist_ok=False)
    root=a.root.resolve()
    if a.corpus=='fixture':fixture(root)
    else:
        revision=subprocess.check_output(['git','-C',str(root),'rev-parse','HEAD'],text=True).strip()
        if revision!=labels['revision']: raise ValueError('wrong pinned revision')
        if subprocess.check_output(['git','-C',str(root),'status','--porcelain','--untracked-files=normal']):raise ValueError('corpus is not clean')
    cases=[dict(name=n,source=location(root,s),target=location(root,t)) for n,s,t in labels['cases']]
    env={k:v for k,v in os.environ.items() if not k.startswith('ASTLENS_')}
    env.update(ASTLENS_LOG='off',ASTLENS_CACHE_DIR=str(out/'cache'),ASTLENS_MAX_FILES=str(a.max_files),ASTLENS_CACHE_MB='32')
    # Explicit CLI env parameters override no inherited ASTLENS_* state.
    if a.profile!='off-no-trust':
        for key,value in [('ASTLENS_LSP_TRUSTED_ROOT',root),('ASTLENS_LSP_RUST_ANALYZER',a.analyzer),('ASTLENS_LSP_CARGO',a.cargo),('ASTLENS_LSP_RUSTC',a.rustc),('ASTLENS_LSP_CARGO_HOME',a.cargo_home)]:
            if value is None: raise ValueError('explicit trusted paths required')
            env[key]=str(value.resolve())
    env['ASTLENS_LSP_PROFILE']='off' if a.profile=='off-no-trust' else a.profile
    if a.switch_root:
        root_file=out/'dynamic-root.txt'; root_file.write_text(str(root)+'\n');env['ASTLENS_ROOT_FILE']=str(root_file)
    # Profile/watchdog implementation must document exact flags. Additional
    # --setting KEY=VALUE allows matching the eventual documented interface.
    for entry in a.setting:
        k,v=entry.split('=',1)
        if not k.startswith('ASTLENS_LSP_'):raise ValueError('only LSP settings can be overridden')
        env[k]=v
    manifest=dict(corpus=a.corpus,revision=labels['revision'],cases=cases,binary=str(a.binary.resolve()),binary_sha256=file_sha(a.binary),profile=a.profile,
                  uname=list(os.uname()),clock_ticks=os.sysconf('SC_CLK_TCK'),sample_interval=a.interval,settings={k:v for k,v in env.items() if k.startswith('ASTLENS_LSP_')},focus=labels['focus'],max_files=a.max_files,cargo_lock_sha256=file_sha(root/'Cargo.lock') if (root/'Cargo.lock').is_file() else None)
    for key,p in [('rustc',a.rustc),('cargo',a.cargo),('analyzer',a.analyzer)]:
        if p: manifest[key]={'sha256':file_sha(p),'version':subprocess.check_output([str(p.resolve()),'--version'],text=True).strip()}
    (out/'manifest.json').write_text(json.dumps(manifest,indent=2))
    samples=[]; m=MCP(a.binary.resolve(),root,env,out,a.interval)
    def record(x):samples.append(x); rows.write(json.dumps(x)+'\n');rows.flush()
    def lookup(case,phase):
        args={k:case['source'][k] for k in ('path','line','column')};args['encoding']='utf-8'
        t,ms,e=m.tool('find_definition',args)
        r=define_result(t,e,case); record(dict(phase=phase,case=case['name'],ms=ms,**r))
        return r
    def map_call(mode,phase):
        t,ms,e=m.tool('codebase_map',{'mode':mode,'focus':labels['focus'],'max_tokens':2000})
        header=t.splitlines()[:3]
        status='rpc_error' if e else (header[0].split(';',1)[0] if mode=='hybrid' and header else 'ok')
        record(dict(phase=phase,ms=ms,status=status,sha256=sha(t.encode()),header=header))
    try:
        with open(out/'samples.jsonl','w') as rows:
            m.phase('ast-cold');map_call('ast','ast-cold')
            m.phase('ast-warm')
            for _ in range(a.ast_calls):map_call('ast','ast-warm')
            if a.ast_only:
                pass
            elif a.profile.startswith('off'):
                m.phase('off-direct')
                for c in cases:lookup(c,'off-direct')
                m.phase('off-hybrid')
                for _ in range(3):map_call('hybrid','off-hybrid')
            elif a.hybrid_only:
                m.phase('cold-hybrid-fallback');map_call('hybrid','cold-hybrid-fallback')
                m.phase('hybrid-repeated')
                for _ in range(a.repetitions):
                    map_call('hybrid','hybrid-repeated');time.sleep(a.cold_gap)
            else:
                m.phase('cold-direct')
                ready=False
                for attempt in range(a.cold_attempts):
                    r=lookup(cases[0],'cold-direct')
                    if r['resolved']:
                        ready=True;break
                    time.sleep(a.cold_gap)
                m.phase('warm-direct' if ready else 'unready-direct')
                for _ in range(a.repetitions):
                    for c in cases:lookup(c,'warm-direct' if ready else 'unready-direct')
                    if a.agent_gap:time.sleep(a.agent_gap)
                if a.cooldown_probe:
                    m.phase('cooldown-probe')
                    for _ in range(14):
                        lookup(cases[0],'cooldown-probe');time.sleep(5)
                if a.idle_seconds:
                    m.phase('idle-after-query')
                    time.sleep(a.idle_seconds)
                    m.phase('post-idle')
                    lookup(cases[0],'post-idle')
                if a.switch_root:
                    root_file.write_text(str(a.switch_root.resolve())+'\n')
                    m.phase('root-switch')
                    lookup(cases[0],'root-switch')
                    time.sleep(2)
                    m.phase('root-switch-cleanup')
    finally:
        rc, final=m.close()
        phases={}
        for phase in sorted(set(r['phase'] for r in samples)):
            subset=[r for r in samples if r['phase']==phase]
            resolved=[r for r in subset if r.get('resolved')]; correct=[r for r in resolved if r.get('correct')]
            phases[phase]=dict(latency_ms=percentiles([r['ms'] for r in subset]),statuses=dict(collections.Counter(r['status'] for r in subset)),
                resolved_latency_ms=percentiles([r['ms'] for r in resolved]),generation_counts=dict(collections.Counter(str(r.get('actual',{}).get('generation')) for r in subset if 'resolved' in r)),correct_resolved=len(correct),wrong_resolved=len(resolved)-len(correct),
                precision=len(correct)/len(resolved) if resolved else None,coverage=len(correct)/len(subset) if any('resolved' in r for r in subset) else None)
        observed=m.sampler.samples
        resources={}
        for phase in sorted(set(x['phase'] for x in observed)):
            q=[x for x in observed if x['phase']==phase]
            ids=sorted({(p['pid'],p['start_ticks']) for x in q for p in x['processes'] if p['name']=='rust-analyzer'})
            resources[phase]={'peak_rss_kib':max(x['rss_kib'] for x in q),'peak_astlens_rss_kib':max(x['astlens_rss_kib'] for x in q),'peak_analyzer_group_rss_kib':max(x['analyzer_rss_kib'] for x in q),'peak_analyzer_group_pss_kib':max((x['analyzer_pss_kib'] or 0) for x in q),'peak_pss_kib':max((x['pss_kib'] or 0) for x in q),'peak_descendants':max(x['descendants'] for x in q),'analyzer_identities':ids,'samples':len(q)}
        summary=dict(phases=phases,phase_resources=resources,peak_sampled_astlens_rss_kib=max((x['astlens_rss_kib'] for x in observed),default=0),peak_sampled_analyzer_group_rss_kib=max((x['analyzer_rss_kib'] for x in observed),default=0),peak_sampled_analyzer_group_pss_kib=max((x['analyzer_pss_kib'] or 0 for x in observed),default=0),peak_sampled_tree_rss_kib=max([x['rss_kib'] for x in observed],default=0),peak_sampled_pss_kib=max([x['pss_kib'] or 0 for x in observed],default=0),
            peak_sampled_analyzers=max([x['analyzer_count'] for x in observed],default=0),peak_sampled_descendants=max([x['descendants'] for x in observed],default=0),
            cpu_observed_ticks=sum(max(p['cpu_ticks'] for s in observed for p in s['processes'] if (p['pid'],p['start_ticks'])==identity) for identity in {(p['pid'],p['start_ticks']) for s in observed for p in s['processes']}),
            residual_processes=final['processes'],exit_code=rc,resource_sampling_interval_s=a.interval,
            resource_note='Sampled lower bound, no hard memory cap; transient child CPU/peak may be missed. PSS is sampled about once per second; no sampler during latency-only calls.')
        (out/'summary.json').write_text(json.dumps(summary,indent=2))
        print(json.dumps(summary,indent=2))

def main():
    p=argparse.ArgumentParser(description=__doc__)
    p.add_argument('--binary',required=True,type=pathlib.Path); p.add_argument('--root',required=True,type=pathlib.Path)
    p.add_argument('--labels',type=pathlib.Path,default=pathlib.Path(__file__).parent.parent/'tests'/'fixtures'/'lsp_benchmarks.json');p.add_argument('--corpus',choices=['fixture','tokio','astlens'],required=True)
    p.add_argument('--output',required=True,type=pathlib.Path)
    p.add_argument('--profile',choices=['off','off-no-trust','managed-low','managed-full'],required=True)
    for name in ['analyzer','cargo','rustc','cargo-home']:p.add_argument('--'+name,type=pathlib.Path)
    p.add_argument('--setting',action='append',default=[])
    p.add_argument('--interval',type=float,default=0,help='0: no background sampling; .1: resource pass')
    p.add_argument('--hybrid-only',action='store_true',help='independent cold/repeated hybrid fallback pass; no direct lookup');p.add_argument('--cooldown-probe',action='store_true',help='14 additional five-second spaced lookups for resource/backoff test');p.add_argument('--ast-only',action='store_true',help='compare older AST-only baseline without invoking new navigation tool');p.add_argument('--ast-calls',type=int,default=50);p.add_argument('--max-files',type=int,default=20000)
    p.add_argument('--cold-attempts',type=int,default=8);p.add_argument('--cold-gap',type=float,default=.25)
    p.add_argument('--repetitions',type=int,default=10);p.add_argument('--agent-gap',type=float,default=0)
    p.add_argument('--idle-seconds',type=float,default=0);p.add_argument('--switch-root',type=pathlib.Path)
    a=p.parse_args()
    if not sys.platform.startswith('linux'):p.error('Linux /proc sampler required')
    if not 0<=a.interval<=10 or a.interval and a.interval<.05:p.error('interval must be 0 or >=0.05 sec')
    if min(a.ast_calls,a.repetitions,a.cold_attempts)<1:p.error('positive sample counts required')
    run(a)
if __name__=='__main__':main()
