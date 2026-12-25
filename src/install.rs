//! `install` and `uninstall`: set this binary up in Claude Code, OpenCode
//! and Antigravity at user scope.
//!
//! Install registers the MCP server, writes the guard hook or plugin and adds a
//! short instruction block to `CLAUDE.md` or `AGENTS.md`. Uninstall undoes
//! that, removes the block `scripts/install.sh` added to the shell rc files, and
//! deletes the binary. Output goes to stderr, like everything else this binary
//! logs.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};

use crate::atomic::write_atomic;
use crate::cli::Client;
use crate::opencode;

const SERVER: &str = "astlens";
const GUARD: &str = include_str!("../scripts/astlens-guard.sh");
const GUARD_NAME: &str = "astlens-guard.sh";
const OPENCODE_PLUGIN: &str = include_str!("../scripts/opencode-guard.ts");
const OPENCODE_PLUGIN_NAME: &str = "index.ts";

const AGY_LOGO_SVG: &str = "\
<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 128 128\" width=\"128\" height=\"128\">
  <rect x=\"14\" y=\"14\" width=\"100\" height=\"100\" rx=\"22\" fill=\"#111827\" stroke=\"#38bdf8\" stroke-width=\"6\"/>
  <circle cx=\"58\" cy=\"56\" r=\"22\" fill=\"none\" stroke=\"#38bdf8\" stroke-width=\"7\"/>
  <line x1=\"74\" y1=\"72\" x2=\"94\" y2=\"92\" stroke=\"#38bdf8\" stroke-width=\"8\" stroke-linecap=\"round\"/>
  <path d=\"M50 50 L43 56 L50 62 M66 50 L73 56 L66 62\" fill=\"none\" stroke=\"#f8fafc\" stroke-width=\"5\" stroke-linecap=\"round\" stroke-linejoin=\"round\"/>
</svg>
";

const AGY_AGENTS_MD: &str = "\
# Code navigation (astlens)

When exploring, reading, or editing source code inside the workspace, prefer the `astlens` MCP server tools (`call_mcp_tool` with `ServerName: \"astlens\"`, reading `<appDataDir>/mcp/astlens/<tool>.json` once when needed) over `read_file` and `grep`/`rg`:

- Known path/name pairs: batch `read_symbols` across files; `read_symbol` for one definition.
- Unknown location: `get_context` mode `symbol` for names, `text`/`regex` for exact clues including config/docs (group distinctive key/value variants), `task` for vague code symptoms only. Group implementation/test clues; narrow `dir`, start with `max_tokens` 2000–4000 and `limit` 2–3.
- For coding tasks, after 2–3 retrieval calls reassess: edit and test when evidence is sufficient; otherwise identify the missing fact and switch to focused retrieval. This is a checkpoint, not a cap. Reuse exact bodies/excerpts; reread only changed source or a missing span. Do not guess from partial or ambiguous results.
- `codebase_map` only for unfamiliar architecture, with `focus` around the task. `get_file_outline`/`search_symbols` for inventory; `search_text` for raw matches; `read_lines` for known missing ranges. Avoid search/read loops.
- `replace_symbol` / `insert_symbol`: rewrite, delete, or add a whole symbol without another full-file read. Pass `expected_source` from the returned exact source to `replace_symbol` to reject stale edits.
- `replace_text` / `replace_lines`: exact snippet or line-range edits with tree-sitter syntax validation; do not edit code with python/perl/sed scripts.
- `read_file_pruned` once for a known small file needing several definitions or broader context after an incomplete result; full source if it fits (`keep` preserves named symbols). Avoid repeated guesses.
- `find_references`: AST token references skipping comments and strings.
- `changed_symbols` and `git_status`: symbol-level git diff and working tree status.
- Read tools accept permitted absolute dependency paths (`~/.cargo/registry/src`, `~/.rustup/toolchains`, `/usr/include`); edits stay inside the workspace.

Use `read_file`, `edit_file`, or shell search for non-code files, paths outside the workspace, bounded line ranges (`StartLine` + `EndLine` <= 300 lines), or when `astlens` reports an unsupported file type.
";

fn agy_plugin_json() -> Result<String> {
    let manifest = json!({
        "name": SERVER,
        "displayName": "astlens — AST Code Navigation",
        "version": env!("CARGO_PKG_VERSION"),
        "description": "Tree-sitter MCP code navigation, PageRank codebase maps, symbol-level edits, and PreToolUse source-read guard for Antigravity.",
        "logo": "assets/logo.svg",
        "homepage": env!("CARGO_PKG_HOMEPAGE"),
        "repository": env!("CARGO_PKG_REPOSITORY"),
        "suggestedPrompts": [
            "Use codebase_map to summarize the core modules of this repository",
            "Use get_context for the error or symptom, batch missing definitions, then edit and test",
            "Inspect modified definitions with changed_symbols before reviewing the diff"
        ]
    });
    let mut text = serde_json::to_string_pretty(&manifest)?;
    text.push('\n');
    Ok(text)
}

fn agy_hooks_json(exe: &str) -> Result<String> {
    let cmd = format!("\"{exe}\" guard --client antigravity");
    let entry = |matcher: &str, timeout: u64| {
        json!({
            "matcher": matcher,
            "hooks": [{
                "type": "command",
                "command": &cmd,
                "timeout": timeout,
            }],
        })
    };
    let hooks = json!({
        "astlens-guard": {
            "enabled": true,
            "SessionStart": [{ "type": "command", "command": &cmd, "timeout": 5 }],
            "PreInvocation": [{ "type": "command", "command": &cmd, "timeout": 5 }],
            "PreToolUse": [
                entry("call_mcp_tool", 5),
                entry("read_file", 10),
                entry("view_file", 10),
                entry("grep_search", 10),
                entry("run_command", 10),
            ],
        }
    });
    let mut text = serde_json::to_string_pretty(&hooks)?;
    text.push('\n');
    Ok(text)
}

