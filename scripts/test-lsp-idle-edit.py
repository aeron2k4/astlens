#!/usr/bin/env python3
"""Opt-in Linux MCP idle-edit regression. Python stdlib is test-only.

Provide a built astlens and canonical ASTLENS_LSP_CARGO / ASTLENS_LSP_RUSTC.
The default fake analyzer exercises confirmed and unconfirmed edits,
unseen/topology changes and default-disabled retention with real Cargo metadata. --real uses ASTLENS_LSP_RUST_ANALYZER and reports whether the
real server supplies the required version acknowledgement and fresh readiness.
"""
import json
import os
from pathlib import Path
import select
import subprocess
import sys
import tempfile
import time

PEER = r'''
import json, os, sys
from pathlib import Path
trace = Path(TRACE)
mode = MODE
docs = {}
root = None
inp, out = sys.stdin.buffer, sys.stdout.buffer

def log(kind, **fields):
    with trace.open("a") as f:
        f.write(json.dumps(dict(kind=kind, pid=os.getpid(), **fields)) + "\n")

def send(value):
    body = json.dumps(value).encode()
    out.write(("Content-Length: %d\r\n\r\n" % len(body)).encode() + body)
    out.flush()

def ready():
    send(dict(jsonrpc="2.0", method="experimental/serverStatus", params=dict(health="ok", quiescent=True)))

while True:
    line = inp.readline()
    if not line: break
    length = None
    while line not in (b"\r\n", b"\n", b""):
        if line.lower().startswith(b"content-length:"): length = int(line.split(b":", 1)[1])
        line = inp.readline()
    if length is None: break
    msg = json.loads(inp.read(length))
    method = msg.get("method")
    if method == "initialize":
        root = msg["params"]["rootUri"]
        log("initialize")
        send(dict(jsonrpc="2.0", id=msg["id"], result=dict(capabilities=dict(
            definitionProvider=True, textDocumentSync=dict(openClose=True, change=2),
            positionEncoding="utf-8"))))
    elif method == "initialized":
        ready()
    elif method == "textDocument/didOpen":
        doc = msg["params"]["textDocument"]
        docs[doc["uri"]] = (doc["version"], doc["text"])
        log("open", uri=doc["uri"], version=doc["version"])
        ready()
    elif method == "textDocument/didChange":
        doc = msg["params"]["textDocument"]
        old_version, old = docs[doc["uri"]]
        change = msg["params"]["contentChanges"][0]
        assert doc["version"] > old_version
        assert change["range"]["start"] == {"line": 0, "character": 0}
        assert change["range"]["end"] == {"line": 1, "character": 0}
        assert old.endswith("\n") and "other::choose" in change["text"]
        docs[doc["uri"]] = (doc["version"], change["text"])
        log("change", uri=doc["uri"], version=doc["version"])
        ready()  # A ready event before the exact ACK does not suffice.
        if mode != "no_version":
            send(dict(jsonrpc="2.0", method="textDocument/publishDiagnostics",
                params=dict(uri=doc["uri"], version=doc["version"], diagnostics=[])))
            log("ack", version=doc["version"])
            if mode != "no_ready":
                ready()
    elif method == "textDocument/didClose":
        docs.pop(msg["params"]["textDocument"]["uri"], None)
    elif method == "textDocument/definition":
        uri = msg["params"]["textDocument"]["uri"]
        version, text = docs[uri]
        target = "other.rs" if "other::choose" in text else "first.rs"
        log("definition", uri=uri, version=version, target=target)
        send(dict(jsonrpc="2.0", id=msg["id"], result=dict(uri=root+"/src/"+target,
            range=dict(start=dict(line=0,character=7),end=dict(line=0,character=13)))))
    elif method == "shutdown":
        send(dict(jsonrpc="2.0", id=msg["id"], result=None))
    elif method == "exit":
        break
'''

