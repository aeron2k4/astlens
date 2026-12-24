//! Reproducible end-to-end benchmark using the real MCP stdio entry point.
//!
//! cargo build --release --locked
//! cargo run --release --locked --example mcp_bench -- target/release/astlens
//! Optional: set BENCH_FILES, BENCH_ROUNDS, BENCH_ROOT, BENCH_QUERY.
//! BENCH_ROOT is read-only; mutation probes run only on generated temp fixtures.
//! BENCH_MAP_DETAIL=1 emits per-request timing, status and map-body digest.
//! BENCH_AST_MAP_ONLY=1 runs focused AST-only latency without an active RSS sampler.
//! BENCH_HYBRID_MAP=1 benchmarks AST/hybrid map only on a user-trusted
//! BENCH_ROOT. Requires ASTLENS_LSP_TRUSTED_ROOT and ASTLENS_LSP_RUST_ANALYZER.
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::fmt::Write as _;
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver},
    },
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

// Sample the actual MCP process and its descendants (LSP and toolchain
// children) while a request is active. These are sampled RSS maxima, not a
// hard cap or unique memory accounting; shared pages may be counted twice.
#[cfg(target_os = "linux")]
fn sampled_rss(pid: u32) -> Option<(u64, u64)> {
    use std::collections::BTreeSet;
    fn rss(pid: u32) -> Option<u64> {
        let status = fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
        status.lines().find_map(|line| {
            line.strip_prefix("VmRSS:")?
                .split_whitespace()
                .next()?
                .parse()
                .ok()
        })
    }
    let parent = rss(pid)?;
    let mut seen = BTreeSet::new();
    let mut pending = vec![pid];
    let mut child_rss = 0u64;
    while let Some(p) = pending.pop() {
        if !seen.insert(p) {
            continue;
        }
        if seen.len() > 64 {
            return None;
        }
        if p != pid {
            child_rss = child_rss.saturating_add(rss(p).unwrap_or(0));
        }
        // A server can be spawned by a worker thread rather than the main
        // thread, so inspect the children files of its tasks.
        if let Ok(tasks) = fs::read_dir(format!("/proc/{p}/task")) {
            for task in tasks.flatten() {
                if let Ok(children) = fs::read_to_string(task.path().join("children")) {
                    pending.extend(
                        children
                            .split_whitespace()
                            .filter_map(|s| s.parse::<u32>().ok()),
                    );
                }
            }
        }
    }
    Some((parent, child_rss))
}

#[cfg(not(target_os = "linux"))]
fn sampled_rss(_pid: u32) -> Option<(u64, u64)> {
    None
}

type MapSample = (String, f64, Option<(u64, u64)>);

fn map_sample(client: &mut Client, args: Value) -> Result<MapSample> {
    let stop = AtomicBool::new(false);
    let pid = client.child.id();
    thread::scope(|scope| {
        let sampler = scope.spawn(|| {
            let mut peak = None::<(u64, u64)>;
            let deadline = Instant::now() + REQUEST_TIMEOUT;
            while !stop.load(Ordering::Relaxed) && Instant::now() < deadline {
                if let Some((parent, children)) = sampled_rss(pid) {
                    let old = peak.unwrap_or_default();
                    peak = Some((old.0.max(parent), old.1.max(children)));
                }
                thread::sleep(Duration::from_millis(25));
            }
            peak
        });
        let output = client.tool("codebase_map", args);
        stop.store(true, Ordering::Relaxed);
        let peak = sampler.join().ok().flatten();
        output.map(|(text, elapsed)| (text, elapsed, peak))
    })
}

fn describe_map_sample(mode: &str, round: usize, text: &str, ms: f64) {
    // Do not emit repository source or symbol names. AST mode has no
    // enrichment header; hybrid's status is separate from the map body.
    let (status, body) = if mode == "hybrid" {
        match text.split_once('\n') {
            Some((header, body))
                if header.starts_with("mode: hybrid")
                    || header.starts_with("mode: AST fallback") =>
            {
                (header, body)
            }
            _ => ("unexpected hybrid status", text),
        }
    } else {
        ("AST", text)
    };
    let mut digest = String::with_capacity(64);
    for byte in Sha256::digest(body.as_bytes()) {
        write!(digest, "{byte:02x}").expect("format digest");
    }
    println!("sample mode={mode} round={round} ms={ms:.2} body_sha256={digest} status={status}");
}

