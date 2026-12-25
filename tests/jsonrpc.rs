//! End-to-end JSON-RPC test: drive the server over an in-memory duplex
//! stream with raw MCP messages, exactly as a client would on stdio.

use std::fs;

use astlens::mcp::{AstLens, Workspace};
use rmcp::ServiceExt;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

struct Client {
    writer: tokio::io::WriteHalf<tokio::io::DuplexStream>,
    reader: BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>,
}

impl Client {
    async fn send(&mut self, msg: Value) {
        let mut line = serde_json::to_vec(&msg).unwrap();
        line.push(b'\n');
        self.writer.write_all(&line).await.unwrap();
    }

    /// Read until the response for `id` arrives, skipping notifications.
    async fn response(&mut self, id: i64) -> Value {
        loop {
            let mut line = String::new();
            let n = self.reader.read_line(&mut line).await.unwrap();
            assert!(n > 0, "server closed the stream");
            let msg: Value = serde_json::from_str(&line).expect("server wrote invalid JSON");
            assert_eq!(msg["jsonrpc"], "2.0");
            if msg.get("method").is_none() && msg["id"] == id {
                return msg;
            }
        }
    }

    async fn read_message(&mut self) -> Value {
        let mut line = String::new();
        let n = self.reader.read_line(&mut line).await.unwrap();
        assert!(n > 0, "server closed the stream");
        let msg: Value = serde_json::from_str(&line).expect("server wrote invalid JSON");
        assert_eq!(msg["jsonrpc"], "2.0");
        msg
    }

    async fn call_handling_roots(
        &mut self,
        id: i64,
        method: &str,
        params: Value,
        roots: &[Value],
    ) -> Value {
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
            .await;
        loop {
            let msg = self.read_message().await;
            if msg.get("method").and_then(Value::as_str) == Some("roots/list") {
                self.send(json!({
                    "jsonrpc": "2.0",
                    "id": msg["id"],
                    "result": {"roots": roots}
                }))
                .await;
                continue;
            }
            if msg.get("method").is_none() && msg["id"] == id {
                return msg;
            }
        }
    }

    async fn call(&mut self, id: i64, method: &str, params: Value) -> Value {
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
            .await;
        self.response(id).await
    }
}