const MEMORY_BEGIN: &str = "<!-- astlens:begin -->";
const MEMORY_END: &str = "<!-- astlens:end -->";
const MEMORY_TEXT: &str = "\
# Code navigation
When exploring or reading source code, prefer the astlens MCP tools over Read/Grep:
- Known path/name pairs: batch `read_symbols` across files; `read_symbol` for one definition.
- Unknown location: `get_context` mode `symbol` for names, `text`/`regex` for exact clues including config/docs (group distinctive key/value variants), `task` for vague code symptoms only. Group implementation/test clues; narrow `dir`, start with `max_tokens` 2000–4000 and `limit` 2–3.
- For coding tasks, after 2–3 retrieval calls reassess: edit and test when evidence is sufficient; otherwise identify the missing fact and switch to focused retrieval. This is a checkpoint, not a cap. Reuse exact bodies/excerpts; reread only changed source or a missing span. Do not guess from partial or ambiguous results.
- `codebase_map` only for unfamiliar architecture, with `focus` around the task. `get_file_outline`/`search_symbols` for inventory; `search_text` for raw matches; `read_lines` for known missing ranges. Avoid search/read loops.
- `replace_symbol` to rewrite or delete a whole function/class, `insert_symbol` to add one; no redundant Read needed. Pass `expected_source` from the returned exact source to reject stale replacements.
- `replace_text` for any other change (an import, a few lines, several spots in one file): exact old text, which must occur once, and its replacement; reuse already-returned exact text. `replace_lines` to replace a line range, passing the lines as they are now. Do not edit code with a python/perl/sed script.
- `read_file_pruned` once for a known small file needing several definitions or broader context after an incomplete result; full source if it fits. Avoid repeated guesses.
- `find_references` to see where a symbol is used.
- `changed_symbols` to see which symbols a diff touches before reading it.
- Read tools can open dependency sources by permitted absolute path (e.g. ~/.cargo/registry/src, ~/.rustup/toolchains, /usr/include); edits stay inside the workspace.
Use Read/Grep for non-code files or when astlens fails.
Load the tools with ToolSearch (\"select:mcp__astlens__...\") if they are deferred.
";

const OPENCODE_MEMORY_TEXT: &str = "\
# Code navigation
When exploring or reading source code, prefer the astlens MCP tools over read/grep:
- Known path/name pairs: batch `astlens_read_symbols` across files; `astlens_read_symbol` for one definition.
- Unknown location: `astlens_get_context` mode `symbol` for names, `text`/`regex` for exact clues including config/docs (group distinctive key/value variants), `task` for vague code symptoms only. Group implementation/test clues; narrow `dir`, start with `max_tokens` 2000–4000 and `limit` 2–3.
- For coding tasks, after 2–3 retrieval calls reassess: edit and test when evidence is sufficient; otherwise identify the missing fact and switch to focused retrieval. This is a checkpoint, not a cap. Reuse exact bodies/excerpts; reread only changed source or a missing span. Do not guess from partial or ambiguous results.
- `astlens_codebase_map` only for unfamiliar architecture, with `focus` around the task. `astlens_get_file_outline`/`astlens_search_symbols` for inventory; `astlens_search_text` for raw matches; `astlens_read_lines` for known missing ranges. Avoid search/read loops.
- `astlens_replace_symbol` to rewrite or delete a whole function/class, `astlens_insert_symbol` to add one; no redundant read needed. Pass `expected_source` from the returned exact source to reject stale replacements.
- `astlens_replace_text` for any other change (an import, a few lines, several spots in one file): exact old text, which must occur once, and its replacement; reuse already-returned exact text. `astlens_replace_lines` to replace a line range, passing the lines as they are now. Do not edit code with a python/perl/sed script.
- `astlens_read_file_pruned` once for a known small file needing several definitions or broader context after an incomplete result; full source if it fits. Avoid repeated guesses.
- `astlens_find_references` to see where a symbol is used.
- `astlens_changed_symbols` to see which symbols a diff touches before reading it.
- Read tools can open dependency sources by permitted absolute path (e.g. ~/.cargo/registry/src, ~/.rustup/toolchains, /usr/include); edits stay inside the workspace.
Use read/grep for non-code files or when astlens fails.
";

// Must match the markers in scripts/install.sh.
const RC_BEGIN: &str = "# astlens:begin";
const RC_END: &str = "# astlens:end";

fn log(message: impl std::fmt::Display) {
    eprintln!("==> {message}");
}

/// Files this module touches.
struct Paths {
    /// OpenCode's global config directory, `~/.config/opencode`.
    config_dir: PathBuf,
    claude_hook: PathBuf,
    claude_settings: PathBuf,
    claude_memory: PathBuf,
    claude_mcp: PathBuf,
    opencode_memory: PathBuf,
    opencode_plugin: PathBuf,
    opencode_guard: PathBuf,
    agy_app_dir: PathBuf,
    agy_config_dir: PathBuf,
    agy_mcp_config: PathBuf,
    agy_legacy_bridge: PathBuf,
    agy_plugin_dir: PathBuf,
    agy_root_file: Option<PathBuf>,
    rc_files: Vec<PathBuf>,
    /// Where `cargo install` puts a binary, `~/.cargo/bin`.
    cargo_bin: PathBuf,
    /// Where `scripts/install.sh` puts a downloaded one, `~/.local/bin`:
    /// the same variable and default as that script.
    bin_dir: PathBuf,
}

impl Paths {
    fn from_env() -> Result<Self> {
        let home = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(PathBuf::from)
            .ok_or_else(|| anyhow!("neither HOME nor USERPROFILE is set"))?;
        let var = |name: &str| std::env::var_os(name).map(PathBuf::from);
        let claude = var("CLAUDE_CONFIG_DIR").unwrap_or_else(|| home.join(".claude"));
        let zsh = var("ZDOTDIR").unwrap_or_else(|| home.clone());
        let config = var("XDG_CONFIG_HOME").unwrap_or_else(|| home.join(".config"));
        let opencode = config.join("opencode");
        let plugin = opencode.join("plugins").join("astlens-guard");
        let gemini = var("GEMINI_CONFIG_DIR").unwrap_or_else(|| home.join(".gemini"));
        let agy_config = gemini.join("config");
        Ok(Self {
            config_dir: opencode.clone(),
            claude_hook: claude.join("hooks").join(GUARD_NAME),
            claude_settings: claude.join("settings.json"),
            claude_memory: claude.join("CLAUDE.md"),
            claude_mcp: home.join(".claude.json"),
            opencode_memory: opencode.join("AGENTS.md"),
            opencode_plugin: plugin.join(OPENCODE_PLUGIN_NAME),
            opencode_guard: plugin.join(GUARD_NAME),
            agy_app_dir: gemini.join("antigravity"),
            agy_config_dir: agy_config.clone(),
            agy_mcp_config: agy_config.join("mcp_config.json"),
            agy_legacy_bridge: agy_config.join("astlens").join("agy-mcp-bridge.py"),
            agy_plugin_dir: agy_config.join("plugins").join(SERVER),
            agy_root_file: crate::guard::antigravity_root_file(),
            rc_files: vec![
                home.join(".bashrc"),
                home.join(".bash_profile"),
                zsh.join(".zshrc"),
                config.join("fish").join("config.fish"),
            ],
            cargo_bin: var("CARGO_HOME")
                .unwrap_or_else(|| home.join(".cargo"))
                .join("bin"),
            bin_dir: var("ASTLENS_BIN_DIR").unwrap_or_else(|| home.join(".local").join("bin")),
        })
    }

    /// The OpenCode file that gets the server entry, chosen from what is on
    /// disk when it is needed.
    fn opencode_config(&self) -> PathBuf {
        opencode::config_path(&self.config_dir)
    }
}

/// Run a command-line program. On Windows an npm install provides
/// `claude.cmd` or `opencode.cmd`, which `Command` does not find under the
/// bare name.
fn run_cli(program: &str, args: &[&str]) -> io::Result<Output> {
    let run = |program: &str| {
        Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .output()
    };
    match run(program) {
        Err(err) if cfg!(windows) && err.kind() == io::ErrorKind::NotFound => {
            run(&format!("{program}.cmd"))
        }
        other => other,
    }
}

/// Whether `program --version` runs and succeeds.
fn runs(program: &str) -> bool {
    run_cli(program, &["--version"]).is_ok_and(|output| output.status.success())
}

fn current_exe() -> Result<PathBuf> {
    let exe = std::env::current_exe().context("cannot locate this binary")?;
    Ok(exe.canonicalize().unwrap_or(exe))
}

/// A path as Claude Code should see it: Windows paths lose the verbatim prefix
/// from `canonicalize` and use forward slashes, which Git Bash also accepts.
fn native_path(path: &Path) -> String {
    let text = path.to_string_lossy();
    if cfg!(windows) {
        text.trim_start_matches(r"\\?\").replace('\\', "/")
    } else {
        text.into_owned()
    }
}

fn claude_available() -> bool {
    runs("claude")
}

fn opencode_available(paths: &Paths) -> bool {
    runs("opencode") || paths.config_dir.exists()
}

fn antigravity_available(paths: &Paths) -> bool {
    runs("agy") || paths.agy_app_dir.exists() || paths.agy_config_dir.exists()
}

pub fn install(enforce: bool, client: Client) -> Result<()> {
    let paths = Paths::from_env()?;
    let (claude_target, opencode_target, agy_target) = match client {
        Client::Claude => {
            if !claude_available() {
                bail!("cannot run 'claude'; install Claude Code first");
            }
            (true, false, false)
        }
        Client::Opencode => (false, true, false),
        Client::Antigravity => (false, false, true),
        Client::All => {
            let claude_target = claude_available();
            let opencode_target = opencode_available(&paths);
            let agy_target = antigravity_available(&paths);
            if !claude_target && !opencode_target && !agy_target {
                bail!(
                    "no supported client (Claude Code, OpenCode or Antigravity) was found; \
                     install one first"
                );
            }
            (claude_target, opencode_target, agy_target)
        }
    };

    // Checked once, before anything is written, so a missing tool never
    // leaves one client set up and another not. Antigravity uses the native
    // `astlens guard` subcommand directly and needs no shell/jq runtime.
    if enforce && (claude_target || opencode_target) {
        let guard = match (claude_target, opencode_target) {
            (true, true) => "the hook and the guard plugin need",
            (true, false) => "the hook needs",
            _ => "the guard plugin needs",
        };
        if !runs("jq") {
            bail!(
                "'jq' not found, and {guard} it; install jq, or use --no-enforce to register the MCP server only"
            );
        }
        if !runs("bash") {
            bail!(
                "'bash' not found, and {guard} it; install bash, or use --no-enforce to register the MCP server only"
            );
        }
    }

    if claude_target {
        install_claude(&paths, enforce)?;
    }
    if opencode_target {
        install_opencode(&paths, enforce)?;
    }
    if agy_target {
        install_antigravity(&paths, enforce)?;
    }

    let mut hints = Vec::new();
    if claude_target {
        hints.push("restart Claude Code");
    }
    if opencode_target {
        hints.push("start a new OpenCode session");
    }
    if agy_target {
        hints.push("restart Antigravity");
    }
    let next = hints.join(", or ");
    let mut chars = next.chars();
    let capitalized = match chars.next() {
        Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
        None => String::new(),
    };
    log(format_args!(
        "Done. {capitalized}, then check the MCP server list"
    ));
    report_other_copy(&current_exe()?);
    Ok(())
}

fn install_claude(paths: &Paths, enforce: bool) -> Result<()> {
    let exe = current_exe()?;
    log("Registering MCP server 'astlens' with Claude Code (user scope)");
    // alwaysLoad keeps the tools in the model's manifest; without it Claude Code
    // defers them behind ToolSearch and the model falls back to Read/Grep.
    let config = json!({
        "type": "stdio",
        "command": native_path(&exe),
        "args": ["--serve"],
        "alwaysLoad": true,
    });
    register(&config.to_string(), |args| run_cli("claude", args))?;

    if enforce {
        log(format_args!("Writing hook {}", paths.claude_hook.display()));
        write_hook(&paths.claude_hook)?;
        log(format_args!(
            "Adding hook to {}",
            paths.claude_settings.display()
        ));
        add_hook_to_settings(paths)?;
        log(format_args!(
            "Adding instructions to {}",
            paths.claude_memory.display()
        ));
        add_memory(&paths.claude_memory, MEMORY_TEXT)?;
    } else {
        log("Removing any Claude Code hook and CLAUDE.md block from an earlier install");
        remove_enforcement(paths)?;
    }
    Ok(())
}

fn install_opencode(paths: &Paths, enforce: bool) -> Result<()> {
    let exe = current_exe()?;
    setup_opencode(paths, &native_path(&exe), enforce)
}

fn setup_opencode(paths: &Paths, exe: &str, enforce: bool) -> Result<()> {
    let config = paths.opencode_config();
    log(format_args!(
        "Registering MCP server 'astlens' with OpenCode ({})",
        config.display()
    ));
    opencode::add_server(&config, exe)?;
    // An entry an earlier install left in the other file would only confuse.
    for other in opencode::global_configs(&paths.config_dir) {
        if other != config
            && let Err(err) = opencode::remove_server(&other)
        {
            log(format_args!("{err}; remove astlens from it by hand"));
        }
    }

    if enforce {
        log(format_args!(
            "Writing guard plugin {}",
            paths.opencode_plugin.display()
        ));
        write_opencode_guard(paths)?;
        log(format_args!(
            "Adding instructions to {}",
            paths.opencode_memory.display()
        ));
        add_memory(&paths.opencode_memory, OPENCODE_MEMORY_TEXT)?;
    } else {
        log("Removing any OpenCode guard and AGENTS.md block from an earlier install");
        remove_opencode_enforcement(paths)?;
    }
    Ok(())
}

fn install_antigravity(paths: &Paths, enforce: bool) -> Result<()> {
    let exe = current_exe()?;
    setup_antigravity(paths, &native_path(&exe), enforce)
}

fn setup_antigravity(paths: &Paths, exe: &str, enforce: bool) -> Result<()> {
    // Clean up legacy Python bridge script from earlier installs if present.
    remove_if_exists(&paths.agy_legacy_bridge)?;
    if let Some(dir) = paths.agy_legacy_bridge.parent() {
        remove_dir_if_empty(dir)?;
    }

    log(format_args!(
        "Registering MCP server 'astlens' with Antigravity ({})",
        paths.agy_mcp_config.display()
    ));
    let mut config = match read_settings(&paths.agy_mcp_config)? {
        Some(config) => {
            let backup = paths.agy_mcp_config.with_extension("json.bak");
            fs::copy(&paths.agy_mcp_config, &backup)
                .with_context(|| format!("cannot write {}", backup.display()))?;
            config
        }
        None => json!({}),
    };
    let root = config
        .as_object_mut()
        .ok_or_else(|| anyhow!("{} is not a JSON object", paths.agy_mcp_config.display()))?;
    let servers = match root.get("mcpServers") {
        None => {
            root.insert("mcpServers".to_string(), json!({}));
            root.get_mut("mcpServers").and_then(Value::as_object_mut)
        }
        Some(Value::Object(_)) => root.get_mut("mcpServers").and_then(Value::as_object_mut),
        Some(_) => bail!(
            "{}: 'mcpServers' is not a JSON object; fix it first",
            paths.agy_mcp_config.display()
        ),
    }
    .ok_or_else(|| {
        anyhow!(
            "cannot access mcpServers in {}",
            paths.agy_mcp_config.display()
        )
    })?;
    servers.insert(
        SERVER.to_string(),
        json!({
            "command": exe,
            "args": ["--serve"],
            "env": {
                "ASTLENS_CLIENT": "antigravity"
            },
            "disabled": false,
        }),
    );
    if let Some(dir) = paths.agy_mcp_config.parent() {
        fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    }
    write_settings(&paths.agy_mcp_config, &config)?;

    if enforce {
        // Clean up legacy Python/shell scripts inside the plugin folder if present.
        for rel in [
            "bin/agy-mcp-bridge.py",
            "hooks/agy-guard.py",
            "hooks/astlens-guard.sh",
        ] {
            remove_if_exists(&paths.agy_plugin_dir.join(rel))?;
        }
        for subdir in ["bin", "hooks"] {
            remove_dir_if_empty(&paths.agy_plugin_dir.join(subdir))?;
        }

        log(format_args!(
            "Writing Antigravity plugin {}",
            paths.agy_plugin_dir.display()
        ));
        write_plugin_file(
            &paths.agy_plugin_dir.join("plugin.json"),
            &agy_plugin_json()?,
        )?;
        write_plugin_file(&paths.agy_plugin_dir.join("assets/logo.svg"), AGY_LOGO_SVG)?;
        write_plugin_file(
            &paths.agy_plugin_dir.join("hooks.json"),
            &agy_hooks_json(exe)?,
        )?;
        write_plugin_file(&paths.agy_plugin_dir.join("rules/AGENTS.md"), AGY_AGENTS_MD)?;
    } else {
        log("Removing any Antigravity guard plugin from an earlier install");
        remove_antigravity_enforcement(paths)?;
    }
    Ok(())
}

/// Register the server through `run`, which stands for the `claude` CLI. An
/// earlier registration is the usual reason `add-json` fails, so it is removed
/// only then: any other failure leaves a working registration in place.
fn register(config: &str, mut run: impl FnMut(&[&str]) -> io::Result<Output>) -> Result<()> {
    let add = ["mcp", "add-json", "--scope", "user", SERVER, config];
    let remove = ["mcp", "remove", "--scope", "user", SERVER];
    let stderr = |output: &Output| String::from_utf8_lossy(&output.stderr).trim().to_string();

    let first = run(&add).context("cannot run 'claude mcp add-json'")?;
    if first.status.success() {
        return Ok(());
    }
    let removed = run(&remove).context("cannot run 'claude mcp remove'")?;
    if !removed.status.success() {
        bail!("'claude mcp add-json' failed: {}", stderr(&first));
    }
    let lost =
        "the earlier registration is already removed; fix this and run `astlens install` again";
    let second = run(&add).with_context(|| format!("cannot run 'claude mcp add-json'; {lost}"))?;
    if !second.status.success() {
        bail!("'claude mcp add-json' failed: {}; {lost}", stderr(&second));
    }
    Ok(())
}

pub fn uninstall() -> Result<()> {
    let paths = Paths::from_env()?;
    log("Removing MCP server registration from Claude Code");
    let failure = match run_cli("claude", &["mcp", "remove", "--scope", "user", SERVER]) {
        Ok(output) if output.status.success() => None,
        Ok(output) => Some(format!(
            "'claude mcp remove' failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )),
        Err(err) => Some(format!("Could not run 'claude' ({err})")),
    };
    if let Some(failure) = failure {
        log(format_args!(
            "{failure}; if it is still listed, remove it later with: claude mcp remove --scope user {SERVER}"
        ));
    }
    log(format_args!(
        "Removing MCP server registration from OpenCode ({})",
        paths.config_dir.display()
    ));
    for config in opencode::global_configs(&paths.config_dir) {
        if let Err(err) = opencode::remove_server(&config) {
            log(format_args!(
                "{err}; if astlens is still listed, remove it from the OpenCode config by hand"
            ));
        }
    }
    log(format_args!(
        "Removing MCP server registration from Antigravity ({})",
        paths.agy_mcp_config.display()
    ));
    if let Err(err) = remove_antigravity_server(&paths) {
        log(format_args!(
            "{err}; if astlens is still listed, remove it from {} by hand",
            paths.agy_mcp_config.display()
        ));
    }
    log("Removing hooks, instruction blocks and PATH entry");
    remove_files(&paths)?;
    let exe = current_exe()?;
    remove_binary(&exe, &paths);
    report_other_copy(&exe);
    log("Done. Restart Claude Code, OpenCode or Antigravity, and open a new shell.");
    Ok(())
}

fn write_plugin_file(path: &Path, contents: &str) -> Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    }
    write_atomic(path, contents).with_context(|| format!("cannot write {}", path.display()))
}

fn write_executable(path: &Path, contents: &str) -> Result<()> {
    write_plugin_file(path, contents)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o755))
            .with_context(|| format!("cannot make {} executable", path.display()))?;
    }
    Ok(())
}