class MCP:
    def __init__(self, binary, root, env):
        command=[binary,"--serve"]+([] if "ASTLENS_ROOT_FILE" in env else [str(root)])
        self.child = subprocess.Popen(
            command, env=env, cwd=root, stdin=subprocess.PIPE,
            stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)
        self.buf = b""
        self.seq = 0
        self.call("initialize", dict(protocolVersion="2025-06-18", capabilities={},
                                     clientInfo=dict(name="idle-edit-fixture", version="1")))
        self.send(dict(jsonrpc="2.0", method="notifications/initialized"))

    def send(self, value):
        self.child.stdin.write((json.dumps(value) + "\n").encode())
        self.child.stdin.flush()

    def call(self, method, params):
        self.seq += 1
        self.send(dict(jsonrpc="2.0", id=self.seq, method=method, params=params))
        end = time.monotonic() + 20
        while time.monotonic() < end:
            if b"\n" in self.buf:
                line, self.buf = self.buf.split(b"\n", 1)
                message = json.loads(line)
                if message.get("id") == self.seq and "method" not in message:
                    if "error" in message:
                        raise RuntimeError(message["error"])
                    return message["result"]
                continue
            if select.select([self.child.stdout], [], [], max(0, end-time.monotonic()))[0]:
                block = os.read(self.child.stdout.fileno(), 65536)
                if not block:
                    raise RuntimeError("MCP closed")
                self.buf += block
        raise TimeoutError(method)

    def mapping(self, label):
        start = time.monotonic()
        result = self.call("tools/call", dict(name="codebase_map", arguments=dict(
            focus=["src/app.rs", "src/first.rs", "src/other.rs"], mode="hybrid", max_tokens=1800)))
        text = result["content"][0]["text"]
        print(label, round((time.monotonic()-start)*1000), text, sep="\n", flush=True)
        assert "mapped 3 of 5" in text and "\nsrc/facade.rs\n" not in text, text
        return text

    def lookup(self, label):
        # The fixture changes first::choose to other::choose (equal byte
        # length). Direct navigation is the version-confirmed path; hybrid
        # maps deliberately do not await edit acknowledgement.
        column=len("pub fn run()->usize{crate::first::".encode())+1
        start=time.monotonic()
        rpc=self.call("tools/call",dict(name="find_definition",arguments=dict(
            path="src/app.rs",line=1,column=column,encoding="utf-8")))
        result=json.loads(rpc["content"][0]["text"])
        assert not rpc.get("isError",False),rpc
        assert result["provider"]=="rust-analyzer"
        if result["status"]!="resolved": assert "target" not in result,result
        print(label,round((time.monotonic()-start)*1000),json.dumps(result),flush=True)
        return result

    def close(self,strict=False):
        start=time.monotonic()
        self.child.stdin.close()
        try:
            rc=self.child.wait(timeout=8)
        except subprocess.TimeoutExpired:
            self.child.kill()
            self.child.wait()
            if strict:raise AssertionError("MCP graceful shutdown exceeded 8 seconds")
        else:
            if strict:
                assert rc==0,rc
                print("MCP graceful shutdown",round((time.monotonic()-start)*1000,1),"ms",flush=True)