fn tool_text(resp: &Value) -> &str {
    // The whole answer names what was wrong: a bare `unwrap` on it says only
    // that a field was missing.
    resp["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("no tool text in {resp}"))
}

#[tokio::test]
async fn mcp_session_over_jsonrpc() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("app.py"),
        "class App:\n    def run(self):\n        return 1\n",
    )
    .unwrap();

    let (server_io, client_io) = tokio::io::duplex(64 * 1024);
    let server = AstLens::new(Workspace::new(dir.path()).unwrap());
    let handle = tokio::spawn(async move {
        server
            .serve(server_io)
            .await
            .unwrap()
            .waiting()
            .await
            .unwrap();
    });

    let (r, w) = tokio::io::split(client_io);
    let mut client = Client {
        writer: w,
        reader: BufReader::new(r),
    };

    let init = client
        .call(
            1,
            "initialize",
            json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "test", "version": "0"}
            }),
        )
        .await;
    assert_eq!(init["result"]["serverInfo"]["name"], "astlens");
    assert!(init["result"]["capabilities"]["tools"].is_object());
    let guidance = init["result"]["instructions"].as_str().unwrap();
    for phrase in [
        "Task-first code navigation",
        "After 2–3 retrieval calls, reassess",
        "including config/docs",
        "read the small file once or batch exact definitions",
        "if evidence is sufficient, make the change and test it",
        "checkpoint, not a cap",
        "Avoid search_text/read_lines loops",
    ] {
        assert!(guidance.contains(phrase), "missing guidance: {phrase}");
    }
    client
        .send(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
        .await;

    let list = client.call(2, "tools/list", json!({})).await;
    let tools = list["result"]["tools"].as_array().unwrap();
    for (name, phrase) in [
        ("get_context", "edit when sufficient"),
        ("read_symbols", "retrieve only missing evidence"),
        ("read_file_pruned", "Prefer one read for a small file"),
        ("get_context", "including config keys/docs"),
        ("search_text", "Fallback for raw"),
        ("read_lines", "Fallback for a known line range"),
        ("codebase_map", "not a prerequisite for targeted edits"),
    ] {
        let tool = tools.iter().find(|tool| tool["name"] == name).unwrap();
        let description = tool["description"].as_str().unwrap();
        assert!(description.contains(phrase), "{name}: {description}");
    }
    let mut names: Vec<&str> = list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    names.sort();
    assert_eq!(
        names,
        [
            "changed_symbols",
            "codebase_map",
            "find_definition",
            "find_references",
            "get_context",
            "get_file_outline",
            "git_status",
            "insert_symbol",
            "list_files",
            "read_file_pruned",
            "read_lines",
            "read_symbol",
            "read_symbols",
            "replace_lines",
            "replace_symbol",
            "replace_text",
            "search_symbols",
            "search_text",
            "symbol_call_graph"
        ]
    );
    let search_tool = list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "search_symbols")
        .unwrap();
    assert_eq!(search_tool["inputSchema"]["required"], json!(["query"]));

    // Every tool states all four hints as booleans: OpenAI's directory rejects
    // a tool where any of them is missing.
    let writers = [
        "insert_symbol",
        "replace_lines",
        "replace_symbol",
        "replace_text",
    ];
    for tool in list["result"]["tools"].as_array().unwrap() {
        let name = tool["name"].as_str().unwrap();
        let annotations = tool
            .pointer("/annotations")
            .unwrap_or_else(|| panic!("{name}: no annotations"));
        for hint in [
            "readOnlyHint",
            "destructiveHint",
            "idempotentHint",
            "openWorldHint",
        ] {
            assert!(
                annotations[hint].is_boolean(),
                "{name}: {hint} missing or not a boolean"
            );
        }
        assert_eq!(
            annotations["openWorldHint"], false,
            "{name} only touches the local filesystem"
        );
        assert_eq!(
            annotations["readOnlyHint"],
            !writers.contains(&name),
            "{name}: readOnlyHint"
        );
        assert_eq!(
            annotations["destructiveHint"],
            matches!(name, "replace_lines" | "replace_symbol" | "replace_text"),
            "{name}: destructiveHint"
        );
    }

    let outline = client
        .call(
            3,
            "tools/call",
            json!({"name": "get_file_outline", "arguments": {"path": "app.py"}}),
        )
        .await;
    assert_ne!(outline["result"]["isError"], true);
    assert!(tool_text(&outline).contains("  def run(self) [method] L2-3"));

    let symbol = client
        .call(
            4,
            "tools/call",
            json!({"name": "read_symbol", "arguments": {"path": "app.py", "name": "App::run"}}),
        )
        .await;
    assert!(tool_text(&symbol).contains("3\t        return 1"));

    let refs = client
        .call(
            7,
            "tools/call",
            json!({"name": "find_references", "arguments": {"name": "run", "include_definitions": true}}),
        )
        .await;
    assert_eq!(
        tool_text(&refs),
        "app.py:2:9: def run(self):  [definition]  [in App]\n"
    );

    let map = client
        .call(
            13,
            "tools/call",
            json!({"name": "codebase_map", "arguments": {"max_tokens": 500}}),
        )
        .await;
    assert_eq!(
        tool_text(&map),
        ".: 2 symbols in 1 of 1 file, the ones other files use most\n\
         app.py\n  class App [class] L1-3\n    def run(self) [method] L2-3\n"
    );
    let hybrid_map = client
        .call(
            61,
            "tools/call",
            json!({"name": "codebase_map", "arguments": {"max_tokens": 500, "mode": "hybrid"}}),
        )
        .await;
    assert_eq!(
        tool_text(&hybrid_map),
        format!(
            "mode: AST fallback (no sampled Rust files); no semantic edges verified\n{}",
            tool_text(&map)
        )
    );
    let explicit_ast = client
        .call(
            62,
            "tools/call",
            json!({"name": "codebase_map", "arguments": {"max_tokens": 500, "mode": "ast"}}),
        )
        .await;
    assert_eq!(tool_text(&explicit_ast), tool_text(&map));

    let text = client
        .call(
            8,
            "tools/call",
            json!({"name": "search_text", "arguments": {"pattern": "return"}}),
        )
        .await;
    assert_eq!(tool_text(&text), "app.py:3: return 1  [in App::run]\n");

    let replaced = client
        .call(
            9,
            "tools/call",
            json!({"name": "replace_symbol", "arguments": {
                "path": "app.py",
                "name": "App::run",
                "new_source": "    def run(self):\n        return 2\n"
            }}),
        )
        .await;
    assert_ne!(replaced["result"]["isError"], true);
    let text = client
        .call(
            10,
            "tools/call",
            json!({"name": "search_text", "arguments": {"pattern": "return"}}),
        )
        .await;
    assert_eq!(tool_text(&text), "app.py:3: return 2  [in App::run]\n");

    // Tool failures surface as isError results, not protocol errors.
    let missing = client
        .call(
            5,
            "tools/call",
            json!({"name": "get_file_outline", "arguments": {"path": "nope.rs"}}),
        )
        .await;
    assert_eq!(missing["result"]["isError"], true);
    assert!(tool_text(&missing).contains("no such path"));

    // Bad arguments come back as a tool error the model can correct.
    let invalid = client
        .call(
            6,
            "tools/call",
            json!({"name": "search_symbols", "arguments": {}}),
        )
        .await;
    assert_eq!(invalid["result"]["isError"], true);
    assert!(tool_text(&invalid).contains("missing field `query`"));

    // Editing tools write through the protocol and show up in later reads.
    let inserted = client
        .call(
            11,
            "tools/call",
            json!({"name": "insert_symbol", "arguments": {
                "path": "app.py",
                "after": "App::run",
                "new_source": "    def stop(self):\n        return 0\n"
            }}),
        )
        .await;
    assert_ne!(inserted["result"]["isError"], true, "{inserted}");
    assert_eq!(
        tool_text(&inserted),
        "inserted 2 lines after App::run in app.py, starting at line 5\n"
    );
    let stop = client
        .call(
            12,
            "tools/call",
            json!({"name": "read_symbol", "arguments": {"path": "app.py", "name": "App::stop"}}),
        )
        .await;
    assert_eq!(
        tool_text(&stop),
        "// app.py:5-6 [method] App::stop\n5\t    def stop(self):\n6\t        return 0\n"
    );
    let batch = client
        .call(
            50,
            "tools/call",
            json!({"name": "read_symbol", "arguments": {"path": "app.py", "names": ["App::run", "App::stop"]}}),
        )
        .await;
    assert_ne!(batch["result"]["isError"], true, "{batch}");
    assert_eq!(
        tool_text(&batch),
        "// app.py:2-3 [method] App::run\n2\t    def run(self):\n3\t        return 2\n\
         // app.py:5-6 [method] App::stop\n5\t    def stop(self):\n6\t        return 0\n"
    );

    // The other tools answer over the protocol too.
    let calls = [
        (
            json!({"name": "search_symbols", "arguments": {"query": "stop"}}),
            "app.py:5-6 [method] App::stop — def stop(self)\n",
        ),
        (
            json!({"name": "search_symbols", "arguments": {"query": "stop", "dir": "app.py"}}),
            "app.py:5-6 [method] App::stop — def stop(self)\n",
        ),
        (json!({"name": "list_files", "arguments": {}}), "app.py\n"),
        (
            json!({"name": "read_lines", "arguments": {"path": "app.py", "start": 5, "end": 5}}),
            "// app.py:5-5 of 6 lines\n5\t    def stop(self):\n",
        ),
        (
            json!({"name": "replace_text", "arguments": {
                "path": "app.py",
                "edits": [{"old_text": "return 0", "new_text": "return 3"}]
            }}),
            "app.py: applied 1 edit, at line 6\n",
        ),
        (
            json!({"name": "replace_lines", "arguments": {
                "path": "app.py", "start": 6, "end": 6,
                "expect": "        return 3", "new_source": "        return 4"
            }}),
            "app.py: lines 6-6 are now 1 line\n",
        ),
        (
            json!({"name": "read_file_pruned", "arguments": {"path": "app.py"}}),
            "// app.py | strategy=full | ~22/4000 tokens\n\
             class App:\n    def run(self):\n        return 2\n\n    def stop(self):\n        return 4\n",
        ),
    ];
    for (id, (params, expected)) in (40..).zip(calls) {
        let resp = client.call(id, "tools/call", params.clone()).await;
        assert_ne!(resp["result"]["isError"], true, "{params}: {resp}");
        assert_eq!(tool_text(&resp), expected, "{params}");
    }

    // Edit failures are tool errors and leave the file untouched.
    let before = fs::read_to_string(dir.path().join("app.py")).unwrap();
    let cases = [
        (
            json!({"name": "insert_symbol", "arguments": {
                "path": "app.py", "after": "App::run", "before": "App::stop", "new_source": "x = 1"
            }}),
            "pass `after` or `before`, not both",
        ),
        (
            json!({"name": "insert_symbol", "arguments": {"path": "app.py", "new_source": "def broken(:"}}),
            "has syntax errors",
        ),
        (
            json!({"name": "replace_symbol", "arguments": {"path": "app.py", "name": "App::run"}}),
            "missing field `new_source`",
        ),
        (
            json!({"name": "replace_symbol", "arguments": {
                "path": "../outside.py", "name": "f", "new_source": ""
            }}),
            "no such path",
        ),
        (
            json!({"name": "search_symbols", "arguments": {"query": "run", "limit": "ten"}}),
            "invalid type",
        ),
        // The fixture is not a git repository.
        (
            json!({"name": "changed_symbols", "arguments": {}}),
            "git diff failed",
        ),
        (
            json!({"name": "git_status", "arguments": {}}),
            "git status failed",
        ),
        (
            json!({"name": "read_symbol", "arguments": {"path": "app.py"}}),
            "pass `name` or `names`",
        ),
        (
            json!({"name": "read_symbol", "arguments": {
                "path": "app.py", "name": "App::run", "names": ["App::stop"]
            }}),
            "not both",
        ),
    ];
    for (id, (params, expected)) in (13..).zip(cases) {
        let resp = client.call(id, "tools/call", params.clone()).await;
        assert_eq!(resp["result"]["isError"], true, "{params}: {resp}");
        assert!(
            tool_text(&resp).contains(expected),
            "{params}: {}",
            tool_text(&resp)
        );
    }
    assert_eq!(
        fs::read_to_string(dir.path().join("app.py")).unwrap(),
        before
    );

    // Protocol-level mistakes are JSON-RPC errors, not tool results.
    let unknown_tool = client
        .call(
            30,
            "tools/call",
            json!({"name": "no_such_tool", "arguments": {}}),
        )
        .await;
    assert!(unknown_tool["error"].is_object(), "{unknown_tool}");
    let unknown_method = client.call(31, "no/such/method", json!({})).await;
    assert_eq!(unknown_method["error"]["code"], -32601, "{unknown_method}");

    fs::write(
        dir.path().join("calls.rs"),
        "fn root() { next(); } fn next() {} fn caller() { root(); }",
    )
    .unwrap();

    let calls = client.call(
        60,
        "tools/call",
        json!({"name":"symbol_call_graph","arguments":{"path":"calls.rs","name":"root","depth":1}}),
    ).await;
    assert_ne!(calls["result"]["isError"], true);
    assert!(tool_text(&calls).contains("callee [candidate]"), "{calls}");
    assert!(tool_text(&calls).contains("caller [candidate"), "{calls}");
    assert!(tool_text(&calls).contains("fingerprint"), "{calls}");

    drop(client);
    handle.await.unwrap();
}