fn write_hook(hook: &Path) -> Result<()> {
    write_executable(hook, GUARD)
}

/// The OpenCode plugin is a directory with the TypeScript entry point and the
/// shared shell guard beside it.
fn write_opencode_guard(paths: &Paths) -> Result<()> {
    write_hook(&paths.opencode_guard)?;
    write_plugin_file(&paths.opencode_plugin, OPENCODE_PLUGIN)
}

/// Read settings, refusing to touch a file that is not a JSON object.
fn read_settings(path: &Path) -> Result<Option<Value>> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err).with_context(|| format!("cannot read {}", path.display())),
    };
    if text.trim().is_empty() {
        return Ok(Some(json!({})));
    }
    let value: Value = serde_json::from_str(&text)
        .with_context(|| format!("{} is not valid JSON; fix it first", path.display()))?;
    if !value.is_object() {
        bail!("{} is not a JSON object; fix it first", path.display());
    }
    Ok(Some(value))
}

fn write_settings(path: &Path, settings: &Value) -> Result<()> {
    let mut text = serde_json::to_string_pretty(settings)?;
    text.push('\n');
    write_atomic(path, &text).with_context(|| format!("cannot write {}", path.display()))
}

fn add_hook_to_settings(paths: &Paths) -> Result<()> {
    let mut settings = match read_settings(&paths.claude_settings)? {
        Some(settings) => {
            let backup = paths.claude_settings.with_extension("json.bak");
            fs::copy(&paths.claude_settings, &backup)
                .with_context(|| format!("cannot write {}", backup.display()))?;
            settings
        }
        None => json!({}),
    };
    // Quoted, so that a home directory with a space keeps working.
    add_hook(
        &mut settings,
        &paths.claude_hook,
        &format!("\"{}\"", native_path(&paths.claude_hook)),
    )?;
    write_settings(&paths.claude_settings, &settings)
}