/// AST-only comparison without a concurrent sampler or prerequisite analyzer.
/// Run separate processes in interleaved order and compare all warm samples,
/// not just averages of per-process quantiles.
fn ast_map_bench(
    binary: &Path,
    root: &Path,
    cache: &Path,
    max_files: usize,
    rounds: usize,
) -> Result<()> {
    let focus: Vec<String> = std::env::var("BENCH_MAP_FOCUS").ok().into_iter().collect();
    let tokens = env_usize("BENCH_MAP_TOKENS", 2000, 100_000)?;
    let detail = std::env::var_os("BENCH_MAP_DETAIL").is_some_and(|v| v == "1");
    let (mut client, startup) = Client::spawn(binary, root, cache, max_files)?;
    let args = json!({"mode":"ast","focus":focus,"max_tokens":tokens});
    let (first, cold) = client.tool("codebase_map", args.clone())?;
    if detail {
        describe_map_sample("ast", 0, &first, cold);
    }
    let mut samples = Vec::with_capacity(rounds);
    let mut identical = true;
    for round in 1..=rounds {
        let (text, elapsed) = client.tool("codebase_map", args.clone())?;
        identical &= first == text;
        if detail {
            describe_map_sample("ast", round, &text, elapsed);
        }
        samples.push(elapsed);
    }
    let p50 = quantile(&mut samples, 50);
    let p95 = quantile(&mut samples, 95);
    println!(
        "ast startup_ms={startup:.2} first_ms={cold:.2} p50_ms={p50:.2} p95_ms={p95:.2} rounds={rounds} output_identical={identical} rss_after_kib={:?}",
        client.rss_kib()
    );
    ensure!(identical, "AST map output changed during benchmark");
    client.close()
}

fn hybrid_map_bench(
    binary: &Path,
    root: &Path,
    cache: &Path,
    max_files: usize,
    rounds: usize,
) -> Result<()> {
    let trusted = std::env::var_os("ASTLENS_LSP_TRUSTED_ROOT")
        .context("set ASTLENS_LSP_TRUSTED_ROOT to this trusted BENCH_ROOT")?;
    ensure!(
        PathBuf::from(trusted).canonicalize()? == root,
        "BENCH_ROOT must equal the explicitly trusted root"
    );
    let configured = PathBuf::from(
        std::env::var_os("ASTLENS_LSP_RUST_ANALYZER")
            .context("configure an absolute rust-analyzer binary")?,
    );
    ensure!(
        configured.is_absolute() && configured.is_file(),
        "configure an absolute rust-analyzer binary"
    );
    let focus: Vec<String> = std::env::var("BENCH_MAP_FOCUS").ok().into_iter().collect();
    let tokens = env_usize("BENCH_MAP_TOKENS", 2000, 100_000)?;
    let detail = std::env::var_os("BENCH_MAP_DETAIL").is_some_and(|v| v == "1");
    let (mut client, startup) = Client::spawn(binary, root, cache, max_files)?;
    println!(
        "map-only MCP startup_ms={startup:.2} rounds={rounds} max_tokens={tokens} (shared AST cache; LSP reuse only for matching trusted corpus)"
    );
    for mode in ["ast", "hybrid"] {
        let args = json!({"mode":mode,"focus":focus,"max_tokens":tokens});
        let (first, cold, first_peak) = map_sample(&mut client, args.clone())?;
        if detail {
            describe_map_sample(mode, 0, &first, cold);
        }
        let mut samples = Vec::new();
        let mut warm_samples = Vec::new();
        let mut peak = first_peak;
        let mut verified = usize::from(first.starts_with("mode: hybrid"));
        let mut warm = usize::from(
            first
                .lines()
                .next()
                .is_some_and(|line| line.contains("(warm LSP)")),
        );
        let mut example = first.lines().next().unwrap_or("").to_owned();
        for round in 1..=rounds {
            let (text, elapsed, sampled) = map_sample(&mut client, args.clone())?;
            if detail {
                describe_map_sample(mode, round, &text, elapsed);
            }
            verified += usize::from(text.starts_with("mode: hybrid"));
            if text.starts_with("mode: hybrid") {
                let header = text.lines().next().unwrap_or("");
                if header.contains("(warm LSP)") {
                    warm += 1;
                    warm_samples.push(elapsed);
                }
                example = header.to_owned();
            }
            if let Some((parent, children)) = sampled {
                let old = peak.unwrap_or_default();
                peak = Some((old.0.max(parent), old.1.max(children)));
            }
            samples.push(elapsed);
        }
        let p50 = quantile(&mut samples, 50);
        let p95 = quantile(&mut samples, 95);
        println!(
            "{mode} first_ms={cold:.2} p50_ms={p50:.2} p95_ms={p95:.2} output_est_tokens={} successful_hybrid_calls={verified}/{} warm_lsp_calls={warm} sampled_peak_parent_kib={:?} sampled_peak_descendants_kib={:?}",
            first.len().div_ceil(4),
            rounds + 1,
            peak.map(|p| p.0),
            peak.and_then(|p| (p.1 != 0).then_some(p.1)),
        );
        if let Some(header) = first.lines().next() {
            println!("first_header: {header}");
        }
        if verified > 0 {
            println!("last_verified_header: {example}");
        }
        if !warm_samples.is_empty() {
            let warm_p50 = quantile(&mut warm_samples, 50);
            let warm_p95 = quantile(&mut warm_samples, 95);
            println!("warm_verified_p50_ms={warm_p50:.2} warm_verified_p95_ms={warm_p95:.2}");
        }
    }
    client.close()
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
    if std::env::var_os("BENCH_AST_MAP_ONLY").is_some_and(|v| v == "1") {
        return ast_map_bench(&binary, &root, &cache, max_files, rounds);
    }
    if std::env::var_os("BENCH_HYBRID_MAP").is_some_and(|v| v == "1") {
        ensure!(
            !fixture,
            "hybrid benchmark requires an explicitly trusted BENCH_ROOT"
        );
        return hybrid_map_bench(&binary, &root, &cache, max_files, rounds);
    }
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