#[tokio::test]
async fn lua_navigation_over_jsonrpc() {
    let dir = tempfile::tempdir().unwrap();
    let original_symbol = "local function greet(name)\n    return \"Hello, \" .. name\nend";
    let suffix = "\n-- greet(\"comment\")\nlocal example = \"greet('string')\"\nprint(greet(\"Lua\"), example)\n";
    let path = dir.path().join("main.lua");
    fs::write(&path, format!("{original_symbol}{suffix}")).unwrap();

    let (server_io, client_io) = tokio::io::duplex(64 * 1024);
    let server = AstLens::new(Workspace::new(dir.path()).unwrap());
    let handle = tokio::spawn(async move {
        server
            .serve(server_io)
            .await
            .unwrap()
            .waiting()
            .await
            .unwrap();
    });
    let (r, w) = tokio::io::split(client_io);
    let mut client = Client {
        writer: w,
        reader: BufReader::new(r),
    };
    let init = client
        .call(
            1,
            "initialize",
            json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "lua-test", "version": "0"}
            }),
        )
        .await;
    assert!(
        init["result"]["capabilities"]["tools"].is_object(),
        "{init}"
    );
    client
        .send(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
        .await;

    let outline = client
        .call(
            2,
            "tools/call",
            json!({"name": "get_file_outline", "arguments": {"path": "main.lua"}}),
        )
        .await;
    assert_ne!(outline["result"]["isError"], true, "{outline}");
    assert!(tool_text(&outline).contains("[function] L1-3"), "{outline}");
    assert!(tool_text(&outline).contains("greet"), "{outline}");

    let symbol = client
        .call(
            3,
            "tools/call",
            json!({"name": "read_symbol", "arguments": {"path": "main.lua", "name": "greet"}}),
        )
        .await;
    assert_ne!(symbol["result"]["isError"], true, "{symbol}");
    assert_eq!(
        tool_text(&symbol),
        "// main.lua:1-3 [function] greet\n1\tlocal function greet(name)\n2\t    return \"Hello, \" .. name\n3\tend\n"
    );

    // Identifier references include the call, never lookalikes in comments or strings.
    let refs = client
        .call(
            4,
            "tools/call",
            json!({"name": "find_references", "arguments": {
                "name": "greet", "dir": "main.lua", "include_definitions": true
            }}),
        )
        .await;
    assert_ne!(refs["result"]["isError"], true, "{refs}");
    let references: Vec<_> = tool_text(&refs).lines().collect();
    assert_eq!(references.len(), 2, "{refs}");
    assert!(references[0].starts_with("main.lua:1:"), "{refs}");
    assert!(references[1].starts_with("main.lua:6:"), "{refs}");

    drop(client);
    handle.await.unwrap();
}