/// Append our entry after the existing hooks, replacing an earlier one.
fn add_hook(settings: &mut Value, hook: &Path, command: &str) -> Result<()> {
    strip_hook(settings, hook);
    let entry = json!({
        "matcher": "Read|Grep|Bash",
        "hooks": [{"type": "command", "command": command}],
    });
    let root = settings
        .as_object_mut()
        .ok_or_else(|| anyhow!("settings are not a JSON object"))?;
    let hooks = root.entry("hooks").or_insert_with(|| json!({}));
    let pre = hooks
        .as_object_mut()
        .ok_or_else(|| anyhow!("settings: 'hooks' is not an object"))?
        .entry("PreToolUse")
        .or_insert_with(|| json!([]));
    pre.as_array_mut()
        .ok_or_else(|| anyhow!("settings: 'hooks.PreToolUse' is not an array"))?
        .push(entry);
    Ok(())
}

/// Drop our hook, matched by its path so that any older form of the command
/// goes too, and leave no empty containers behind. Other hooks stay as they
/// are: a command that merely mentions the file name is not ours.
fn strip_hook(settings: &mut Value, hook: &Path) {
    let Some(hooks) = settings.get_mut("hooks").and_then(Value::as_object_mut) else {
        return;
    };
    let Some(pre) = hooks.get_mut("PreToolUse").and_then(Value::as_array_mut) else {
        return;
    };
    pre.retain_mut(|entry| {
        let Some(commands) = entry.get_mut("hooks").and_then(Value::as_array_mut) else {
            return true;
        };
        let before = commands.len();
        commands.retain(|entry| {
            !entry
                .get("command")
                .and_then(Value::as_str)
                .is_some_and(|command| names_hook(command, hook))
        });
        // An entry that had no commands to begin with is not ours to remove.
        !commands.is_empty() || before == 0
    });
    if pre.is_empty() {
        hooks.remove("PreToolUse");
    }
    if hooks.is_empty()
        && let Some(root) = settings.as_object_mut()
    {
        root.remove("hooks");
    }
}

/// Whether `command` runs the hook at `hook`. The hook file is one we own,
/// wherever an older install put it, so any command running a file of that name
/// is an earlier form of ours; one that only mentions the name, inside a longer
/// argument, is not.
fn names_hook(command: &str, hook: &Path) -> bool {
    let name = hook
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    if name.is_empty() {
        return false;
    }
    let command = command.trim_matches(['"', '\'']);
    if command == native_path(hook) {
        return true;
    }
    // An older install may have moved or renamed our file, so a word of the
    // command that ends in the file name, as a path component, is ours. A name
    // inside a longer argument (`.../astlens-guard.sh.bak`) is not.
    command.split_ascii_whitespace().any(|word| {
        let word = word.trim_matches(['"', '\'']);
        word == name || word.ends_with(&format!("/{name}"))
    })
}

fn add_memory(path: &Path, block: &str) -> Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    }
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == io::ErrorKind::NotFound => String::new(),
        Err(err) => return Err(err).with_context(|| format!("cannot read {}", path.display())),
    };
    let mut text = strip_block(&text, MEMORY_BEGIN, MEMORY_END);
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str(&format!("{MEMORY_BEGIN}\n{block}{MEMORY_END}\n"));
    write_atomic(path, &text).with_context(|| format!("cannot write {}", path.display()))
}

/// Remove `begin`..`end` lines. A `begin` with no `end` after it stays, so a
/// damaged block never takes the user's text below it.
fn strip_block(text: &str, begin: &str, end: &str) -> String {
    let is = |line: &str, marker: &str| line.trim_end_matches(['\r', '\n']) == marker;
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let mut kept = String::with_capacity(text.len());
    let mut i = 0;
    while i < lines.len() {
        if is(lines[i], begin)
            && let Some(len) = lines[i..].iter().position(|line| is(line, end))
        {
            i += len + 1;
            continue;
        }
        kept.push_str(lines[i]);
        i += 1;
    }
    kept
}

/// Remove a block from a file, leaving a file without the block untouched.
fn strip_block_in_file(path: &Path, begin: &str, end: &str) -> Result<()> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err).with_context(|| format!("cannot read {}", path.display())),
    };
    let stripped = strip_block(&text, begin, end);
    if stripped != text {
        write_atomic(path, &stripped)
            .with_context(|| format!("cannot write {}", path.display()))?;
    }
    Ok(())
}

fn remove_if_exists(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err).with_context(|| format!("cannot remove {}", path.display())),
    }
}

fn remove_dir_if_empty(dir: &Path) -> Result<()> {
    match fs::remove_dir(dir) {
        Ok(()) => Ok(()),
        Err(err)
            if matches!(
                err.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::DirectoryNotEmpty
            ) =>
        {
            Ok(())
        }
        Err(err) => Err(err).with_context(|| format!("cannot remove {}", dir.display())),
    }
}

/// Everything uninstall removes except the MCP registration and the binary.
fn remove_files(paths: &Paths) -> Result<()> {
    remove_enforcement(paths)?;
    remove_opencode_enforcement(paths)?;
    remove_antigravity_enforcement(paths)?;
    for rc in &paths.rc_files {
        strip_block_in_file(rc, RC_BEGIN, RC_END)?;
    }
    Ok(())
}

