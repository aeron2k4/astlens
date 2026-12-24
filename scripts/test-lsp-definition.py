#!/usr/bin/env python3
"""Opt-in Linux MCP exact Rust definition regression; Python stdlib only.

Run against a built astlens binary, with canonical ASTLENS_LSP_CARGO and
ASTLENS_LSP_RUSTC. Default uses a fake LSP peer and real offline Cargo metadata.
--real uses a configured ASTLENS_LSP_RUST_ANALYZER and verifies recovery after
an unseen re-export changes. No Python runtime dependency in astlens.
"""
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import sys
import tempfile
import threading
import time

sys.dont_write_bytecode = True
spec = importlib.util.spec_from_file_location("mcp", Path(__file__).with_name("test-lsp-idle-edit.py"))
mcp_module = importlib.util.module_from_spec(spec)
spec.loader.exec_module(mcp_module)
MCP = mcp_module.MCP

APP = 'pub fn run()->usize { let _café = "🦀"; crate::facade::choose() }\n'
PATH = "src/client/app.rs"
FIRST = "src/first.rs"
OTHER = "src/other.rs"
SOURCE_START = APP.encode().index(b"choose")
SOURCE_END = SOURCE_START + len("choose")
PREFIX = APP[:APP.index("choose")]
PEER = r'''
import json, os, sys, time
from pathlib import Path
mode, trace, seen, go = map(Path, (MODE, TRACE, SEEN, GO))
root = None
inp, out = sys.stdin.buffer, sys.stdout.buffer
docs = {}

def send(value):
    payload = json.dumps(value).encode()
    out.write(("Content-Length: %d\r\n\r\n" % len(payload)).encode() + payload)
    out.flush()

def log(kind, **fields):
    with trace.open("a") as f:
        f.write(json.dumps(dict(kind=kind, pid=os.getpid(), **fields))+"\n")

def ready():
    send(dict(jsonrpc="2.0", method="experimental/serverStatus", params=dict(health="ok", quiescent=True)))

def location(path):
    return dict(uri=root+"/"+path, range=dict(start=dict(line=0,character=7), end=dict(line=0,character=13)))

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
    case = mode.read_text()
    if method == "initialize":
        root = msg["params"]["rootUri"]
        log("initialize")
        send(dict(jsonrpc="2.0", id=msg["id"], result=dict(capabilities=dict(
            definitionProvider=case != "unsupported", textDocumentSync=dict(openClose=True, change=2),
            positionEncoding="utf-16"))))
    elif method in ("initialized", "textDocument/didOpen"):
        if method.endswith("didOpen"):
            doc = msg["params"]["textDocument"]
            docs[doc["uri"]] = doc
            log("open", version=doc["version"])
        ready()
    elif method == "textDocument/definition":
        uri = msg["params"]["textDocument"]["uri"]
        pos = msg["params"]["position"]
        doc = docs[uri]
        assert pos["line"] == 0 and pos["character"] == len(doc["text"].split("choose")[0].encode("utf-16-le")) // 2
        log("definition", version=doc["version"], case=case, position=pos)
        result = location("src/first.rs")
        if case == "ambiguous":
            result = [result, location("src/other.rs")]
        elif case == "unresolved":
            result = None
        elif case == "outside":
            result["uri"] = "file:///outside-secret.rs"
        elif case == "ignored":
            result = location("src/hidden.rs")
        elif case == "reference":
            result["uri"] = root + "/src/client/app.rs"
            result["range"] = dict(start=pos,end=dict(line=0,character=pos["character"]+6))
        elif case == "invalid_range":
            result["range"]["end"]["character"] = 10000
        elif case == "bad_origin":
            result = dict(targetUri=root+"/src/first.rs", targetRange=result["range"],
                          targetSelectionRange=result["range"],
                          originSelectionRange=dict(start=dict(line=0,character=0),end=dict(line=0,character=3)))
        elif case == "stale":
            seen.write_text("RPC")
            limit = time.monotonic()+8
            while not go.exists() and time.monotonic()<limit: time.sleep(.005)
            assert go.exists()
        elif case == "new":
            result = location("src/other.rs")
        elif case == "timeout":
            # A trusted test peer deliberately fails to answer; transport must
            # cancel/retire it and enter workspace backoff.
            time.sleep(12)
        send(dict(jsonrpc="2.0", id=msg["id"], result=result))
    elif method == "shutdown":
        send(dict(jsonrpc="2.0", id=msg["id"], result=None))
    elif method == "exit":
        break
'''