def run(binary, mode, real):
    with tempfile.TemporaryDirectory(prefix="astlens-idle-edit-", dir=os.environ.get("ASTLENS_FRESHNESS_TMPDIR")) as temp:
        base = Path(temp).resolve()
        root, home, cache = (base / name for name in ("workspace", "cargo-home", "cache"))
        for path in (root, home, cache): path.mkdir()
        src = root / "src"
        src.mkdir()
        (root/"Cargo.toml").write_text('[package]\nname="idle-edit-fixture"\nversion="0.1.0"\nedition="2024"\n')
        (root/"Cargo.lock").write_text('version = 4\n\n[[package]]\nname = "idle-edit-fixture"\nversion = "0.1.0"\n')
        files = {
            "main.rs": "mod app; mod facade; mod first; mod other; fn main(){app::run();}\n",
            "app.rs": "pub fn run()->usize{crate::first::choose()}\n",
            "facade.rs": "pub use crate::first::choose;\n",
            "first.rs": "pub fn choose()->usize{1}\n",
            "other.rs": "pub fn choose()->usize{2}\n",
        }
        for name, text in files.items(): (src/name).write_text(text)
        trace = base/"trace.jsonl"
        if real:
            server = Path(os.environ["ASTLENS_LSP_RUST_ANALYZER"])
        else:
            server = base/"fake-rust-analyzer"
            server.write_text("#!"+sys.executable+"\n"+PEER.replace("TRACE", repr(str(trace))).replace("MODE", repr(mode)))
            server.chmod(0o755)
        env = dict(os.environ, ASTLENS_LSP_PROFILE="managed-full", ASTLENS_LSP_TRUSTED_ROOT=str(root), ASTLENS_LSP_CARGO_HOME=str(home),
                   ASTLENS_LSP_RUST_ANALYZER=str(server), ASTLENS_CACHE_DIR=str(cache),
                   ASTLENS_LOG="off", ASTLENS_MAX_FILES="3", ASTLENS_CACHE_MB="32")
        if mode == "default":
            env.pop("ASTLENS_LSP_INCREMENTAL_EDITS", None)
        else:
            env["ASTLENS_LSP_INCREMENTAL_EDITS"] = "1"
        env.pop("ASTLENS_ROOT_FILE", None)
        env.pop("ASTLENS_CLIENT", None)
        mcp = MCP(binary, root, env)
        try:
            for i in range(6):
                before = mcp.lookup(f"{mode}-before-{i}")
                if before["status"]=="resolved" and before["target"]["path"]=="src/first.rs": break
                time.sleep(.2)
            else:
                raise RuntimeError("could not establish initial direct semantic definition")

            app = src/"app.rs"
            stat = app.stat()
            if mode == "unseen":
                facade = src/"facade.rs"
                before_stat = facade.stat()
                facade.write_text(files["facade.rs"].replace("first::", "other::"))
                os.utime(facade, ns=(before_stat.st_atime_ns, before_stat.st_mtime_ns))
                assert facade.stat().st_ino == before_stat.st_ino
                assert facade.stat().st_size == before_stat.st_size
                expected_target = "first"
            elif mode == "atomic":
                replacement = src/"replacement.tmp"
                replacement.write_text(files["app.rs"].replace("first::", "other::"))
                os.replace(replacement, app)
                assert app.stat().st_ino != stat.st_ino
                expected_target = "other"
            else:
                app.write_text(files["app.rs"].replace("first::", "other::"))
                os.utime(app, ns=(stat.st_atime_ns, stat.st_mtime_ns))
                assert app.stat().st_ino == stat.st_ino and app.stat().st_size == stat.st_size
                expected_target = "other"
            # Let the idle reaper observe its timer without consuming events
            # from the previously Ready process.
            time.sleep(1.15)
            after = mcp.lookup(f"{mode}-edited")
            if real:
                if after["status"]=="resolved":
                    assert after["target"]["path"]=="src/other.rs",after
                    if after.get("reused"):
                        assert after["generation"]!=before["generation"]
                        assert after["document_version"]>before["document_version"]
                        print("REAL: retained version-confirmed analyzer",flush=True)
                    else:
                        print("REAL: correct cold generation",flush=True)
                else:
                    print("REAL: no retained semantic result:",after["status"],flush=True)
                    for i in range(8):
                        recovered=mcp.lookup(f"real-recovered-{i}")
                        if recovered["status"]=="resolved":
                            assert recovered["target"]["path"]=="src/other.rs",recovered
                            assert recovered["generation"]!=before["generation"]
                            print("REAL: recovered correct result through cold generation",flush=True)
                            break
                        time.sleep(.2)
                    else:
                        raise RuntimeError("real analyzer did not recover correct definition within bounded probe")
                return
            events = [json.loads(line) for line in trace.read_text().splitlines()]
            old_pid = next(e["pid"] for e in events if e["kind"] == "initialize")
            changes = [e for e in events if e["kind"] == "change"]
            if mode in ("unseen", "atomic", "default"):
                assert not changes, events
                assert not after.get("reused",False) or after["status"]!="resolved", after
                expected = f"src/{expected_target}.rs"
                recovered = after
                for i in range(6):
                    if recovered["status"]=="resolved":
                        assert recovered["target"]["path"]==expected,recovered
                        break
                    recovered = mcp.lookup(f"{mode}-cold-{i}")
                    time.sleep(.2)
                else:
                    raise RuntimeError("cold restart did not recover on unexpected/default edit")
                events = [json.loads(line) for line in trace.read_text().splitlines()]
                new_pid = next(e["pid"] for e in events if e["kind"] == "initialize" and e["pid"] != old_pid)
                assert not any(e["kind"] == "change" for e in events), events
                print("PASS", mode, "cold restart, old PID", old_pid, "new PID", new_pid, flush=True)
                return
            assert len(changes) == 1 and changes[0]["pid"] == old_pid, events
            old_open = next(e for e in events if e["kind"] == "open" and e["uri"].endswith("/app.rs"))
            assert changes[0]["version"] > old_open["version"], events
            subsequent = events[events.index(changes[0])+1:]
            if mode == "confirmed":
                assert after["status"]=="resolved" and after["target"]["path"]=="src/other.rs",after
                assert after.get("reused") and after["generation"]!=before["generation"],after
                assert after["document_version"]>before["document_version"],after
                definitions = [e for e in subsequent if e["kind"] == "definition"]
                assert definitions and all(e["pid"] == old_pid and e["version"] == changes[0]["version"]
                                           for e in definitions), events
                assert len([e for e in events if e["kind"] == "initialize"]) == 1, events
                print("TRACE same PID", old_pid, "old version", old_open["version"], "new version", changes[0]["version"], flush=True)
            else:
                expected = "edit_version_unconfirmed" if mode == "no_version" else "edit_readiness_unconfirmed"
                assert after["status"]==expected, after
                assert "target" not in after, after
                assert not any(e["kind"] == "definition" for e in subsequent), events
                for i in range(6):
                    recovered = mcp.lookup(f"{mode}-recovered-{i}")
                    if recovered["status"]=="resolved":
                        assert recovered["target"]["path"]=="src/other.rs",recovered
                        break
                    time.sleep(.2)
                else: raise RuntimeError("unconfirmed generation did not recover cold")
                events = [json.loads(line) for line in trace.read_text().splitlines()]
                new_pid = next(e["pid"] for e in events if e["kind"] == "initialize" and e["pid"] != old_pid)
                print("TRACE retired PID", old_pid, "new PID", new_pid, "attempted version", changes[0]["version"], flush=True)
            print("PASS", mode, "same PID + increasing version" if mode == "confirmed" else "fallback + new PID",
                  flush=True)
        finally:
            mcp.close()


if __name__ == "__main__":
    if not sys.platform.startswith("linux") or len(sys.argv) not in (2,3):
        raise SystemExit("usage: python3 scripts/test-lsp-idle-edit.py /path/to/astlens [--real]")
    if not all(os.environ.get(key) for key in ("ASTLENS_LSP_CARGO","ASTLENS_LSP_RUSTC")):
        raise SystemExit("provide canonical ASTLENS_LSP_CARGO and ASTLENS_LSP_RUSTC")
    if len(sys.argv) == 3 and sys.argv[2] != "--real":
        raise SystemExit("unknown option")
    real = len(sys.argv) == 3
    if real:
        run(sys.argv[1], "real", True)
    else:
        for mode in ("confirmed", "no_version", "no_ready", "unseen", "atomic", "default"):
            run(sys.argv[1], mode, False)
