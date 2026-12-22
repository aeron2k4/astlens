//! Reproducible end-to-end benchmark using the real MCP stdio entry point.
//!
//! cargo build --release --locked
//! cargo run --release --locked --example mcp_bench -- target/release/astlens
//! Optional: set BENCH_FILES, BENCH_ROUNDS, BENCH_ROOT, BENCH_QUERY.
//! BENCH_ROOT is read-only; mutation probes run only on generated temp fixtures.
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, Stdio},
    sync::mpsc::{self, Receiver},
    thread,
    time::{Duration, Instant},
};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(180);

struct Client {
    child: Child,
    stdin: Option<ChildStdin>,
    messages: Receiver<Result<Value>>,
    id: u64,
}

impl Client {
    fn spawn(binary: &Path, root: &Path, cache: &Path, max_files: usize) -> Result<(Self, f64)> {
        let start = Instant::now();
        let mut child = Command::new(binary)
            .args(["--serve"])
            .arg(root)
            .env("ASTLENS_CACHE_DIR", cache)
            .env("ASTLENS_NO_CACHE", "0")
            .env("ASTLENS_MAX_FILES", max_files.to_string())
            .env("ASTLENS_CACHE_MB", "512")
            .env("ASTLENS_LOG", "off")
            .env_remove("ASTLENS_ROOT_FILE")
            .env_remove("ASTLENS_CLIENT")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .context("spawn astlens")?;
        let stdout = child.stdout.take().context("server stdout")?;
        let stdin = child.stdin.take().context("server stdin")?;
        let (tx, messages) = mpsc::sync_channel(8);
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let result = line
                    .map_err(anyhow::Error::from)
                    .and_then(|line| serde_json::from_str(&line).map_err(anyhow::Error::from));
                if tx.send(result).is_err() {
                    break;
                }
            }
        });
        let mut client = Self {
            child,
            stdin: Some(stdin),
            messages,
            id: 0,
        };
        let init = client.call(
            "initialize",
            json!({
                "protocolVersion":"2025-06-18","capabilities":{},
                "clientInfo":{"name":"astlens-benchmark","version":"1"}
            }),
        )?;
        ensure!(
            init["serverInfo"]["name"] == "astlens",
            "unexpected MCP server"
        );
        let elapsed = ms(start.elapsed());
        client.send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}))?;
        Ok((client, elapsed))
    }

    fn send(&mut self, value: Value) -> Result<()> {
        let stdin = self.stdin.as_mut().context("server stdin closed")?;
        serde_json::to_writer(&mut *stdin, &value)?;
        stdin.write_all(b"\n")?;
        stdin.flush()?;
        Ok(())
    }

    fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        self.id += 1;
        let id = self.id;
        self.send(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))?;
        let deadline = Instant::now() + REQUEST_TIMEOUT;
        loop {
            let msg = self
                .messages
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .context("MCP response timeout or closed channel")??;
            if msg["id"] == id {
                if msg.get("error").is_some() {
                    bail!("MCP error in {method}");
                }
                return msg.get("result").cloned().context("missing MCP result");
            }
        }
    }

    fn tool(&mut self, name: &str, args: Value) -> Result<(String, f64)> {
        let start = Instant::now();
        let result = self.call("tools/call", json!({"name":name,"arguments":args}))?;
        ensure!(result["isError"] != true, "tool {name} failed");
        let text = result["content"][0]["text"]
            .as_str()
            .context("missing tool text")?;
        Ok((text.to_owned(), ms(start.elapsed())))
    }

    fn rss_kib(&self) -> Option<u64> {
        #[cfg(target_os = "linux")]
        {
            let status = fs::read_to_string(format!("/proc/{}/status", self.child.id())).ok()?;
            status.lines().find_map(|line| {
                line.strip_prefix("VmRSS:")?
                    .split_whitespace()
                    .next()?
                    .parse()
                    .ok()
            })
        }
        #[cfg(not(target_os = "linux"))]
        {
            None
        }
    }

    fn close(mut self) -> Result<()> {
        self.stdin.take();
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            if let Some(status) = self.child.try_wait()? {
                ensure!(status.success(), "server exit failed");
                return Ok(());
            }
            thread::sleep(Duration::from_millis(10));
        }
        bail!("server did not exit after stdin closed")
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn ms(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}

fn quantile(samples: &mut [f64], percent: usize) -> f64 {
    samples.sort_by(f64::total_cmp);
    samples[(samples.len() * percent).div_ceil(100).saturating_sub(1)]
}

fn env_usize(key: &str, default: usize, max: usize) -> Result<usize> {
    let value = std::env::var(key)
        .ok()
        .map(|v| v.parse())
        .transpose()?
        .unwrap_or(default);
    ensure!((1..=max).contains(&value), "{key} out of range");
    Ok(value)
}