#[tokio::test]
async fn php_navigation_over_jsonrpc() {
    let dir = tempfile::tempdir().unwrap();
    let source = "<?php\nnamespace Acme\\Shop;\nclass Greeter {\n    public function greet(string $name): string {\n        return \"Hello, \" . $name;\n    }\n}\n// greet(\"comment\")\n$example = \"greet('string')\";\n$greeter = new Greeter();\necho $greeter->greet(\"PHP\");\n";
    fs::write(dir.path().join("main.php"), source).unwrap();

    let (server_io, client_io) = tokio::io::duplex(64 * 1024);
    let server = AstLens::new(Workspace::new(dir.path()).unwrap());
    let handle = tokio::spawn(async move {
        server
            .serve(server_io)
            .await
            .unwrap()
            .waiting()
            .await
            .unwrap();
    });
    let (r, w) = tokio::io::split(client_io);
    let mut client = Client {
        writer: w,
        reader: BufReader::new(r),
    };
    let init = client
        .call(
            1,
            "initialize",
            json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "php-test", "version": "0"}
            }),
        )
        .await;
    assert!(
        init["result"]["capabilities"]["tools"].is_object(),
        "{init}"
    );
    client
        .send(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
        .await;

    let outline = client
        .call(
            2,
            "tools/call",
            json!({"name": "get_file_outline", "arguments": {"path": "main.php"}}),
        )
        .await;
    assert_ne!(outline["result"]["isError"], true, "{outline}");
    for expected in [
        "Acme",
        "Shop",
        "Greeter",
        "greet",
        "[module]",
        "[class] L3-7",
        "[method] L4-6",
    ] {
        assert!(tool_text(&outline).contains(expected), "{outline}");
    }

    let symbol = client
        .call(
            3,
            "tools/call",
            json!({"name": "read_symbol", "arguments": {
                "path": "main.php", "name": "Acme::Shop::Greeter::greet"
            }}),
        )
        .await;
    assert_ne!(symbol["result"]["isError"], true, "{symbol}");
    let lines: Vec<_> = tool_text(&symbol).lines().collect();
    assert_eq!(lines.len(), 4, "{symbol}");
    assert!(lines[0].starts_with("// main.php:4-6 [method]"), "{symbol}");
    assert_eq!(
        lines[1],
        "4\t    public function greet(string $name): string {"
    );
    assert_eq!(lines[2], "5\t        return \"Hello, \" . $name;");
    assert_eq!(lines[3], "6\t    }");

    // Identifier references include the call, never lookalikes in comments or strings.
    let refs = client
        .call(
            4,
            "tools/call",
            json!({"name": "find_references", "arguments": {
                "name": "greet", "dir": "main.php", "include_definitions": true
            }}),
        )
        .await;
    assert_ne!(refs["result"]["isError"], true, "{refs}");
    let references: Vec<_> = tool_text(&refs).lines().collect();
    assert_eq!(references.len(), 2, "{refs}");
    assert!(references[0].starts_with("main.php:4:"), "{refs}");
    assert!(references[1].starts_with("main.php:11:"), "{refs}");

    drop(client);
    handle.await.unwrap();
}