/// What `install` adds and `install --no-enforce` does not: the hook, its
/// entry in the settings and the CLAUDE.md block.
fn remove_enforcement(paths: &Paths) -> Result<()> {
    if let Some(mut settings) = read_settings(&paths.claude_settings)? {
        let before = settings.clone();
        strip_hook(&mut settings, &paths.claude_hook);
        if settings != before {
            write_settings(&paths.claude_settings, &settings)?;
        }
    }
    remove_if_exists(&paths.claude_hook)?;
    strip_block_in_file(&paths.claude_memory, MEMORY_BEGIN, MEMORY_END)
}

/// What OpenCode enforcement adds: the plugin directory and the AGENTS.md
/// block.
fn remove_opencode_enforcement(paths: &Paths) -> Result<()> {
    for path in [&paths.opencode_plugin, &paths.opencode_guard] {
        remove_if_exists(path)?;
    }
    if let Some(dir) = paths.opencode_plugin.parent() {
        remove_dir_if_empty(dir)?;
    }
    strip_block_in_file(&paths.opencode_memory, MEMORY_BEGIN, MEMORY_END)
}

fn remove_antigravity_server(paths: &Paths) -> Result<()> {
    if let Some(mut config) = read_settings(&paths.agy_mcp_config)? {
        let before = config.clone();
        if let Some(root) = config.as_object_mut()
            && let Some(servers) = root.get_mut("mcpServers").and_then(Value::as_object_mut)
        {
            servers.remove(SERVER);
            if servers.is_empty() {
                root.remove("mcpServers");
            }
        }
        if config != before {
            write_settings(&paths.agy_mcp_config, &config)?;
        }
    }
    remove_if_exists(&paths.agy_legacy_bridge)?;
    if let Some(dir) = paths.agy_legacy_bridge.parent() {
        remove_dir_if_empty(dir)?;
    }
    Ok(())
}

/// Remove the Antigravity guard plugin files and empty plugin folders, leaving
/// unrelated files untouched.
fn remove_antigravity_enforcement(paths: &Paths) -> Result<()> {
    let known = [
        "plugin.json",
        "README.md",
        "hooks.json",
        "assets/logo.svg",
        "rules/AGENTS.md",
        "bin/agy-mcp-bridge.py",
        "hooks/agy-guard.py",
    ];
    for rel in known {
        remove_if_exists(&paths.agy_plugin_dir.join(rel))?;
    }
    remove_if_exists(&paths.agy_plugin_dir.join(format!("hooks/{GUARD_NAME}")))?;
    for subdir in ["assets", "bin", "hooks", "rules"] {
        remove_dir_if_empty(&paths.agy_plugin_dir.join(subdir))?;
    }
    remove_dir_if_empty(&paths.agy_plugin_dir)?;
    if let Some(root_file) = &paths.agy_root_file {
        remove_if_exists(root_file)?;
    }
    Ok(())
}

fn has_our_hook(settings: &Value, hook: &Path) -> bool {
    settings
        .pointer("/hooks/PreToolUse")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.get("hooks").and_then(Value::as_array))
        .flatten()
        .filter_map(|entry| entry.get("command").and_then(Value::as_str))
        .any(|command| names_hook(command, hook))
}

fn has_mcp_server(path: &Path) -> bool {
    read_settings(path)
        .ok()
        .flatten()
        .is_some_and(|v| v.get("mcpServers").and_then(|m| m.get(SERVER)).is_some())
}

fn opencode_has_server(paths: &Paths) -> bool {
    let config = paths.opencode_config();
    let Ok(text) = fs::read_to_string(&config) else {
        return false;
    };
    let Ok(root) = jsonc_parser::cst::CstRootNode::parse(&text, &Default::default()) else {
        return false;
    };
    root.object_value()
        .and_then(|obj| obj.object_value("mcp"))
        .and_then(|mcp| mcp.object_value("servers"))
        .is_some_and(|servers| servers.get(SERVER).is_some())
}

fn configured_clients_in(paths: &Paths) -> Vec<(&'static str, &'static str)> {
    let mut clients = Vec::new();
    let claude_enforced = paths.claude_hook.is_file()
        || read_settings(&paths.claude_settings)
            .ok()
            .flatten()
            .is_some_and(|s| has_our_hook(&s, &paths.claude_hook));
    if claude_enforced {
        clients.push(("claude", "enforced"));
    } else if has_mcp_server(&paths.claude_mcp) {
        clients.push(("claude", "mcp only"));
    }

    if opencode_has_server(paths) {
        let mode = if paths.opencode_plugin.is_file() {
            "enforced"
        } else {
            "mcp only"
        };
        clients.push(("opencode", mode));
    }

    if has_mcp_server(&paths.agy_mcp_config) {
        let mode = if paths.agy_plugin_dir.join("hooks.json").is_file() {
            "enforced"
        } else {
            "mcp only"
        };
        clients.push(("antigravity", mode));
    }
    clients
}

