#!/usr/bin/env python3
"""Opt-in Linux MCP regression using only Python's standard library.

Requires a built astlens binary and explicit ASTLENS_LSP_CARGO / ASTLENS_LSP_RUSTC
from the same canonical trusted toolchain. No Python dependency in astlens.
A disposable local filesystem fixture and fake LSP hold a response while the
unselected intermediate re-export changes; stale semantic evidence must vanish.
"""
import os, sys, pathlib, tempfile, json, subprocess, time, threading, select
if not sys.platform.startswith("linux"):
    raise SystemExit("Linux inotify freshness fixture only")
if len(sys.argv) != 2 or not all(os.environ.get(key) for key in ("ASTLENS_LSP_CARGO","ASTLENS_LSP_RUSTC")):
    raise SystemExit("usage: ASTLENS_LSP_CARGO=/canonical/cargo ASTLENS_LSP_RUSTC=/canonical/rustc python3 scripts/test-lsp-freshness.py /path/to/astlens")
fixture=tempfile.TemporaryDirectory(prefix="astlens-n04-proof-",dir=os.environ.get("ASTLENS_FRESHNESS_TMPDIR"))
base=pathlib.Path(fixture.name).resolve()
root=pathlib.Path(tempfile.mkdtemp(prefix="n04-midflight-root-",dir=base)).resolve()
home=pathlib.Path(tempfile.mkdtemp(prefix="n04-midflight-home-",dir=base)).resolve()
bar=pathlib.Path(tempfile.mkdtemp(prefix="n04-midflight-barrier-",dir=base)).resolve()
cache=pathlib.Path(tempfile.mkdtemp(prefix="n04-midflight-cache-",dir=base)).resolve()
src=root/"src";src.mkdir()
(root/"Cargo.toml").write_text('[package]\nname="midflight-fixture"\nversion="0.1.0"\nedition="2024"\n')
(root/"Cargo.lock").write_text('version = 4\n\n[[package]]\nname = "midflight-fixture"\nversion = "0.1.0"\n')
for name,content in {
 "main.rs":"mod app; mod facade; mod first; mod other; fn main(){app::run();}\n",
 "app.rs":"pub fn run()->usize{crate::facade::choose()}\n",
 "facade.rs":"pub use crate::first::choose;\n",
 "first.rs":"pub fn choose()->usize{1}\n",
 "other.rs":"pub fn choose()->usize{2}\n",
}.items(): (src/name).write_text(content)
seen,go,sent=bar/"arrived",bar/"go",bar/"reply_sent"
server=bar/"fake-rust-analyzer"
code=r'''
import sys,json,time,pathlib
seen=pathlib.Path(SEEN)
go=pathlib.Path(GO)
sent=pathlib.Path(SENT)
inp=sys.stdin.buffer; out=sys.stdout.buffer
root=None
def send(v):
 data=json.dumps(v).encode()
 out.write(("Content-Length: %d\r\n\r\n"%len(data)).encode()+data);out.flush()
def ready():send({"jsonrpc":"2.0","method":"experimental/serverStatus","params":{"health":"ok","quiescent":True}})
while True:
 line=inp.readline()
 if not line:break
 length=None
 while line not in (b"\r\n",b"\n",b""):
  if line.lower().startswith(b"content-length:"):length=int(line.split(b":",1)[1])
  line=inp.readline()
 if length is None:break
 msg=json.loads(inp.read(length)); method=msg.get("method")
 if method=="initialize":
  root=msg["params"]["rootUri"]
  send({"jsonrpc":"2.0","id":msg["id"],"result":{"capabilities":{"definitionProvider":True,"textDocumentSync":{"openClose":True,"change":2},"positionEncoding":"utf-8"}}})
 elif method in ("initialized","textDocument/didOpen","textDocument/didChange"):ready()
 elif method=="textDocument/definition":
  seen.write_text("RPC received")
  end=time.monotonic()+10
  while not go.exists() and time.monotonic()<end:time.sleep(.005)
  ready()
  send({"jsonrpc":"2.0","id":msg["id"],"result":{"uri":root+"/src/first.rs","range":{"start":{"line":0,"character":7},"end":{"line":0,"character":13}}}})
  sent.write_text("stale reply flushed")
 elif method=="shutdown":send({"jsonrpc":"2.0","id":msg["id"],"result":None})
 elif method=="exit":break
'''
server.write_text("#!"+sys.executable+"\n"+code.replace("SEEN",repr(str(seen))).replace("GO",repr(str(go))).replace("SENT",repr(str(sent))))
server.chmod(0o755)
env=dict(os.environ,ASTLENS_LSP_PROFILE="managed-full", ASTLENS_LSP_TRUSTED_ROOT=str(root),ASTLENS_LSP_CARGO_HOME=str(home),ASTLENS_LSP_RUST_ANALYZER=str(server),ASTLENS_CACHE_DIR=str(cache),ASTLENS_LOG="off",ASTLENS_MAX_FILES="3",ASTLENS_CACHE_MB="32")
env.pop("ASTLENS_ROOT_FILE",None)
env.pop("ASTLENS_CLIENT",None)
child=subprocess.Popen([sys.argv[1],"--serve",str(root)],env=env,stdin=subprocess.PIPE,stdout=subprocess.PIPE,stderr=subprocess.DEVNULL)
buf=b"";seq=0
def send(v):child.stdin.write((json.dumps(v)+"\n").encode());child.stdin.flush()
def call(method,params):
 global buf,seq
 seq+=1;key=seq;send(dict(jsonrpc="2.0",id=key,method=method,params=params));end=time.monotonic()+15
 while time.monotonic()<end:
  if b"\n" in buf:
   line,buf=buf.split(b"\n",1);v=json.loads(line)
   if v.get("id")==key and "method" not in v:return v["result"]
   continue
  if select.select([child.stdout],[],[],max(0,end-time.monotonic()))[0]:
   block=os.read(child.stdout.fileno(),65536)
   if not block:raise RuntimeError("MCP closed")
   buf+=block
 raise TimeoutError(method)