#[tokio::test]
async fn kotlin_navigation_over_jsonrpc() {
    let dir = tempfile::tempdir().unwrap();
    let source = "class Greeter {\n    fun greet(name: String): String {\n        return \"Hello, \" + name\n    }\n}\n// greet(\"comment\")\nval example = \"greet('string')\"\nfun main() {\n    Greeter().greet(\"Kotlin\")\n}\n";
    fs::write(dir.path().join("Main.kt"), source).unwrap();

    let (server_io, client_io) = tokio::io::duplex(64 * 1024);
    let server = AstLens::new(Workspace::new(dir.path()).unwrap());
    let handle = tokio::spawn(async move {
        server
            .serve(server_io)
            .await
            .unwrap()
            .waiting()
            .await
            .unwrap();
    });
    let (r, w) = tokio::io::split(client_io);
    let mut client = Client {
        writer: w,
        reader: BufReader::new(r),
    };
    let init = client
        .call(
            1,
            "initialize",
            json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "kotlin-test", "version": "0"}
            }),
        )
        .await;
    assert!(
        init["result"]["capabilities"]["tools"].is_object(),
        "{init}"
    );
    client
        .send(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
        .await;

    let outline = client
        .call(
            2,
            "tools/call",
            json!({"name": "get_file_outline", "arguments": {"path": "Main.kt"}}),
        )
        .await;
    assert_ne!(outline["result"]["isError"], true, "{outline}");
    for expected in ["Greeter", "greet", "[class] L1-5", "[method] L2-4"] {
        assert!(tool_text(&outline).contains(expected), "{outline}");
    }

    let symbol = client
        .call(
            3,
            "tools/call",
            json!({"name": "read_symbol", "arguments": {
                "path": "Main.kt", "name": "Greeter::greet"
            }}),
        )
        .await;
    assert_ne!(symbol["result"]["isError"], true, "{symbol}");
    let lines: Vec<_> = tool_text(&symbol).lines().collect();
    assert_eq!(lines.len(), 4, "{symbol}");
    assert!(lines[0].starts_with("// Main.kt:2-4 [method]"), "{symbol}");
    assert_eq!(lines[1], "2\t    fun greet(name: String): String {");
    assert_eq!(lines[2], "3\t        return \"Hello, \" + name");
    assert_eq!(lines[3], "4\t    }");

    // Identifier references include the call, never lookalikes in comments or strings.
    let refs = client
        .call(
            4,
            "tools/call",
            json!({"name": "find_references", "arguments": {
                "name": "greet", "dir": "Main.kt", "include_definitions": true
            }}),
        )
        .await;
    assert_ne!(refs["result"]["isError"], true, "{refs}");
    let references: Vec<_> = tool_text(&refs).lines().collect();
    assert_eq!(references.len(), 2, "{refs}");
    assert!(references[0].starts_with("Main.kt:2:"), "{refs}");
    assert!(references[1].starts_with("Main.kt:9:"), "{refs}");

    drop(client);
    handle.await.unwrap();
}

