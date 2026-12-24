#!/usr/bin/env python3
"""Linux real-MCP deterministic resource, profile and hybrid warmup tests.
Only trusted local fake peers allocate memory; no real LSP or Cargo build.
The real Cargo metadata resolver still executes offline with explicit tools.
"""
import importlib.util
import json
import os
from pathlib import Path
import signal
import shutil
import sys
import tempfile
import time

sys.dont_write_bytecode=True
spec=importlib.util.spec_from_file_location("mcp",Path(__file__).with_name("test-lsp-idle-edit.py"))
module=importlib.util.module_from_spec(spec);spec.loader.exec_module(module)
MCP=module.MCP

PEER=r'''
import json,os,sys,time
from pathlib import Path
trace=Path(TRACE);mode=MODE
root=None;docs={}
inp,out=sys.stdin.buffer,sys.stdout.buffer
def log(kind,**fields):
    with trace.open("a") as f:
        f.write(json.dumps(dict(kind=kind,pid=os.getpid(),**fields))+"\n")
def send(v):
    b=json.dumps(v).encode();out.write(("Content-Length: %d\r\n\r\n"%len(b)).encode()+b);out.flush()
def ready():send(dict(jsonrpc="2.0",method="experimental/serverStatus",params=dict(health="ok",quiescent=True)))
def allocate(delay=0,escape=False):
    pid=os.fork()
    if pid==0:
        try:
            time.sleep(delay)
            if escape:
                os.setsid();log("escaped")
            else:
                memory=bytearray(96*1024*1024)
                for i in range(0,len(memory),4096):memory[i]=1
                log("allocated")
            time.sleep(12)
        finally:os._exit(0)
    log("helper",child=pid)
    return pid
while True:
    line=inp.readline()
    if not line:break
    length=None
    while line not in (b"\r\n",b"\n",b""):
        if line.lower().startswith(b"content-length:"):length=int(line.split(b":",1)[1])
        line=inp.readline()
    if length is None:break
    msg=json.loads(inp.read(length));method=msg.get("method")
    if method=="initialize":
        root=msg["params"]["rootUri"];log("initialize")
        if mode=="startup":
            allocate();time.sleep(5)
        if mode in ("slow-start","early-eof","root-switch"):time.sleep(1)
        send(dict(jsonrpc="2.0",id=msg["id"],result=dict(capabilities=dict(
            definitionProvider=True,textDocumentSync=dict(openClose=True,change=2),positionEncoding="utf-8"))))
    elif method in ("initialized","textDocument/didOpen"):
        if method.endswith("didOpen"):
            doc=msg["params"]["textDocument"];docs[doc["uri"]]=doc
        ready()
    elif method=="textDocument/definition":
        log("definition")
        if mode=="active":
            allocate();time.sleep(5)
        if mode in ("idle","escape"):
            allocate(delay=.65,escape=mode=="escape")
        send(dict(jsonrpc="2.0",id=msg["id"],result=dict(uri=root+"/src/first.rs",
            range=dict(start=dict(line=0,character=7),end=dict(line=0,character=13)))))
    elif method=="shutdown":send(dict(jsonrpc="2.0",id=msg["id"],result=None))
    elif method=="exit":break
'''
def events(trace):
    if not trace.exists():return []
    return [json.loads(line) for line in trace.read_text().splitlines() if line.strip()]
def live(pid):
    try:return Path(f"/proc/{pid}/stat").read_text().rsplit(") ",1)[1].split()[0] not in ("Z","X","x")
    except (FileNotFoundError,ProcessLookupError):return False
def wait_dead(pid,seconds=3):
    end=time.monotonic()+seconds
    while time.monotonic()<end and live(pid):time.sleep(.02)
    assert not live(pid),f"process {pid} survived group cleanup"
def call(mcp,name,args):
    t=time.monotonic()
    r=mcp.call("tools/call",dict(name=name,arguments=args))
    assert not r.get("isError",False),r
    return r["content"][0]["text"],round((time.monotonic()-t)*1000,1)