/// Which supported clients look configured in this user's home files; used by
/// `doctor` without mutating files or launching subprocesses.
pub(crate) fn configured_clients() -> Vec<(&'static str, &'static str)> {
    match Paths::from_env() {
        Ok(paths) => configured_clients_in(&paths),
        Err(_) => Vec::new(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Owner {
    /// Installed by `scripts/install.sh`, into its own directory.
    Script,
    /// Installed by `cargo install`.
    Cargo,
    PackageManager,
    User,
}

/// A path with the symlinks in its directories resolved, and with the same
/// verbatim prefix `canonicalize` gives the directories it is compared against.
/// `canonicalize` fails on a file that does not exist yet, so the directory is
/// resolved on its own: macOS reaches `/var` through `/private/var`, and
/// Windows prefixes `\\?\`.
fn canonical_path(path: &Path) -> PathBuf {
    if let Ok(path) = path.canonicalize() {
        return path;
    }
    let Some(dir) = path.parent().and_then(|dir| dir.canonicalize().ok()) else {
        return path.to_path_buf();
    };
    match path.file_name() {
        Some(name) => dir.join(name),
        None => dir,
    }
}

/// Who should replace or remove this binary, given the directories it could
/// have come from. Writing over a cargo or package manager file by hand would
/// leave that tool's records wrong.
fn owner_in(exe: &Path, paths: &Paths) -> Owner {
    let exe = canonical_path(exe);
    if exe.starts_with(canonical_path(&paths.bin_dir)) {
        Owner::Script
    } else if exe.starts_with(canonical_path(&paths.cargo_bin)) {
        Owner::Cargo
    } else if exe.starts_with(Path::new("/usr")) || exe.starts_with(Path::new("/opt")) {
        Owner::PackageManager
    } else {
        Owner::User
    }
}

/// [`owner_in`] for the running binary's directories, which `update` reads
/// from the environment. A machine without `HOME` claims nothing, and the
/// binary counts as the user's own.
pub fn owner(exe: &Path) -> Owner {
    match Paths::from_env() {
        Ok(paths) => owner_in(exe, &paths),
        Err(_) => Owner::User,
    }
}

fn remove_binary(exe: &Path, paths: &Paths) {
    let shown = exe.display();
    match owner_in(exe, paths) {
        Owner::Script | Owner::User => match fs::remove_file(exe) {
            Ok(()) => log(format_args!("Removed {shown}")),
            // Windows refuses to delete a running executable.
            Err(err) => log(format_args!(
                "Could not remove {shown} ({err}); close Claude Code, then delete it by hand"
            )),
        },
        Owner::Cargo => log("Installed by cargo; remove it with: cargo uninstall astlens"),
        Owner::PackageManager => log(format_args!(
            "Not removing {shown}; use the package manager that installed it"
        )),
    }
}

/// The other copy of the binary, in the place `exe` is not: cargo's directory
/// or the script's. Two installs leave two files, and only the one that runs
/// gets updated, so the other is worth naming rather than deleting.
fn other_copy(exe: &Path, paths: &Paths) -> Option<PathBuf> {
    let name = exe.file_name()?;
    let exe = canonical_path(exe);
    let other = match owner_in(&exe, paths) {
        Owner::Cargo => &paths.bin_dir,
        Owner::Script => &paths.cargo_bin,
        // Only these two directories hold a copy this project put there.
        Owner::PackageManager | Owner::User => return None,
    };
    let candidate = canonical_path(other).join(name);
    (candidate != exe && candidate.is_file()).then_some(candidate)
}

/// [`other_copy`] for the running binary's directories, for `doctor` to name
/// the file that `update` and `uninstall` leave alone.
pub(crate) fn other_copy_of(exe: &Path) -> Option<PathBuf> {
    let paths = Paths::from_env().ok()?;
    other_copy(exe, &paths)
}

/// Say where the second copy is and how to remove it, without touching it.
pub fn report_other_copy(exe: &Path) {
    let Ok(paths) = Paths::from_env() else {
        return;
    };
    let Some(other) = other_copy(exe, &paths) else {
        return;
    };
    let hint = if owner_in(exe, &paths) == Owner::Script {
        "from an earlier 'cargo install astlens'; remove it with: cargo uninstall astlens"
    } else {
        "from an earlier scripts/install.sh run; remove it by hand"
    };
    log(format_args!("Also found {} ({hint})", other.display()));
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The global layout: OpenCode in `~/.config/opencode`, Antigravity in `~/.gemini/config`.
    fn paths(dir: &Path) -> Paths {
        let opencode = dir.join(".config/opencode");
        let plugin = opencode.join("plugins/astlens-guard");
        let gemini = dir.join(".gemini");
        let agy_config = gemini.join("config");
        Paths {
            config_dir: opencode.clone(),
            claude_hook: dir.join(".claude/hooks").join(GUARD_NAME),
            claude_settings: dir.join(".claude/settings.json"),
            claude_memory: dir.join(".claude/CLAUDE.md"),
            claude_mcp: dir.join(".claude.json"),
            opencode_memory: opencode.join("AGENTS.md"),
            opencode_plugin: plugin.join(OPENCODE_PLUGIN_NAME),
            opencode_guard: plugin.join(GUARD_NAME),
            agy_app_dir: gemini.join("antigravity"),
            agy_config_dir: agy_config.clone(),
            agy_mcp_config: agy_config.join("mcp_config.json"),
            agy_legacy_bridge: agy_config.join("astlens").join("agy-mcp-bridge.py"),
            agy_plugin_dir: agy_config.join("plugins").join(SERVER),
            agy_root_file: Some(dir.join(".cache/astlens/antigravity_root")),
            rc_files: vec![dir.join(".bashrc"), dir.join("fish/config.fish")],
            cargo_bin: dir.join(".cargo/bin"),
            bin_dir: dir.join(".local/bin"),
        }
    }

    fn commands(settings: &Value) -> Vec<String> {
        settings["hooks"]["PreToolUse"]
            .as_array()
            .into_iter()
            .flatten()
            .flat_map(|entry| entry["hooks"].as_array().unwrap())
            .map(|hook| hook["command"].as_str().unwrap().to_string())
            .collect()
    }

    /// Answer `register`'s commands with the given exit codes, recording them.
    #[cfg(unix)]
    fn run_register(codes: &[i32]) -> (Result<()>, Vec<String>) {
        use std::os::unix::process::ExitStatusExt as _;

        let mut codes = codes.iter();
        let mut seen = Vec::new();
        let result = register("{}", |args| {
            seen.push(args[1].to_string());
            let code = *codes.next().expect("no more commands expected");
            Ok(Output {
                status: std::process::ExitStatus::from_raw(code << 8),
                stdout: Vec::new(),
                stderr: format!("error {}", seen.len()).into_bytes(),
            })
        });
        (result, seen)
    }

    #[cfg(unix)]
    #[test]
    fn register_touches_nothing_else_when_the_first_add_works() {
        let (result, seen) = run_register(&[0]);
        result.unwrap();
        assert_eq!(seen, ["add-json"]);
    }

    #[cfg(unix)]
    #[test]
    fn register_replaces_an_earlier_registration() {
        let (result, seen) = run_register(&[1, 0, 0]);
        result.unwrap();
        assert_eq!(seen, ["add-json", "remove", "add-json"]);
    }

    #[cfg(unix)]
    #[test]
    fn register_reports_the_first_error_when_nothing_was_removed() {
        let (result, seen) = run_register(&[1, 1]);
        assert_eq!(seen, ["add-json", "remove"]);
        assert_eq!(
            result.unwrap_err().to_string(),
            "'claude mcp add-json' failed: error 1"
        );
    }

    #[cfg(unix)]
    #[test]
    fn register_says_so_when_the_removed_registration_is_lost() {
        let (result, seen) = run_register(&[1, 0, 1]);
        assert_eq!(seen, ["add-json", "remove", "add-json"]);
        let message = result.unwrap_err().to_string();
        assert!(message.contains("error 3"), "{message}");
        assert!(message.contains("run `astlens install` again"), "{message}");
    }

    #[test]
    fn hook_goes_after_other_hooks_and_replaces_older_forms() {
        let mut settings = json!({
            "model": "x",
            "hooks": {"PreToolUse": [
                {"matcher": "Bash", "hooks": [{"type": "command", "command": "rtk hook claude"}]},
                {"matcher": "Read|Grep", "hooks": [{"type": "command", "command": "/old/astlens-guard.sh"}]},
            ]},
        });
        add_hook(
            &mut settings,
            Path::new("/new/astlens-guard.sh"),
            "\"/new/astlens-guard.sh\"",
        )
        .unwrap();
        assert_eq!(
            commands(&settings),
            ["rtk hook claude", "\"/new/astlens-guard.sh\""]
        );
        assert_eq!(settings["model"], "x");
    }

    #[test]
    fn stripping_the_only_hook_leaves_no_empty_containers() {
        let mut settings = json!({"model": "x"});
        add_hook(
            &mut settings,
            Path::new("/h/astlens-guard.sh"),
            "/h/astlens-guard.sh",
        )
        .unwrap();
        strip_hook(&mut settings, Path::new("/h/astlens-guard.sh"));
        assert_eq!(settings, json!({"model": "x"}));
    }

    #[test]
    fn stripping_keeps_a_shared_entry_and_other_events() {
        let mut settings = json!({"hooks": {
            "PreToolUse": [{"matcher": "Bash", "hooks": [
                {"type": "command", "command": "other"},
                {"type": "command", "command": "/h/astlens-guard.sh"},
            ]}],
            "Stop": [],
        }});
        strip_hook(&mut settings, Path::new("/h/astlens-guard.sh"));
        assert_eq!(commands(&settings), ["other"]);
        assert!(settings["hooks"]["Stop"].is_array());
    }

    #[test]
    fn stripping_keeps_a_hook_that_only_mentions_our_file_name() {
        let mut settings = json!({"hooks": {
            "PreToolUse": [{"matcher": "Bash", "hooks": [
                {"type": "command", "command": "bash -x /u/tools/astlens-guard.sh.bak"},
                {"type": "command", "command": "/h/astlens-guard.sh"},
            ]}],
        }});
        strip_hook(&mut settings, Path::new("/h/astlens-guard.sh"));
        assert_eq!(
            commands(&settings),
            ["bash -x /u/tools/astlens-guard.sh.bak"]
        );
    }

    #[test]
    fn settings_keys_keep_their_order() {
        let mut settings: Value = serde_json::from_str(r#"{"z": 1, "a": 2}"#).unwrap();
        add_hook(&mut settings, Path::new("/h/astlens-guard.sh"), "c").unwrap();
        let text = settings.to_string();
        assert!(text.find("\"z\"").unwrap() < text.find("\"a\"").unwrap());
    }

    #[test]
    fn strip_block_removes_only_complete_blocks() {
        assert_eq!(strip_block("a\nB\nx\nE\nb\n", "B", "E"), "a\nb\n");
        assert_eq!(strip_block("a\r\nB\r\nE\r\nb", "B", "E"), "a\r\nb");
        assert_eq!(strip_block("a\nB\nkeep\n", "B", "E"), "a\nB\nkeep\n");
        assert_eq!(strip_block("no block", "B", "E"), "no block");
    }

    #[test]
    fn install_files_can_be_repeated_and_removed() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());
        fs::create_dir_all(paths.claude_settings.parent().unwrap()).unwrap();
        fs::write(&paths.claude_settings, r#"{"model": "x"}"#).unwrap();
        fs::write(&paths.claude_memory, "mine").unwrap();
        fs::write(
            &paths.rc_files[0],
            format!("before\n{RC_BEGIN}\nexport PATH=x\n{RC_END}\nafter\n"),
        )
        .unwrap();

        for _ in 0..2 {
            write_hook(&paths.claude_hook).unwrap();
            add_hook_to_settings(&paths).unwrap();
            add_memory(&paths.claude_memory, MEMORY_TEXT).unwrap();
        }
        let settings = read_settings(&paths.claude_settings).unwrap().unwrap();
        assert_eq!(commands(&settings).len(), 1);
        let memory = fs::read_to_string(&paths.claude_memory).unwrap();
        assert_eq!(memory.matches(MEMORY_BEGIN).count(), 1);
        assert!(memory.starts_with("mine\n"));
        assert!(memory.contains("`get_context`"));
        assert!(memory.contains("`read_symbols`"));
        assert!(memory.contains("after 2–3 retrieval calls"));
        assert!(memory.contains("edit and test when evidence is sufficient"));
        assert!(memory.contains("checkpoint, not a cap"));
        assert!(memory.contains("including config/docs"));
        assert!(memory.contains("for a known small file"));
        assert!(memory.contains("`search_text` for raw matches"));
        assert!(!memory.contains("`astlens_get_context`"));
        assert!(paths.claude_hook.exists());

        remove_files(&paths).unwrap();
        assert!(!paths.claude_hook.exists());
        assert_eq!(
            read_settings(&paths.claude_settings).unwrap().unwrap(),
            json!({"model": "x"})
        );
        assert_eq!(fs::read_to_string(&paths.claude_memory).unwrap(), "mine\n");
        assert_eq!(
            fs::read_to_string(&paths.rc_files[0]).unwrap(),
            "before\nafter\n"
        );
    }

    #[test]
    fn no_enforce_removes_the_hook_but_keeps_the_path_entry() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());
        fs::create_dir_all(paths.claude_settings.parent().unwrap()).unwrap();
        fs::write(&paths.claude_settings, "{}").unwrap();
        let rc = format!("{RC_BEGIN}\nexport PATH=x\n{RC_END}\n");
        fs::write(&paths.rc_files[0], &rc).unwrap();
        write_hook(&paths.claude_hook).unwrap();
        add_hook_to_settings(&paths).unwrap();
        add_memory(&paths.claude_memory, MEMORY_TEXT).unwrap();

        remove_enforcement(&paths).unwrap();
        assert!(!paths.claude_hook.exists());
        let settings = read_settings(&paths.claude_settings).unwrap().unwrap();
        assert!(commands(&settings).is_empty());
        let memory = fs::read_to_string(&paths.claude_memory).unwrap();
        assert!(!memory.contains(MEMORY_BEGIN));
        assert_eq!(fs::read_to_string(&paths.rc_files[0]).unwrap(), rc);
    }

    #[test]
    fn invalid_settings_are_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());
        fs::create_dir_all(paths.claude_settings.parent().unwrap()).unwrap();
        fs::write(&paths.claude_settings, "{ not json").unwrap();
        assert!(add_hook_to_settings(&paths).is_err());
        assert!(remove_files(&paths).is_err());
        assert_eq!(
            fs::read_to_string(&paths.claude_settings).unwrap(),
            "{ not json"
        );
    }

    #[test]
    fn opencode_instructions_can_be_repeated_and_removed() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());
        fs::create_dir_all(paths.opencode_memory.parent().unwrap()).unwrap();
        fs::write(&paths.opencode_memory, "mine").unwrap();

        for _ in 0..2 {
            add_memory(&paths.opencode_memory, OPENCODE_MEMORY_TEXT).unwrap();
        }
        let memory = fs::read_to_string(&paths.opencode_memory).unwrap();
        assert_eq!(memory.matches(MEMORY_BEGIN).count(), 1);
        assert!(memory.starts_with("mine\n"));
        assert!(memory.contains("astlens_read_symbol"));
        assert!(memory.contains("`astlens_get_context`"));
        assert!(memory.contains("`astlens_read_symbols`"));
        assert!(memory.contains("after 2–3 retrieval calls"));
        assert!(memory.contains("edit and test when evidence is sufficient"));
        assert!(memory.contains("checkpoint, not a cap"));
        assert!(memory.contains("including config/docs"));
        assert!(memory.contains("for a known small file"));
        assert!(memory.contains("`astlens_search_text` for raw matches"));
        assert!(!memory.contains("`get_context`"));

        remove_opencode_enforcement(&paths).unwrap();
        assert_eq!(
            fs::read_to_string(&paths.opencode_memory).unwrap(),
            "mine\n"
        );
    }

    #[test]
    fn opencode_setup_writes_the_registration_guard_and_instructions() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());
        setup_opencode(&paths, "/bin/astlens", true).unwrap();

        let config = fs::read_to_string(paths.opencode_config()).unwrap();
        assert_eq!(
            config,
            "{\n  \"mcp\": {\n    \"servers\": {\n      \"astlens\": {\n        \"type\": \"local\",\n        \"command\": [\"/bin/astlens\", \"--serve\"],\n        \"codemode\": false\n      }\n    }\n  }\n}\n"
        );
        assert!(paths.opencode_plugin.exists());
        assert!(paths.opencode_guard.exists());
        assert!(
            fs::read_to_string(&paths.opencode_memory)
                .unwrap()
                .contains(OPENCODE_MEMORY_TEXT.trim_end())
        );
    }

    #[test]
    fn opencode_setup_without_enforce_removes_the_guard_but_not_the_server() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());
        setup_opencode(&paths, "/bin/astlens", true).unwrap();
        setup_opencode(&paths, "/bin/astlens", false).unwrap();

        assert!(!paths.opencode_plugin.exists());
        assert!(!paths.opencode_guard.exists());
        let memory = fs::read_to_string(&paths.opencode_memory).unwrap();
        assert!(!memory.contains(MEMORY_BEGIN));
        assert!(
            fs::read_to_string(paths.opencode_config())
                .unwrap()
                .contains("\"astlens\"")
        );
    }

    #[test]
    fn opencode_setup_writes_where_the_servers_take_effect() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());
        let json = paths.config_dir.join("opencode.json");
        let jsonc = paths.config_dir.join("opencode.jsonc");
        fs::create_dir_all(&paths.config_dir).unwrap();
        // An entry from an earlier install, shadowed by the jsonc servers.
        setup_opencode(&paths, "/bin/astlens", false).unwrap();
        fs::write(
            &jsonc,
            "{\"mcp\": {\"servers\": {\"other\": {\"type\": \"remote\"}}}}\n",
        )
        .unwrap();

        setup_opencode(&paths, "/bin/astlens", false).unwrap();
        let text = fs::read_to_string(&jsonc).unwrap();
        assert!(text.contains("\"astlens\"") && text.contains("\"other\""));
        assert!(!fs::read_to_string(&json).unwrap().contains("\"astlens\""));
    }

    #[test]
    fn opencode_guard_files_can_be_repeated_and_removed() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());

        for _ in 0..2 {
            write_opencode_guard(&paths).unwrap();
        }
        assert!(paths.opencode_plugin.exists());
        assert!(paths.opencode_guard.exists());
        assert!(
            fs::read_to_string(&paths.opencode_plugin)
                .unwrap()
                .contains("astlens-guard")
        );

        remove_opencode_enforcement(&paths).unwrap();
        assert!(!paths.opencode_plugin.exists());
        assert!(!paths.opencode_guard.exists());
        assert!(!paths.opencode_plugin.parent().unwrap().exists());
    }

    #[test]
    fn opencode_guard_leaves_a_shared_plugin_directory() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());
        write_opencode_guard(&paths).unwrap();
        let other = paths.opencode_plugin.parent().unwrap().join("other.ts");
        fs::write(&other, "mine").unwrap();

        remove_opencode_enforcement(&paths).unwrap();
        assert!(!paths.opencode_plugin.exists());
        assert_eq!(fs::read_to_string(other).unwrap(), "mine");
    }

    #[test]
    fn remove_files_tolerates_a_clean_home() {
        let dir = tempfile::tempdir().unwrap();
        remove_files(&paths(dir.path())).unwrap();
    }

    #[test]
    fn the_other_copy_is_named_only_where_this_project_puts_one() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());
        let name = if cfg!(windows) {
            "astlens.exe"
        } else {
            "astlens"
        };
        let script = paths.bin_dir.join(name);
        let cargo = paths.cargo_bin.join(name);
        fs::create_dir_all(&paths.bin_dir).unwrap();
        fs::create_dir_all(&paths.cargo_bin).unwrap();
        let canonical = |path: &Path| path.canonicalize().unwrap();

        // Neither copy exists yet.
        assert_eq!(other_copy(&script, &paths), None);

        fs::write(&cargo, "").unwrap();
        assert_eq!(other_copy(&script, &paths), Some(canonical(&cargo)));

        // The copy that runs is never the answer.
        fs::write(&script, "").unwrap();
        assert_eq!(other_copy(&script, &paths), Some(canonical(&cargo)));
        assert_eq!(other_copy(&cargo, &paths), Some(canonical(&script)));

        // Outside both directories, a file there belongs to nobody.
        let stray = dir.path().join(name);
        fs::write(&stray, "").unwrap();
        assert_eq!(other_copy(&stray, &paths), None);
    }

    #[test]
    fn antigravity_setup_writes_native_mcp_config_and_plugin() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());
        fs::create_dir_all(&paths.agy_config_dir).unwrap();
        fs::write(
            &paths.agy_mcp_config,
            "{\n  \"mcpServers\": {\n    \"other\": {\"command\": \"npx\", \"args\": [\"x\"]}\n  }\n}\n",
        )
        .unwrap();
        // Legacy Python scripts from an older install are cleaned up.
        fs::create_dir_all(paths.agy_legacy_bridge.parent().unwrap()).unwrap();
        fs::write(&paths.agy_legacy_bridge, "#!/usr/bin/env python3\n").unwrap();
        let legacy_py_hook = paths.agy_plugin_dir.join("hooks/agy-guard.py");
        fs::create_dir_all(legacy_py_hook.parent().unwrap()).unwrap();
        fs::write(&legacy_py_hook, "#!/usr/bin/env python3\n").unwrap();

        setup_antigravity(&paths, "/bin/astlens", true).unwrap();

        assert!(!paths.agy_legacy_bridge.exists());
        assert!(!legacy_py_hook.exists());

        let backup = paths.agy_mcp_config.with_extension("json.bak");
        assert!(backup.is_file());
        let config = read_settings(&paths.agy_mcp_config).unwrap().unwrap();
        assert_eq!(config["mcpServers"]["other"]["command"], "npx");
        assert_eq!(config["mcpServers"]["astlens"]["command"], "/bin/astlens");
        assert_eq!(config["mcpServers"]["astlens"]["args"], json!(["--serve"]));
        assert_eq!(
            config["mcpServers"]["astlens"]["env"]["ASTLENS_CLIENT"],
            "antigravity"
        );
        assert_eq!(config["mcpServers"]["astlens"]["disabled"], false);

        let plugin: Value = serde_json::from_str(
            &fs::read_to_string(paths.agy_plugin_dir.join("plugin.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(plugin["name"], "astlens");
        assert_eq!(plugin["version"], env!("CARGO_PKG_VERSION"));
        let hooks: Value = serde_json::from_str(
            &fs::read_to_string(paths.agy_plugin_dir.join("hooks.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            hooks["astlens-guard"]["SessionStart"][0]["command"],
            "\"/bin/astlens\" guard --client antigravity"
        );
        assert!(hooks["astlens-guard"]["PreToolUse"].is_array());
        assert!(paths.agy_plugin_dir.join("assets/logo.svg").is_file());
        let memory = fs::read_to_string(paths.agy_plugin_dir.join("rules/AGENTS.md")).unwrap();
        assert!(memory.contains("read_symbol"));
        assert!(memory.contains("`get_context`"));
        assert!(memory.contains("`read_symbols`"));
        assert!(memory.contains("after 2–3 retrieval calls"));
        assert!(memory.contains("edit and test when evidence is sufficient"));
        assert!(memory.contains("checkpoint, not a cap"));
        assert!(memory.contains("including config/docs"));
        assert!(memory.contains("for a known small file"));
        assert!(memory.contains("`search_text` for raw matches"));
        assert!(!memory.contains("`astlens_get_context`"));
    }

    #[test]
    fn antigravity_setup_without_enforce_removes_plugin_but_keeps_server() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());
        setup_antigravity(&paths, "/bin/astlens", true).unwrap();
        if let Some(rf) = &paths.agy_root_file {
            fs::create_dir_all(rf.parent().unwrap()).unwrap();
            fs::write(rf, "/tmp/ws\n").unwrap();
        }
        setup_antigravity(&paths, "/bin/astlens", false).unwrap();

        assert!(!paths.agy_plugin_dir.exists());
        assert!(!paths.agy_root_file.as_ref().unwrap().exists());
        let config = read_settings(&paths.agy_mcp_config).unwrap().unwrap();
        assert_eq!(config["mcpServers"]["astlens"]["command"], "/bin/astlens");
    }

    #[test]
    fn antigravity_uninstall_cleans_server_and_preserves_shared_files() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());
        fs::create_dir_all(&paths.agy_config_dir).unwrap();
        fs::write(
            &paths.agy_mcp_config,
            "{\"mcpServers\": {\"other\": {\"command\": \"x\"}}}\n",
        )
        .unwrap();

        setup_antigravity(&paths, "/bin/astlens", true).unwrap();
        let custom = paths.agy_plugin_dir.join("notes.txt");
        fs::write(&custom, "keep").unwrap();

        remove_antigravity_server(&paths).unwrap();
        remove_antigravity_enforcement(&paths).unwrap();

        let config = read_settings(&paths.agy_mcp_config).unwrap().unwrap();
        assert!(config["mcpServers"].get("astlens").is_none());
        assert_eq!(config["mcpServers"]["other"]["command"], "x");
        assert!(!paths.agy_plugin_dir.join("hooks.json").exists());
        assert_eq!(fs::read_to_string(custom).unwrap(), "keep");

        // When astlens was the only server, mcpServers itself is cleaned up.
        fs::write(
            &paths.agy_mcp_config,
            "{\"mcpServers\": {\"astlens\": {\"command\": \"/bin/astlens\"}}}\n",
        )
        .unwrap();
        remove_antigravity_server(&paths).unwrap();
        let empty = read_settings(&paths.agy_mcp_config).unwrap().unwrap();
        assert!(empty.get("mcpServers").is_none());
    }

    #[test]
    fn configured_clients_reports_modes() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());
        assert!(configured_clients_in(&paths).is_empty());

        setup_opencode(&paths, "/bin/astlens", false).unwrap();
        setup_antigravity(&paths, "/bin/astlens", true).unwrap();
        assert_eq!(
            configured_clients_in(&paths),
            vec![("opencode", "mcp only"), ("antigravity", "enforced")]
        );

        fs::create_dir_all(paths.claude_mcp.parent().unwrap()).unwrap();
        fs::write(
            &paths.claude_mcp,
            "{\"mcpServers\": {\"astlens\": {\"command\": \"/bin/astlens\"}}}\n",
        )
        .unwrap();
        assert_eq!(
            configured_clients_in(&paths),
            vec![
                ("claude", "mcp only"),
                ("opencode", "mcp only"),
                ("antigravity", "enforced"),
            ]
        );
    }

    #[test]
    fn binary_owner_follows_its_location() {
        let paths = Paths {
            config_dir: PathBuf::new(),
            claude_hook: PathBuf::new(),
            claude_settings: PathBuf::new(),
            claude_memory: PathBuf::new(),
            claude_mcp: PathBuf::new(),
            opencode_memory: PathBuf::new(),
            opencode_plugin: PathBuf::new(),
            opencode_guard: PathBuf::new(),
            agy_app_dir: PathBuf::new(),
            agy_config_dir: PathBuf::new(),
            agy_mcp_config: PathBuf::new(),
            agy_legacy_bridge: PathBuf::new(),
            agy_plugin_dir: PathBuf::new(),
            agy_root_file: None,
            rc_files: Vec::new(),
            cargo_bin: PathBuf::from("/nonexistent-home/.cargo/bin"),
            bin_dir: PathBuf::from("/nonexistent-home/.local/bin"),
        };
        let owner_of = |exe: &str| owner_in(Path::new(exe), &paths);
        assert_eq!(owner_of("/nonexistent-home/.cargo/bin/x"), Owner::Cargo);
        assert_eq!(owner_of("/nonexistent-home/.local/bin/x"), Owner::Script);
        assert_eq!(owner_of("/usr/bin/x"), Owner::PackageManager);
        assert_eq!(owner_of("/opt/x/bin/x"), Owner::PackageManager);
        // A sibling directory that merely starts with the same letters.
        assert_eq!(owner_of("/usrlocal/bin/x"), Owner::User);
        assert_eq!(owner_of("/optional/x"), Owner::User);
        assert_eq!(owner_of("/nonexistent-home/.local/bin2/x"), Owner::User);
        assert_eq!(owner_of("/nonexistent-home/scratch/x"), Owner::User);
    }
}