#[tokio::test]
async fn swift_navigation_over_jsonrpc() {
    let dir = tempfile::tempdir().unwrap();
    let source = "class Greeter {\n    func greet(_ name: String) -> String {\n        return \"Hello, \" + name\n    }\n}\n// greet(\"comment\")\nlet example = \"greet('string')\"\nfunc main() {\n    Greeter().greet(\"Swift\")\n}\n";
    fs::write(dir.path().join("main.swift"), source).unwrap();

    let (server_io, client_io) = tokio::io::duplex(64 * 1024);
    let server = AstLens::new(Workspace::new(dir.path()).unwrap());
    let handle = tokio::spawn(async move {
        server
            .serve(server_io)
            .await
            .unwrap()
            .waiting()
            .await
            .unwrap();
    });
    let (r, w) = tokio::io::split(client_io);
    let mut client = Client {
        writer: w,
        reader: BufReader::new(r),
    };
    let init = client
        .call(
            1,
            "initialize",
            json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "swift-test", "version": "0"}
            }),
        )
        .await;
    assert!(
        init["result"]["capabilities"]["tools"].is_object(),
        "{init}"
    );
    client
        .send(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
        .await;

    let outline = client
        .call(
            2,
            "tools/call",
            json!({"name": "get_file_outline", "arguments": {"path": "main.swift"}}),
        )
        .await;
    assert_ne!(outline["result"]["isError"], true, "{outline}");
    for expected in ["Greeter", "greet", "main", "[class] L1-5", "[method] L2-4"] {
        assert!(tool_text(&outline).contains(expected), "{outline}");
    }

    let symbol = client
        .call(
            3,
            "tools/call",
            json!({"name": "read_symbol", "arguments": {
                "path": "main.swift", "name": "Greeter::greet"
            }}),
        )
        .await;
    assert_ne!(symbol["result"]["isError"], true, "{symbol}");
    let lines: Vec<_> = tool_text(&symbol).lines().collect();
    assert_eq!(lines.len(), 4, "{symbol}");
    assert!(
        lines[0].starts_with("// main.swift:2-4 [method]"),
        "{symbol}"
    );
    assert_eq!(lines[1], "2\t    func greet(_ name: String) -> String {");
    assert_eq!(lines[2], "3\t        return \"Hello, \" + name");
    assert_eq!(lines[3], "4\t    }");

    // Identifier references include the call, never lookalikes in comments or strings.
    let refs = client
        .call(
            4,
            "tools/call",
            json!({"name": "find_references", "arguments": {
                "name": "greet", "dir": "main.swift", "include_definitions": true
            }}),
        )
        .await;
    assert_ne!(refs["result"]["isError"], true, "{refs}");
    let references: Vec<_> = tool_text(&refs).lines().collect();
    assert_eq!(references.len(), 2, "{refs}");
    assert!(references[0].starts_with("main.swift:2:"), "{refs}");
    assert!(references[1].starts_with("main.swift:9:"), "{refs}");

    drop(client);
    handle.await.unwrap();
}