def definition(mcp):
    text,ms=call(mcp,"find_definition",dict(path="src/app.rs",line=1,column=len("pub fn run()->usize{crate::first::")+1))
    r=json.loads(text)
    if r["status"]!="resolved":assert "target" not in r,r
    print("definition",ms,r["status"],flush=True);return r
def resolve(mcp):
    for _ in range(8):
        r=definition(mcp)
        if r["status"]=="resolved":
            assert r["target"]["path"]=="src/first.rs";return r
        assert r["status"] in ("warming","busy"),r
        time.sleep(.1)
    raise RuntimeError("failed to resolve fake peer")

def run(binary,mode):
    with tempfile.TemporaryDirectory(prefix="n07-resources-",dir=os.environ.get("ASTLENS_FRESHNESS_TMPDIR")) as temp:
        base=Path(temp).resolve();root=base/"workspace";home=base/"cargo-home";cache=base/"cache"
        for p in (root,home,cache):p.mkdir()
        src=root/"src";src.mkdir()
        (root/"Cargo.toml").write_text('[package]\nname="resource-fixture"\nversion="0.1.0"\nedition="2024"\n')
        (root/"Cargo.lock").write_text('version = 4\n\n[[package]]\nname = "resource-fixture"\nversion = "0.1.0"\n')
        (src/"main.rs").write_text("mod app; mod first; fn main(){app::run();}\n")
        (src/"app.rs").write_text("pub fn run()->usize{crate::first::choose()}\n")
        (src/"first.rs").write_text("pub fn choose()->usize{1}\n")
        trace=base/"trace";peer=base/"fake-rust-analyzer"
        peer.write_text("#!"+sys.executable+"\n"+PEER.replace("TRACE",repr(str(trace))).replace("MODE",repr(mode)))
        peer.chmod(0o755)
        env=dict(os.environ,ASTLENS_LSP_PROFILE="managed-low",ASTLENS_LSP_MAX_RSS_MIB="32",
                 ASTLENS_LSP_IDLE_SECS="20",ASTLENS_LSP_TRUSTED_ROOT=str(root),
                 ASTLENS_LSP_RUST_ANALYZER=str(peer),ASTLENS_LSP_CARGO_HOME=str(home),
                 ASTLENS_CACHE_DIR=str(cache),ASTLENS_LOG="off")
        for key in ("ASTLENS_LSP_INCREMENTAL_EDITS","ASTLENS_ROOT_FILE","ASTLENS_CLIENT"):env.pop(key,None)
        if mode=="off":env.pop("ASTLENS_LSP_PROFILE")
        if mode=="ttl":env["ASTLENS_LSP_IDLE_SECS"]="2"
        if mode in ("ttl","slow-start","escape"):env["ASTLENS_LSP_MAX_RSS_MIB"]="128"
        if mode=="root-switch":
            other=base/"other";shutil.copytree(root,other)
            root_file=base/"dynamic-root";root_file.write_text(str(root))
            env["ASTLENS_ROOT_FILE"]=str(root_file)
        mcp=MCP(binary,root,env);escape_pidfd=None
        try:
            ast,ast_ms=call(mcp,"codebase_map",dict(focus=["src/app.rs"]))
            assert not trace.exists(),events(trace)
            if mode=="off":
                assert definition(mcp)["status"]=="disabled"
                hybrid,_=call(mcp,"codebase_map",dict(mode="hybrid",focus=["src/app.rs"]))
                assert "disabled" in hybrid,hybrid
                time.sleep(.25);assert not trace.exists()
            elif mode in ("early-eof","root-switch"):
                first,ms=call(mcp,"codebase_map",dict(mode="hybrid",focus=["src/app.rs"]))
                assert "AST fallback" in first and ms<=150,(ms,first)
                end=time.monotonic()+6
                while time.monotonic()<end and not events(trace):time.sleep(.02)
                assert any(e["kind"]=="initialize" for e in events(trace)),events(trace)
                if mode=="root-switch":
                    old=next(e["pid"] for e in events(trace) if e["kind"]=="initialize")
                    root_file.write_text(str(other))
                    fallback,ms=call(mcp,"codebase_map",dict(mode="hybrid",focus=["src/app.rs"]))
                    assert "AST fallback" in fallback and "definition: src/app.rs" not in fallback,fallback
                    wait_dead(old,6)
                    assert len([e for e in events(trace) if e["kind"]=="initialize"])==1
                # finally closes while background startup still owns the child.
            elif mode=="slow-start":
                broad,_=call(mcp,"codebase_map",dict(mode="hybrid"))
                assert "focus required" in broad and not trace.exists(),broad
                # First explicit hybrid request does not wait on the slow
                # initialize. Compare small fixture warm AST against fallback.
                call(mcp,"codebase_map",dict(focus=["src/app.rs"]))
                first,ms=call(mcp,"codebase_map",dict(mode="hybrid",focus=["src/app.rs"]))
                assert ms<=150 and "AST fallback" in first,(ms,first)
                for _ in range(3):
                    text,ms=call(mcp,"codebase_map",dict(mode="hybrid",focus=["src/app.rs"]))
                    assert ms<=150 and "AST fallback" in text,(ms,text)
                assert not any(e["kind"]=="definition" for e in events(trace))
                end=time.monotonic()+12
                while time.monotonic()<end:
                    text,ms=call(mcp,"codebase_map",dict(mode="hybrid",focus=["src/app.rs"]))
                    if "definition: src/app.rs:1 run -> src/first.rs:1 choose" in text:break
                    time.sleep(.1)
                else:raise RuntimeError("warm background did not enrich focused map")
                assert len([e for e in events(trace) if e["kind"]=="initialize"])==1,events(trace)
            elif mode=="ttl":
                first=resolve(mcp);old=next(e["pid"] for e in events(trace) if e["kind"]=="initialize")
                time.sleep(1)
                call(mcp,"codebase_map",dict(focus=["src/app.rs"]))
                time.sleep(2)
                wait_dead(old)
                new=resolve(mcp);assert new["generation"]!=first["generation"]
                assert len([e for e in events(trace) if e["kind"]=="initialize"])==2
            elif mode in ("startup","active"):
                r=definition(mcp)
                assert r["status"]=="resource_limit",r
                for _ in range(3):assert definition(mcp)["status"]=="backoff"
                assert len([e for e in events(trace) if e["kind"]=="initialize"])==1
            elif mode in ("idle","escape"):
                resolve(mcp)
                child=next(e["child"] for e in events(trace) if e["kind"]=="helper")
                if mode=="escape":
                    escape_pidfd=os.pidfd_open(child)
                time.sleep(2)
                assert definition(mcp)["status"] in ("backoff","resource_limit","resource_escape","resource_unavailable")
                for _ in range(2):
                    r=definition(mcp)
                    assert r["status"] in ("backoff","resource_escape"),r
                assert len([e for e in events(trace) if e["kind"]=="initialize"])==1
                if mode=="escape":
                    assert any(e["kind"]=="escaped" for e in events(trace))
                    assert r["status"]=="resource_escape",r
            print("PASS",mode,events(trace),flush=True)
        finally:
            try:mcp.close(strict=True)
            finally:
                if escape_pidfd is not None:
                    try:signal.pidfd_send_signal(escape_pidfd,signal.SIGKILL)
                    except ProcessLookupError:pass
                    os.close(escape_pidfd)
                for e in events(trace):
                    if e["kind"]=="initialize":wait_dead(e["pid"])
                    if e["kind"]=="helper":wait_dead(e["child"])

if __name__=="__main__":
    if not sys.platform.startswith("linux") or len(sys.argv)<2:raise SystemExit("Linux: python3 test-lsp-resources.py /path/to/astlens [mode ...]")
    if not all(os.environ.get(k) for k in ("ASTLENS_LSP_CARGO","ASTLENS_LSP_RUSTC")):raise SystemExit("provide canonical toolchain paths")
    for mode in sys.argv[2:] or ("off","startup","active","idle","escape","ttl","slow-start","early-eof","root-switch"):run(sys.argv[1],mode)
