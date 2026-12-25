#!/usr/bin/env python3
"""Small explicit trace harness for paired agent repairs on disposable fixtures.
The coordinator launches one server per arm; agents use only client calls.
No private agent logs are inspected. See bench-agent.py for trace schema.
"""
import argparse
import hashlib
import json
import os
import pathlib
import re
import select
import uuid
import subprocess
import sys
import time

EDIT_TOOLS = {"replace_symbol", "replace_text", "replace_lines", "insert_symbol"}

def sha(data):
    return hashlib.sha256(data).hexdigest()

def snapshot(root):
    # Track only explicit fixture files; include newly created source paths.
    raw = subprocess.check_output(["git", "ls-files", "-co", "--exclude-standard", "-z"], cwd=root)
    result = {}
    for name in raw.decode().split("\0"):
        if not name:
            continue
        path = root / name
        if path.is_file() and not path.is_symlink():
            result[name] = sha(path.read_bytes())
    return result

def changes(before, after):
    return [{"path": p, "before": before.get(p), "after": after.get(p)}
            for p in sorted(before.keys() | after.keys()) if before.get(p) != after.get(p)]

class MCP:
    def __init__(self, binary, root):
        env = dict(os.environ, ASTLENS_NO_CACHE="1", ASTLENS_LSP_PROFILE="off")
        self.p = subprocess.Popen([binary, "--serve", str(root)], cwd=root, env=env,
                                  stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                  stderr=subprocess.DEVNULL)
        self.seq = 0
        self.buf = b""
        self.info = self.rpc("initialize", {"protocolVersion": "2025-06-18", "capabilities": {},
                                             "clientInfo": {"name": "agent-bench", "version": "1"}})
        self.send({"jsonrpc": "2.0", "method": "notifications/initialized"})
    def send(self, message):
        self.p.stdin.write((json.dumps(message)+"\n").encode())
        self.p.stdin.flush()
    def rpc(self, method, params):
        self.seq += 1
        seq = self.seq
        self.send({"jsonrpc":"2.0","id":seq,"method":method,"params":params})
        deadline = time.monotonic()+45
        while time.monotonic() < deadline:
            if b"\n" in self.buf:
                line, self.buf = self.buf.split(b"\n",1)
                response=json.loads(line)
                if response.get("id")==seq and "method" not in response:
                    return response
                if "method" in response and "id" in response:
                    self.send({"jsonrpc":"2.0","id":response["id"],"error":{"code":-32601,"message":"unsupported"}})
                continue
            if not select.select([self.p.stdout], [], [], max(0, deadline-time.monotonic()))[0]:
                break
            data = os.read(self.p.stdout.fileno(), 65536)
            if not data:
                raise RuntimeError("MCP disconnected")
            self.buf += data
        raise TimeoutError(method)
    def close(self):
        if self.p.poll() is None:
            self.p.stdin.close()
            try:
                self.p.wait(timeout=5)
            except subprocess.TimeoutExpired:
                self.p.kill()
                self.p.wait()

def spans(tool, args, output):
    def ranges(path, nums):
        if not isinstance(path, str) or not path or path.startswith("/") or ".." in pathlib.PurePosixPath(path).parts:
            return []
        nums=sorted(set(nums))
        result=[]
        for n in nums:
            if result and n==result[-1]["end"]+1:
                result[-1]["end"]=n
            else:
                result.append({"path":path,"start":n,"end":n})
        return result
    if tool == "read_lines" and args.get("path"):
        nums = [int(n) for n in re.findall(r"(?m)^(\d+)\t", output)]
        return ranges(args["path"], nums) or None
    if tool in {"read_symbol", "read_symbols", "get_context"}:
        found=[]
        current_path=None
        nums=[]
        for line in output.splitlines():
            header=re.match(r"^// ([^:]+):\d+-\d+ \[",line)
            if header:
                found.extend(ranges(current_path,nums)); nums=[]
                current_path=header.group(1)
            elif line.startswith("// query"):
                found.extend(ranges(current_path,nums)); nums=[]; current_path=None
            else:
                match=re.match(r"^(\d+)\t",line)
                if match and current_path:
                    nums.append(int(match.group(1)))
        found.extend(ranges(current_path,nums))
        return found or None
    if tool == "search_text":
        found=[]
        for path,line in re.findall(r"(?m)^([^:\n]+):(\d+): ",output):
            found.extend(ranges(path,[int(line)]))
        return found or None
    return None