fn make_fixture(root: &Path, files: usize) -> Result<()> {
    for file in 0..files {
        let dir = root.join(format!("module_{:04}", file / 50));
        fs::create_dir_all(&dir)?;
        fs::write(
            dir.join(format!("file_{file:06}.rs")),
            format!(
                "pub fn worker_{file:06}(n: i32) -> i32 {{ helper(n) }}\nfn helper(n: i32) -> i32 {{ n + 1 }}\n"
            ),
        )?;
    }
    Ok(())
}

fn mutation_probe(client: &mut Client, root: &Path) -> Result<()> {
    let file = root.join("astlens_freshness_probe.rs");
    let search = |client: &mut Client, name: &str| -> Result<bool> {
        Ok(client
            .tool("search_symbols", json!({"query":name,"limit":8}))?
            .0
            .lines()
            .any(|line| line.starts_with("astlens_freshness_probe.rs:") && line.contains(name)))
    };
    ensure!(
        !search(client, "freshness_a")?,
        "fixture already contains probe name"
    );
    fs::write(&file, "pub fn freshness_a() {}\n")?;
    let created = search(client, "freshness_a")?;
    let modified = fs::metadata(&file)?.modified()?;
    fs::write(&file, "pub fn freshness_b() {}\n")?;
    // Preserving length and mtime catches cache keys that miss external edits.
    fs::File::options()
        .write(true)
        .open(&file)?
        .set_modified(modified)?;
    let edited = search(client, "freshness_b")? && !search(client, "freshness_a")?;
    fs::remove_file(&file)?;
    let deleted = !search(client, "freshness_b")?;
    println!("mutation: create={created} same_size_mtime_edit={edited} delete={deleted}");
    Ok(())
}

fn main() -> Result<()> {
    let binary = PathBuf::from(
        std::env::args_os()
            .nth(1)
            .context("usage: mcp_bench <astlens binary>")?,
    )
    .canonicalize()?;
    let files = env_usize("BENCH_FILES", 2_000, 100_000)?;
    let rounds = env_usize("BENCH_ROUNDS", 20, 200)?;
    let max_files = env_usize("BENCH_MAX_FILES", 20_000, 200_000)?;
    let scratch = tempfile::tempdir()?;
    let fixture = std::env::var_os("BENCH_ROOT").is_none();
    let root = if let Some(path) = std::env::var_os("BENCH_ROOT") {
        PathBuf::from(path).canonicalize()?
    } else {
        let root = scratch.path().join("corpus");
        make_fixture(&root, files)?;
        root
    };
    ensure!(root.is_dir(), "BENCH_ROOT is not a directory");
    let query = std::env::var("BENCH_QUERY").unwrap_or_else(|_| {
        if fixture {
            "helper".into()
        } else {
            "read".into()
        }
    });
    let cache = scratch.path().join("cache");
    fs::create_dir_all(&cache)?;
    let (mut client, startup) = Client::spawn(&binary, &root, &cache, max_files)?;
    println!(
        "corpus={} files={} rounds={rounds} max_files={max_files} cache=512MiB startup_ms={startup:.2}",
        if fixture {
            "synthetic Rust"
        } else {
            "external read-only"
        },
        if fixture {
            files.to_string()
        } else {
            "external".into()
        }
    );
    let queries = [
        ("search_symbols", json!({"query":query,"limit":50})),
        ("find_references", json!({"name":query,"limit":100})),
        ("codebase_map", json!({"max_tokens":2000})),
    ];
    for (tool, args) in &queries {
        let (first, cold) = client.tool(tool, args.clone())?;
        let mut samples = Vec::new();
        let mut identical = true;
        for _ in 0..rounds {
            let (result, elapsed) = client.tool(tool, args.clone())?;
            identical &= result == first;
            samples.push(elapsed);
        }
        let p50 = quantile(&mut samples, 50);
        let p95 = quantile(&mut samples, 95);
        println!(
            "{tool} first_ms={cold:.2} p50_ms={p50:.2} p95_ms={p95:.2} output_est_tokens={} identical={identical} rss_kib={:?}",
            first.len().div_ceil(4),
            client.rss_kib()
        );
    }
    client.close()?;
    let (mut restarted, startup) = Client::spawn(&binary, &root, &cache, max_files)?;
    let (_, elapsed) = restarted.tool("search_symbols", queries[0].1.clone())?;
    println!("restart startup_ms={startup:.2} first_search_ms={elapsed:.2}");
    if fixture && files < max_files {
        mutation_probe(&mut restarted, &root)?;
    }
    restarted.close()?;
    Ok(())
}