def mutate():
 end=time.monotonic()+28
 while not seen.exists() and time.monotonic()<end:time.sleep(.005)
 if not seen.exists():return
 facade=src/"facade.rs";mtime=facade.stat();source_before=(src/"app.rs").read_bytes();target_before=(src/"first.rs").read_bytes()
 facade.write_text("pub use crate::other::choose;\n")
 os.utime(facade,ns=(mtime.st_atime_ns,mtime.st_mtime_ns))
 assert (src/"app.rs").read_bytes()==source_before and (src/"first.rs").read_bytes()==target_before
 go.write_text("mutated")
try:
 call("initialize",{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"midflight-fixture","version":"1"}})
 send({"jsonrpc":"2.0","method":"notifications/initialized"})
 driver=threading.Thread(target=mutate,daemon=True);driver.start()
 for i in range(60):
  started=time.monotonic()
  r=call("tools/call",{"name":"codebase_map","arguments":{"focus":["src/app.rs","src/first.rs","src/other.rs"],"mode":"hybrid","max_tokens":1800}})
  text=r["content"][0]["text"];print(i,round((time.monotonic()-started)*1000),text,flush=True)
  if seen.exists():
   driver.join(timeout=2);assert go.exists(),"barrier not released"
   assert sent.exists(),"fake stale response was not flushed"
   assert "mode: AST fallback (stale)" in text,text
   assert "definition: src/app.rs" not in text,text
   assert "mapped 3 of 5" in text,text
   assert "\nsrc/facade.rs\n" not in text,text
   print("PASS: real MCP rejected fake stale response after unseen re-export changed in flight",flush=True);break
  time.sleep(.1)
 else:raise RuntimeError("no definition RPC reached fake server")
finally:
 child.stdin.close()
 try: child.wait(timeout=8)
 except subprocess.TimeoutExpired:child.kill();child.wait()