class Bench:
    def __init__(self, root, binary, trace, meta):
        self.root = root
        self.trace = trace.open("x")
        self.meta = meta
        self.responses = trace.with_suffix(".responses.jsonl").open("x")
        self.mcp = MCP(binary, root)
        self.started = None
        self.seq = 0
        self.finished = False
    def event(self, event, **kwargs):
        t = 0 if event == "run_start" else max(0, int((time.monotonic()-self.started)*1000))
        self.trace.write(json.dumps(dict(event=event,t_ms=t,**kwargs), ensure_ascii=False)+"\n")
        self.trace.flush()
        return t
    def request(self, req):
        op = req["op"]
        if op == "start":
            if self.started is not None:
                raise ValueError("already started")
            self.started=time.monotonic()
            self.event("run_start",**self.meta)
            return {"ok":True,"output":"started"}
        if self.started is None or self.finished:
            raise ValueError("inactive benchmark")
        if op == "done":
            # Freeze time before independent coordinator oracle; marker saved outside trace.
            self.finished = True
            t = self.event_time()
            pathlib.Path(self.trace.name+".done").write_text(str(t)+"\n")
            return {"ok":True, "output":"agent timing complete"}
        self.seq += 1
        ident=str(self.seq)
        name=req.get("tool",op)
        args=req.get("args",{})
        kind="other"
        if op=="mcp":
            kind="edit" if name in EDIT_TOOLS else "read"
        elif op=="shell":
            kind=req["kind"]
            args={"command":req["command"]}
        self.event("tool_call",id=ident,name=name,kind=kind,args=args)
        before=snapshot(self.root)
        ok=False
        try:
            if op=="tools":
                result=self.mcp.rpc("tools/list",{})
                output=json.dumps({"initialize":self.mcp.info.get("result"),"tools":result.get("result",{}).get("tools",[])},ensure_ascii=False)
                ok="error" not in result
            elif op=="mcp":
                result=self.mcp.rpc("tools/call",{"name":name,"arguments":args})
                payload=result.get("result",{})
                output="\n".join(x.get("text","") for x in payload.get("content",[]) if x.get("type")=="text")
                if "error" in result:
                    output=json.dumps(result["error"])
                ok="error" not in result and not payload.get("isError")
            elif op=="shell":
                command=req["command"]
                # Serial gate for all shell calls, including small fixture builds.
                run=subprocess.run(["flock","/tmp/astlens-serial-bench.lock","bash","-lc",command], cwd=self.root,
                                   stdout=subprocess.PIPE,stderr=subprocess.STDOUT,timeout=120)
                output=run.stdout.decode(errors="replace")
                ok=run.returncode==0
            else:
                raise ValueError("unknown op")
        except Exception as e:
            output=f"{type(e).__name__}: {e}"
        after=snapshot(self.root)
        read_spans=spans(name,args,output) if op=="mcp" and ok else None
        self.responses.write(json.dumps({"id":ident,"output":output},ensure_ascii=False)+"\n")
        self.responses.flush()
        self.event("tool_result",id=ident,ok=ok,output_sha256=sha(output.encode()),output_bytes=len(output.encode()),
                   changes=changes(before,after),read_spans=read_spans)
        return {"ok":ok,"output":output}
    def event_time(self):
        return max(0,int((time.monotonic()-self.started)*1000))

def serve(a):
    state=Bench(pathlib.Path(a.root).resolve(),a.binary,pathlib.Path(a.trace),json.loads(pathlib.Path(a.meta).read_text()))
    mailbox=pathlib.Path(a.mailbox)
    mailbox.mkdir(mode=0o700,exist_ok=False)
    try:
        while True:
            for request in sorted(mailbox.glob("*.request")):
                try:
                    result=state.request(json.loads(request.read_text()))
                except Exception as e:
                    result={"ok":False,"output":str(e)}
                response=request.with_suffix(".response")
                temp=response.with_suffix(".tmp")
                temp.write_text(json.dumps(result,ensure_ascii=False))
                temp.rename(response)
                request.unlink()
            if state.finished:
                break
            time.sleep(.025)
    finally:
        state.mcp.close()
        state.trace.close()
        state.responses.close()

def client(a):
    if a.operation in ("start","done","tools"):
        req={"op":a.operation}
    elif a.operation=="mcp":
        req={"op":"mcp","tool":a.name,"args":json.loads(a.payload)}
    else:
        req={"op":"shell","kind":a.name,"command":a.payload}
    mailbox=pathlib.Path(a.mailbox)
    name=uuid.uuid4().hex
    temp=mailbox/(name+".tmp")
    request=mailbox/(name+".request")
    response=mailbox/(name+".response")
    temp.write_text(json.dumps(req))
    temp.rename(request)
    deadline=time.monotonic()+150
    while time.monotonic()<deadline:
        if response.exists():
            result=json.loads(response.read_text())
            response.unlink()
            print(result["output"])
            return 0 if result["ok"] else 1
        time.sleep(.025)
    raise TimeoutError("benchmark coordinator did not respond")

def main():
    p=argparse.ArgumentParser(description=__doc__)
    sub=p.add_subparsers(dest="mode",required=True)
    s=sub.add_parser("serve")
    for x in ("root","binary","trace","meta","mailbox"):
        s.add_argument("--"+x,required=True)
    c=sub.add_parser("call")
    c.add_argument("mailbox")
    c.add_argument("operation",choices=("start","done","tools","mcp","shell"))
    c.add_argument("name",nargs="?")
    c.add_argument("payload",nargs="?")
    a=p.parse_args()
    if a.mode=="serve":
        serve(a)
    else:
        sys.exit(client(a))

if __name__=="__main__":
    main()