#[tokio::test]
async fn dart_navigation_over_jsonrpc() {
    let dir = tempfile::tempdir().unwrap();
    let source = "class Greeter {\n  String greet(String name) {\n    return 'Hello, ' + name;\n  }\n}\n// greet('comment')\nconst example = \"greet('string')\";\nvoid main() {\n  Greeter().greet('Dart');\n}\n";
    fs::write(dir.path().join("main.dart"), source).unwrap();

    let (server_io, client_io) = tokio::io::duplex(64 * 1024);
    let server = AstLens::new(Workspace::new(dir.path()).unwrap());
    let handle = tokio::spawn(async move {
        server
            .serve(server_io)
            .await
            .unwrap()
            .waiting()
            .await
            .unwrap();
    });
    let (r, w) = tokio::io::split(client_io);
    let mut client = Client {
        writer: w,
        reader: BufReader::new(r),
    };
    let init = client
        .call(
            1,
            "initialize",
            json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "dart-test", "version": "0"}
            }),
        )
        .await;
    assert!(
        init["result"]["capabilities"]["tools"].is_object(),
        "{init}"
    );
    client
        .send(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
        .await;

    let outline = client
        .call(
            2,
            "tools/call",
            json!({"name": "get_file_outline", "arguments": {"path": "main.dart"}}),
        )
        .await;
    assert_ne!(outline["result"]["isError"], true, "{outline}");
    for expected in ["Greeter", "greet", "main", "[class] L1-5", "[method] L2-4"] {
        assert!(tool_text(&outline).contains(expected), "{outline}");
    }

    let symbol = client
        .call(
            3,
            "tools/call",
            json!({"name": "read_symbol", "arguments": {
                "path": "main.dart", "name": "Greeter::greet"
            }}),
        )
        .await;
    assert_ne!(symbol["result"]["isError"], true, "{symbol}");
    let lines: Vec<_> = tool_text(&symbol).lines().collect();
    assert_eq!(lines.len(), 4, "{symbol}");
    assert!(
        lines[0].starts_with("// main.dart:2-4 [method]"),
        "{symbol}"
    );
    assert_eq!(lines[1], "2\t  String greet(String name) {");
    assert_eq!(lines[2], "3\t    return 'Hello, ' + name;");
    assert_eq!(lines[3], "4\t  }");

    // Identifier references include the call, never lookalikes in comments or strings.
    let refs = client
        .call(
            4,
            "tools/call",
            json!({"name": "find_references", "arguments": {
                "name": "greet", "dir": "main.dart", "include_definitions": true
            }}),
        )
        .await;
    assert_ne!(refs["result"]["isError"], true, "{refs}");
    let references: Vec<_> = tool_text(&refs).lines().collect();
    assert_eq!(references.len(), 2, "{refs}");
    assert!(references[0].starts_with("main.dart:2:"), "{refs}");
    assert!(references[1].starts_with("main.dart:9:"), "{refs}");

    drop(client);
    handle.await.unwrap();
}