def definition(mcp, encoding="utf-8", **overrides):
    column = {
        "utf-8": len(PREFIX.encode())+1,
        "utf-16": len(PREFIX.encode("utf-16-le"))//2+1,
        "utf-32": len(PREFIX)+1,
    }[encoding]
    args = dict(path=PATH, line=1, column=column, encoding=encoding)
    args.update(overrides)
    started = time.monotonic()
    rpc = mcp.call("tools/call", dict(name="find_definition", arguments=args))
    assert not rpc.get("isError", False), rpc
    result = json.loads(rpc["content"][0]["text"])
    print(round((time.monotonic()-started)*1000), json.dumps(result, ensure_ascii=False), flush=True)
    assert result["provider"] == "rust-analyzer"
    if result["status"] != "resolved": assert "target" not in result
    return result

def expected(mcp, target, **args):
    for _ in range(8):
        result = definition(mcp, **args)
        if result["status"] == "resolved":
            assert result["target"]["path"] == target, result
            assert result["source"]["start_byte"] == SOURCE_START
            assert result["source"]["end_byte"] == SOURCE_END
            assert result["source"]["source_sha256"] == hashlib.sha256(APP.encode()).hexdigest()
            assert result["target"]["start_byte"] == 7 and result["target"]["end_byte"] == 13
            assert isinstance(result["generation"], int) and isinstance(result["document_version"], int)
            return result
        assert result["status"] in ("warming", "timeout", "busy", "backoff", "stale"), result
        time.sleep(.2)
    raise RuntimeError("failed to resolve within bounded retry probe")