fn path_to_file_uri(path: &std::path::Path) -> String {
    let s = path.to_string_lossy().replace('\\', "/");
    if s.starts_with('/') {
        format!("file://{s}")
    } else {
        format!("file:///{s}")
    }
}

#[tokio::test]
async fn mcp_roots_override_implicit_workspace_and_update_on_change() {
    let dir_a = tempfile::tempdir().unwrap();
    let dir_b = tempfile::tempdir().unwrap();
    fs::write(dir_a.path().join("alpha.py"), "def alpha(): pass\n").unwrap();
    fs::write(dir_b.path().join("beta.py"), "def beta(): pass\n").unwrap();

    let fs_root = dir_a
        .path()
        .canonicalize()
        .unwrap()
        .ancestors()
        .last()
        .unwrap()
        .to_path_buf();
    let (server_io, client_io) = tokio::io::duplex(64 * 1024);
    let server = AstLens::new(Workspace::new(fs_root).unwrap().with_implicit_root());
    let handle = tokio::spawn(async move {
        server
            .serve(server_io)
            .await
            .unwrap()
            .waiting()
            .await
            .unwrap();
    });

    let (r, w) = tokio::io::split(client_io);
    let mut client = Client {
        writer: w,
        reader: BufReader::new(r),
    };

    let init = client
        .call(
            1,
            "initialize",
            json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {"roots": {"listChanged": true}},
                "clientInfo": {"name": "test", "version": "0"}
            }),
        )
        .await;
    assert_eq!(init["result"]["serverInfo"]["name"], "astlens");
    client
        .send(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
        .await;

    let roots_a = vec![json!({"uri": path_to_file_uri(dir_a.path())})];
    let listed = client
        .call_handling_roots(
            2,
            "tools/call",
            json!({"name": "list_files", "arguments": {}}),
            &roots_a,
        )
        .await;
    assert_ne!(listed["result"]["isError"], true, "{listed}");
    assert_eq!(tool_text(&listed), "alpha.py\n");

    let roots_b = vec![json!({"uri": path_to_file_uri(dir_b.path())})];
    client
        .send(json!({"jsonrpc": "2.0", "method": "notifications/roots/list_changed"}))
        .await;
    loop {
        let msg = client.read_message().await;
        if msg.get("method").and_then(Value::as_str) == Some("roots/list") {
            client
                .send(json!({
                    "jsonrpc": "2.0",
                    "id": msg["id"],
                    "result": {"roots": roots_b}
                }))
                .await;
            break;
        }
    }

    let mut last_text = String::new();
    for id in 3..25 {
        let resp = client
            .call(
                id,
                "tools/call",
                json!({"name": "list_files", "arguments": {}}),
            )
            .await;
        last_text = tool_text(&resp).to_string();
        if last_text == "beta.py\n" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(last_text, "beta.py\n");

    drop(client);
    handle.await.unwrap();
}