def run(binary, real):
    with tempfile.TemporaryDirectory(prefix="astlens-definition-", dir=os.environ.get("ASTLENS_FRESHNESS_TMPDIR")) as tmp:
        base = Path(tmp).resolve()
        root, home, cache = (base / name for name in ("workspace", "cargo-home", "cache"))
        for path in (root,home,cache): path.mkdir()
        (root/"src/client").mkdir(parents=True)
        files = {
            "Cargo.toml": '[package]\nname="definition-fixture"\nversion="0.1.0"\nedition="2024"\n',
            "Cargo.lock": 'version = 4\n\n[[package]]\nname = "definition-fixture"\nversion = "0.1.0"\n',
            "src/main.rs": '#[path="client/app.rs"] mod app; mod facade; mod first; mod other; fn main(){app::run();}\n',
            PATH: APP,
            "src/facade.rs": "pub use crate::first::choose;\n",
            FIRST: "pub fn choose()->usize{1}\n",
            OTHER: "pub fn choose()->usize{2}\n",
            "src/hidden.rs": "pub fn choose()->usize{3}\n",
            ".ignore": "src/hidden.rs\n",
        }
        for name,text in files.items(): (root/name).write_text(text)
        (root/"src/alias.rs").symlink_to(root/PATH) if real is False else None
        # The watcher deliberately does not trust workspaces containing
        # aliases; malformed alias probe runs before it starts, then remove.
        mode, trace, seen, go = (base / name for name in ("mode", "trace", "seen", "go"))
        mode.write_text("valid")
        server = Path(os.environ["ASTLENS_LSP_RUST_ANALYZER"]) if real else base/"fake-rust-analyzer"
        if not real:
            code = PEER
            for name, path in (("MODE",mode),("TRACE",trace),("SEEN",seen),("GO",go)):
                code = code.replace(name,repr(str(path)))
            server.write_text("#!"+sys.executable+"\n"+code)
            server.chmod(0o755)
        env = dict(os.environ, ASTLENS_LSP_PROFILE="managed-full", ASTLENS_LSP_TRUSTED_ROOT=str(root), ASTLENS_LSP_CARGO_HOME=str(home),
                   ASTLENS_LSP_RUST_ANALYZER=str(server), ASTLENS_CACHE_DIR=str(cache),
                   ASTLENS_LOG="off")
        for key in ("ASTLENS_ROOT_FILE", "ASTLENS_CLIENT", "ASTLENS_LSP_INCREMENTAL_EDITS"):
            env.pop(key,None)
        if not real:
            disabled = dict(env)
            disabled.pop("ASTLENS_LSP_TRUSTED_ROOT")
            mcp = MCP(binary, root, disabled)
            try:
                assert definition(mcp)["status"] == "disabled"
                mcp.call("tools/call", dict(name="codebase_map",arguments={}))
                assert not trace.exists()
            finally: mcp.close()
        mcp = MCP(binary,root,env)
        try:
            if not real:
                for args, status in [
                    (dict(line=0), "invalid_position"),
                    (dict(column=0), "invalid_position"),
                    (dict(column=1), "invalid_position"),
                    (dict(column=len(APP[:APP.index("🦀")].encode("utf-16-le"))//2+2, encoding="utf-16"),"invalid_position"),
                    (dict(path="src/alias.rs"), "invalid_workspace"),
                    (dict(path="../outside.rs"), "invalid_workspace"),
                ]:
                    assert definition(mcp,**args)["status"] == status
                assert not trace.exists()
                (root/"src/alias.rs").unlink()
            first = expected(mcp,FIRST)
            for encoding in ("utf-16","utf-32"):
                next_result = expected(mcp,FIRST,encoding=encoding)
                assert next_result["generation"] == first["generation"], next_result
                assert next_result["document_version"] == first["document_version"]
                assert next_result["source"]["identity"] == first["source"]["identity"]
            if not real:
                for case, status in [
                    ("ambiguous","ambiguous"), ("unresolved","unresolved"), ("outside","out_of_scope"),
                    ("ignored","out_of_scope"), ("reference","unresolved"), ("invalid_range","invalid_response"), ("bad_origin","invalid_response")
                ]:
                    mode.write_text(case)
                    for _ in range(4):
                        result = definition(mcp)
                        if result["status"] == status: break
                        assert result["status"] in ("warming","busy","timeout"), result
                    else: raise RuntimeError(f"expected {status} for {case}")
                mode.write_text("valid")
                assert definition(mcp,dir="src/client")["status"] == "out_of_scope"
                mode.write_text("stale")
                def mutate():
                    stop=time.monotonic()+10
                    while not seen.exists() and time.monotonic()<stop: time.sleep(.005)
                    if not seen.exists(): return
                    facade = root/"src/facade.rs"
                    stamp = facade.stat()
                    before = ((root/PATH).read_bytes(), (root/FIRST).read_bytes(), (root/OTHER).read_bytes())
                    facade.write_text(files["src/facade.rs"].replace("first","other"))
                    os.utime(facade,ns=(stamp.st_atime_ns,stamp.st_mtime_ns))
                    assert facade.stat().st_size == stamp.st_size and facade.stat().st_mtime_ns == stamp.st_mtime_ns
                    assert before == ((root/PATH).read_bytes(), (root/FIRST).read_bytes(), (root/OTHER).read_bytes())
                    go.write_text("changed")
                worker = threading.Thread(target=mutate,daemon=True)
                worker.start()
                stale = definition(mcp)
                worker.join(timeout=10)
                assert go.exists() and stale["status"] == "stale", stale
                mode.write_text("new")
            else:
                facade = root/"src/facade.rs"
                stamp=facade.stat()
                facade.write_text(files["src/facade.rs"].replace("first","other"))
                os.utime(facade,ns=(stamp.st_atime_ns,stamp.st_mtime_ns))
            recovered = expected(mcp,OTHER)
            assert recovered["generation"] != first["generation"], recovered
            if not real:
                mode.write_text("timeout")
                timed_out = definition(mcp)
                assert timed_out["status"] == "timeout", timed_out
                events = [json.loads(line) for line in trace.read_text().splitlines()]
                timed_out_pid = next(event["pid"] for event in reversed(events) if event["kind"] == "definition")
                assert definition(mcp)["status"] == "backoff"
                assert not Path(f"/proc/{timed_out_pid}").exists(), "timed out analyzer was not reaped"
        finally: mcp.close()
        if not real:
            mode.write_text("unsupported")
            mcp = MCP(binary,root,env)
            try:
                assert definition(mcp)["status"] == "unsupported"
            finally: mcp.close()
        print("PASS", "real analyzer" if real else "fake MCP definition scenarios", flush=True)

if __name__ == "__main__":
    if not sys.platform.startswith("linux") or len(sys.argv) not in (2,3):
        raise SystemExit("usage: python3 scripts/test-lsp-definition.py /path/to/astlens [--real]")
    if not all(os.environ.get(key) for key in ("ASTLENS_LSP_CARGO","ASTLENS_LSP_RUSTC")):
        raise SystemExit("provide canonical Cargo and rustc")
    if len(sys.argv) == 3 and sys.argv[2] != "--real": raise SystemExit("unknown argument")
    run(sys.argv[1], len(sys.argv) == 3)
