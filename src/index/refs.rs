//! Find where a symbol name is used, by identifier tokens in the syntax tree.

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};

use serde::Serialize;

use super::cache::ParseCache;
use super::mentions;
use super::{
    DEFAULT_MAX_FILES, Found, enclosing_symbol, files_under_cached, line_excerpt, par_flat_map,
    slash_path,
};
use crate::ast::parser::{self, Lang, SymbolKind};

#[derive(Debug, Clone, Serialize)]
pub struct RefHit {
    pub path: String,
    pub line: usize,
    pub column: usize,
    /// Trimmed source line.
    pub text: String,
    /// Qualified name of the innermost enclosing symbol.
    pub enclosing: Option<String>,
    /// The occurrence is the name of a definition of the symbol.
    pub is_definition: bool,
}

#[derive(Debug, Clone)]
pub struct RefOptions {
    pub include_definitions: bool,
    /// Upper bound on files walked, to keep huge repositories responsive.
    pub max_files: usize,
    /// Most hits to keep; the others are only counted.
    pub limit: usize,
}

impl Default for RefOptions {
    fn default() -> Self {
        RefOptions {
            include_definitions: false,
            max_files: DEFAULT_MAX_FILES,
            limit: usize::MAX,
        }
    }
}

/// What the text right before an occurrence says about its owner.
#[derive(Debug, PartialEq, Eq)]
enum Owner<'a> {
    /// `Y::name`: a path, so `Y` is the owning type or module.
    Path(&'a str),
    /// `y.name` or `y->name`: a member of whatever `y` is.
    Member(&'a str),
    /// No usable prefix: a bare name or a complex receiver like `f().name`.
    Unknown,
}

fn owner_of(source: &str, start: usize) -> Owner<'_> {
    let before = source[..start].trim_end();
    let (rest, is_path) = if let Some(r) = before.strip_suffix("::") {
        (r, true)
    } else if let Some(r) = before
        .strip_suffix('.')
        .or_else(|| before.strip_suffix("->"))
    {
        (r, false)
    } else {
        return Owner::Unknown;
    };
    let rest = rest.trim_end_matches([' ', '\t']);
    if let Some(rest) = rest.strip_suffix('`')
        && let Some((_, ident)) = rest.rsplit_once('`')
    {
        return if is_path {
            Owner::Path(ident)
        } else {
            Owner::Member(ident)
        };
    }
    let ident_start = rest
        .char_indices()
        .rev()
        .take_while(|&(_, c)| c.is_alphanumeric() || c == '_' || c == '$')
        .last()
        .map_or(rest.len(), |(i, _)| i);
    let ident = &rest[ident_start..];
    match (ident.is_empty(), is_path) {
        (true, _) => Owner::Unknown,
        (false, true) => Owner::Path(ident),
        (false, false) => Owner::Member(ident),
    }
}

/// How an occurrence relates to the owner named in a qualified query.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ownership {
    /// Provably on the owner: `Owner::name`, `Owner.name`, or `Self::name` /
    /// `self.name` inside the owner.
    Owner,
    /// Provably elsewhere: another path, or `Self::name` in another type.
    Foreign,
    /// Cannot tell, e.g. `x.name` or a bare `name`.
    Unknown,
}

struct Candidate {
    hit: RefHit,
    ownership: Ownership,
    /// Followed by a call: `name(` or `name::<T>(`.
    call: bool,
    member: bool,
    def_kind: Option<SymbolKind>,
}

fn classify(found: Owner<'_>, owner: &str, enclosing: Option<&str>) -> Ownership {
    let by_scope = || match enclosing {
        Some(_) if in_scope(enclosing, owner) => Ownership::Owner,
        Some(_) => Ownership::Foreign,
        None => Ownership::Unknown,
    };
    match found {
        Owner::Path(p) | Owner::Member(p) if p == owner => Ownership::Owner,
        Owner::Path("Self" | "self") | Owner::Member("self" | "this" | "Self") => by_scope(),
        Owner::Path("super" | "crate") => Ownership::Unknown,
        Owner::Path(_) => Ownership::Foreign,
        Owner::Member(_) | Owner::Unknown => Ownership::Unknown,
    }
}

/// Whether the occurrence at `start` follows `.`, `->` or `::`, whatever
/// stands before that.
fn after_access(source: &str, start: usize) -> bool {
    let before = source[..start].trim_end();
    before.ends_with('.') || before.ends_with("->") || before.ends_with("::")
}

/// Whether a Ruby occurrence of `name` at `start` is a method call: anything
/// after `.` or `&.`, but after `::` only a lowercase name, since `Foo::Bar`
/// reaches a constant.
fn ruby_access_call(source: &str, start: usize, name: &str) -> bool {
    let before = source[..start].trim_end();
    if before.ends_with("::") {
        name.starts_with(|c: char| c.is_lowercase() || c == '_')
    } else {
        before.ends_with('.')
    }
}

/// Whether the occurrence at `at` binds `name` as a Ruby local: an assignment,
/// a parameter of the `def` on that line, or a block parameter.
fn ruby_binds(source: &str, at: usize, name: &str) -> bool {
    let rest = source[at + name.len()..].trim_start_matches([' ', '\t']);
    let assigned = !["==", "=~", "=>"].iter().any(|p| rest.starts_with(p))
        && (rest.starts_with('=')
            || ["||=", "&&=", "+=", "-=", "*=", "/="]
                .iter()
                .any(|p| rest.starts_with(p)));
    if assigned {
        return true;
    }
    let line_start = source[..at].rfind('\n').map_or(0, |i| i + 1);
    let head = &source[line_start..at];
    head.trim_start().starts_with("def ")
        || head.trim_start().starts_with("define_method")
        || head.matches('|').count() % 2 == 1
}

/// Whether a bare Ruby `name` at `at` is a local variable or parameter: it
/// or an earlier occurrence inside the same symbol binds it.
fn ruby_local(
    source: &str,
    occurrences: &[parser::Occurrence],
    scope_start: usize,
    at: usize,
    name: &str,
) -> bool {
    occurrences
        .iter()
        .filter(|o| o.start_byte >= scope_start && o.start_byte <= at)
        .any(|o| ruby_binds(source, o.start_byte, name))
}

fn is_call(source: &str, end: usize) -> bool {
    let rest = source[end..].trim_start_matches([' ', '\t']);
    rest.starts_with('(') || rest.starts_with("::<")
}

/// Whether qualified name `scope` (`a::Foo::bar`) contains segment `owner`.
fn in_scope(scope: Option<&str>, owner: &str) -> bool {
    scope.is_some_and(|s| s.split("::").any(|seg| seg == owner))
}

/// Every identifier spelled `name` in source files under `dir`, sorted by
/// path and position. `name` may be qualified (`Parser::new`): the last
/// segment is matched, and occurrences that provably belong to another owner
/// are dropped, i.e. paths like `Other::new` and definitions inside another
/// type. Member accesses on receivers of unknown type (`x.new()`) are kept.
pub fn find_references(
    root: &Path,
    dir: &Path,
    cache: &ParseCache,
    name: &str,
    opts: &RefOptions,
) -> Found<RefHit> {
    let mut segments = name.trim().rsplit(['.', ':']).filter(|s| !s.is_empty());
    let name = segments.next().unwrap_or_default();
    let owner = segments.next();
    if name.is_empty() {
        return Found {
            hits: Vec::new(),
            total: 0,
            truncated: false,
            incomplete: 0,
        };
    }
    // A Ruby setter `total=` is spelled `total` at its call sites.
    let word = name
        .strip_suffix('=')
        .filter(|w| w.ends_with(parser::is_ident_char))
        .unwrap_or(name);
    let (files, truncated) = files_under_cached(root, dir, opts.max_files, cache);
    let files: Vec<_> = files
        .into_iter()
        .filter(|p| Lang::from_path(p).is_some())
        .collect();

    // A file whose tokens lack the name's hash holds no occurrence of it, so
    // the names kept in memory spare reading it. A name with other characters
    // (`r#type`) is never one whole token and is looked for in every file.
    let token = mentions::is_token(word).then(|| mentions::hash(word));
    let incomplete = AtomicUsize::new(0);
    let candidates = par_flat_map(&files, |rel| {
        let abs = root.join(rel);
        if let Some(h) = token
            && let Ok(names) = cache.symbol_names(&abs)
            && !names.mentions().contains(h)
        {
            if names.incomplete() {
                incomplete.fetch_add(1, Ordering::Relaxed);
            }
            return Vec::new();
        }
        let file = match cache.get(&abs) {
            Ok(f) => f,
            Err(err) => {
                tracing::debug!(%err, "skipping file in reference search");
                incomplete.fetch_add(1, Ordering::Relaxed);
                return Vec::new();
            }
        };
        if file.parsed.incomplete {
            incomplete.fetch_add(1, Ordering::Relaxed);
        }
        let occurrences = parser::identifier_occurrences(&file.parsed, &file.source, word);
        let ruby = file.parsed.lang == Lang::Ruby;
        let same = |n: &str| n == name || (ruby && n.strip_suffix('=') == Some(name));
        if occurrences.is_empty() {
            return Vec::new();
        }

        // A definition's name is the first occurrence inside its range.
        // `impl Foo` blocks count as uses of `Foo`, not definitions.
        let symbols = &file.parsed.symbols;
        let definitions: Vec<(usize, SymbolKind)> = symbols
            .iter()
            .filter(|s| same(&s.name) && s.kind != SymbolKind::Impl)
            .filter_map(|s| {
                occurrences
                    .iter()
                    .find(|o| o.start_byte >= s.start_byte && o.start_byte < s.end_byte)
                    .map(|o| (o.start_byte, s.kind))
            })
            .collect();

        let go = file.parsed.lang == Lang::Go;
        occurrences
            .iter()
            .filter_map(|o| {
                // The name in a Go `package` clause is no use of anything, and
                // is no mention either, so a file holding only that is skipped
                // above: left out here too, it is never reported. Files often
                // open with a long license header before `package`, so check at
                // any offset.
                if go && mentions::is_package_clause(&file.source.as_bytes()[..o.start_byte]) {
                    return None;
                }
                let def_kind = definitions
                    .iter()
                    .find(|(b, _)| *b == o.start_byte)
                    .map(|&(_, k)| k);
                // A definition is enclosed by its own symbol; report the parent.
                let innermost = enclosing_symbol(symbols, o.start_byte);
                let enclosing = match innermost {
                    Some(s) if def_kind.is_some() && same(&s.name) => s.parent.clone(),
                    other => other.map(|s| s.qualified_name()),
                };
                let escaped = matches!(file.parsed.lang, Lang::Kotlin | Lang::Swift)
                    && file.source[..o.start_byte].ends_with('`');
                let access_start = o.start_byte - usize::from(escaped);
                let found = owner_of(&file.source, access_start);
                // Ruby calls a method on `self` by its bare name, and has no
                // fields: `x.name` is always a call, parentheses or not.
                let bare = found == Owner::Unknown && !after_access(&file.source, access_start);
                // A bare Ruby name may be a local or parameter, which no
                // syntax tells from a call but its own binding does.
                let local = ruby
                    && bare
                    && def_kind.is_none()
                    && ruby_local(
                        &file.source,
                        &occurrences,
                        innermost.map_or(0, |s| s.start_byte),
                        o.start_byte,
                        word,
                    );
                let ownership = match owner {
                    None => Ownership::Unknown,
                    Some(owner) if def_kind.is_some() => match &enclosing {
                        None => Ownership::Unknown,
                        Some(_) if in_scope(enclosing.as_deref(), owner) => Ownership::Owner,
                        Some(_) => Ownership::Foreign,
                    },
                    Some(owner)
                        if ruby && bare && !local && in_scope(enclosing.as_deref(), owner) =>
                    {
                        Ownership::Owner
                    }
                    Some(owner) => classify(found, owner, enclosing.as_deref()),
                };
                let call = is_call(
                    &file.source,
                    o.start_byte + word.len() + usize::from(escaped),
                ) || (ruby && ruby_access_call(&file.source, o.start_byte, word));
                if ownership == Ownership::Foreign {
                    return None;
                }
                Some(Candidate {
                    hit: RefHit {
                        path: slash_path(rel),
                        line: o.line,
                        column: o.column,
                        text: line_excerpt(&file.source, o.start_byte),
                        enclosing,
                        is_definition: def_kind.is_some(),
                    },
                    ownership,
                    call,
                    member: after_access(&file.source, access_start),
                    def_kind,
                })
            })
            .collect()
    });

    // When the definitions on the owner are all functions or methods, keep
    // calls and member accesses through unknown receivers: a method may be
    // passed as a value. Bare variables and parameters merely sharing the
    // name are still dropped.
    let target_kinds: Vec<SymbolKind> = candidates
        .iter()
        .filter(|c| c.ownership == Ownership::Owner)
        .filter_map(|c| c.def_kind)
        .collect();
    let calls_only =
        owner.is_some() && !target_kinds.is_empty() && target_kinds.iter().all(|k| k.is_callable());
    let mut total = 0;
    let mut kept = 0;
    let hits: Vec<RefHit> = candidates
        .into_iter()
        .filter(|c| opts.include_definitions || c.def_kind.is_none())
        .filter(|c| {
            !calls_only
                || c.def_kind.is_some()
                || c.ownership == Ownership::Owner
                || c.call
                || c.member
        })
        .filter_map(|c| {
            total += 1;
            if kept < opts.limit {
                kept += 1;
                Some(c.hit)
            } else {
                None
            }
        })
        .collect();
    Found {
        hits,
        total,
        truncated,
        incomplete: incomplete.into_inner(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn fixture() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(
            root.join("src/lib.rs"),
            "pub fn load() {}\n\n// load is documented here\nfn run() {\n    load();\n    let s = \"load\";\n}\n",
        )
        .unwrap();
        fs::write(
            root.join("app.py"),
            "from lib import load\n\ndef main():\n    load()\n",
        )
        .unwrap();
        fs::write(root.join("notes.txt"), "load").unwrap();
        dir
    }

    #[test]
    fn finds_uses_and_skips_comments_strings_and_definitions() {
        let dir = fixture();
        let root = dir.path();
        let cache = ParseCache::default();
        let hits = find_references(root, root, &cache, "load", &RefOptions::default());
        let found: Vec<_> = hits
            .iter()
            .map(|h| (h.path.as_str(), h.line, h.enclosing.as_deref()))
            .collect();
        assert_eq!(
            found,
            [
                ("app.py", 1, None),
                ("app.py", 4, Some("main")),
                ("src/lib.rs", 5, Some("run")),
            ]
        );
        assert_eq!(hits[2].text, "load();");
    }

    #[test]
    fn incomplete_parses_are_counted_with_hits_and_through_the_names_fast_skip() {
        use super::super::cache::PersistentStore;
        use super::super::{git, store_format};
        use heed::types::Bytes;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let store_dir = tempfile::tempdir().unwrap();
        let store = PersistentStore::open(store_dir.path()).unwrap();
        let database_dir = fs::read_dir(store_dir.path())
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        // Seed incomplete parses directly: real query timeouts depend on machine
        // load, and the cache deliberately does not persist them itself.
        drop(store);
        // SAFETY: PersistentStore has closed this environment; all access goes
        // through heed transactions, with no external file modifications.
        let env = unsafe {
            heed::EnvOpenOptions::new()
                .map_size(1 << 30)
                .open(database_dir)
                .unwrap()
        };
        let mut txn = env.write_txn().unwrap();
        let db = env
            .open_database::<Bytes, Bytes>(&txn, None)
            .unwrap()
            .unwrap();
        for (name, source) in [
            ("hit.rs", "fn run() { load(); }\n"),
            ("miss.rs", "fn other() {}\n"),
        ] {
            let path = root.join(name);
            fs::write(&path, source).unwrap();
            let mut parsed = parser::parse_path(&path, source).unwrap();
            parsed.incomplete = true;
            let blob = git::blob_hash(source.as_bytes());
            // PersistentStore's header: language, flags (incomplete), hash length.
            let mut stored = vec![parsed.lang.index() as u8, 2, blob.len() as u8];
            stored.extend_from_slice(blob.as_bytes());
            stored.extend_from_slice(&store_format::encode(&parsed));
            db.put(&mut txn, path.as_os_str().as_encoded_bytes(), &stored)
                .unwrap();
        }
        txn.commit().unwrap();
        drop(env);
        fs::write(root.join("complete.rs"), "fn run() { load(); }\n").unwrap();
        let cache =
            ParseCache::default().with_store(PersistentStore::open(store_dir.path()).unwrap());

        // Exercise both cold and warm compact names, including a non-token
        // query that bypasses the names fast skip and finds no occurrences.
        for _ in 0..2 {
            for (name, total) in [("load", 2), ("absent", 0), ("missing-name", 0)] {
                let found = find_references(root, root, &cache, name, &RefOptions::default());
                assert_eq!(found.incomplete, 2, "query {name}");
                assert_eq!(found.total, total, "query {name}");
                assert_eq!(found.hits.len(), total, "query {name}");
                assert!(!found.truncated);
            }
        }
        assert_eq!(cache.stats().store_hits, 2);
    }

    #[test]
    fn cache_errors_are_counted_once_per_file_without_losing_valid_hits() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("valid.rs"), "fn run() { load(); }\n").unwrap();
        fs::write(root.join("binary.rs"), [0xff]).unwrap();
        fs::write(root.join("large.rs"), " ".repeat(65)).unwrap();
        fs::write(root.join("notes.txt"), [0xff]).unwrap();
        let cache = ParseCache::new(16, 64);

        for name in ["load", "absent", "missing-name"] {
            for limit in [0, 10] {
                let found = find_references(
                    root,
                    root,
                    &cache,
                    name,
                    &RefOptions {
                        limit,
                        ..RefOptions::default()
                    },
                );
                let total = usize::from(name == "load");
                assert_eq!(found.incomplete, 2, "query {name}, limit {limit}");
                assert_eq!(found.total, total);
                assert_eq!(found.hits.len(), total.min(limit));
                assert!(!found.truncated);
                if let Some(hit) = found.hits.first() {
                    assert_eq!(hit.path, "valid.rs");
                }
            }
        }
    }

    #[test]
    fn a_go_package_clause_is_no_reference() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        // One file only names the package (after a long license banner), the
        // other also uses the name.
        let banner = format!("// {}\n", "license ".repeat(50));
        fs::write(
            root.join("a.go"),
            format!("{banner}package store\n\nfunc A() {{}}\n"),
        )
        .unwrap();
        fs::write(
            root.join("b.go"),
            "package store\n\nfunc B() { store := 1; _ = store }\n",
        )
        .unwrap();
        let cache = ParseCache::default();
        let hits = find_references(root, root, &cache, "store", &RefOptions::default());
        let found: Vec<_> = hits.iter().map(|h| (h.path.as_str(), h.line)).collect();
        assert_eq!(found, [("b.go", 3), ("b.go", 3)]);
    }

    #[test]
    fn reads_the_owner_before_an_occurrence() {
        let src = "Foo::new(); x.new(); p->new; f().new; new; Foo :: bar::new";
        let at = |needle: &str| owner_of(src, src.find(needle).unwrap() + needle.len() - 3);
        assert_eq!(at("Foo::new"), Owner::Path("Foo"));
        assert_eq!(at("x.new"), Owner::Member("x"));
        assert_eq!(at("p->new"), Owner::Member("p"));
        assert_eq!(at("().new"), Owner::Unknown);
        assert_eq!(at("; new"), Owner::Unknown);
        assert_eq!(at("bar::new"), Owner::Path("bar"));
    }

    #[test]
    fn qualified_python_method_keeps_callback_values() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(
            root.join("app.py"),
            "class Handler:\n    def run(self):\n        return self.run\n\nclass Other:\n    def run(self):\n        return self.run\n\ndef register(handler):\n    connect(callback=handler.run)\n    connect(callback=Handler.run)\n    handler.run()\n    connect(callback=make_handler().run)\n",
        )
        .unwrap();
        let cache = ParseCache::default();
        for include_definitions in [false, true] {
            let opts = RefOptions {
                include_definitions,
                ..Default::default()
            };
            let hits = find_references(root, root, &cache, "Handler::run", &opts);
            let lines: Vec<_> = hits.iter().map(|h| h.line).collect();
            let expected = if include_definitions {
                vec![2, 3, 10, 11, 12, 13]
            } else {
                vec![3, 10, 11, 12, 13]
            };
            assert_eq!(lines, expected);
        }
    }

    #[test]
    fn qualified_name_drops_other_owners() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(
            root.join("lib.rs"),
            "struct A;\nstruct B;\nimpl A {\n    fn new() -> Self { A }\n    fn make() -> Self { Self::new() }\n}\nimpl B {\n    fn new() -> Self { B }\n}\nfn f(x: A) {\n    A::new();\n    B::new();\n    x.new();\n    let new = 1;\n    g(new, x.new);\n}\n",
        )
        .unwrap();
        let cache = ParseCache::default();
        let opts = RefOptions {
            include_definitions: true,
            ..Default::default()
        };
        let lines = |name: &str| -> Vec<usize> {
            find_references(root, root, &cache, name, &opts)
                .iter()
                .map(|h| h.line)
                .collect()
        };
        assert_eq!(lines("new"), [4, 5, 8, 11, 12, 13, 14, 15, 15]);
        // `Self::new()` on line 5 is inside `impl A`; the variable `new`
        // is not a call. Keep `x.new`: its receiver's type is unknown and
        // a member access may refer to a method value.
        assert_eq!(lines("A::new"), [4, 5, 11, 13, 15]);
        assert_eq!(lines("B::new"), [8, 12, 13, 15]);
    }

    #[test]
    fn a_ruby_method_is_called_without_parentheses() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(
            root.join("cart.rb"),
            "class Cart\n  def total\n    1\n  end\n\n  def show\n    total\n  end\nend\n\nclass User\n  def total\n    2\n  end\nend\n",
        )
        .unwrap();
        fs::write(
            root.join("co.rb"),
            "def checkout(cart)\n  cart.total\nend\n",
        )
        .unwrap();
        let cache = ParseCache::default();
        let hits = find_references(root, root, &cache, "Cart::total", &RefOptions::default());
        let found: Vec<_> = hits.iter().map(|h| (h.path.as_str(), h.line)).collect();
        assert_eq!(found, [("cart.rb", 7), ("co.rb", 2)]);
    }

    #[test]
    fn ruby_locals_constants_chains_and_setters() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(
            root.join("cart.rb"),
            "class Cart\n  def total\n    1\n  end\n\n  def total=(v)\n    @t = v\n  end\n\n  def foo(total)\n    total + 1\n  end\n\n  def bar\n    total = 3\n    total\n  end\n\n  def baz\n    total\n  end\nend\n",
        )
        .unwrap();
        fs::write(
            root.join("co.rb"),
            "def checkout(cart)\n  cart\n    .total\nend\n\ndef rename(cart)\n  cart.total = 5\n  Shop::total\n  Shop::Total\nend\n",
        )
        .unwrap();
        let cache = ParseCache::default();
        let lines = |q: &str| -> Vec<(String, usize)> {
            find_references(root, root, &cache, q, &RefOptions::default())
                .hits
                .iter()
                .map(|h| (h.path.clone(), h.line))
                .collect()
        };
        // Parameter and local named `total` are no calls; the bare use in
        // `baz`, and the calls through another receiver, are.
        let got = lines("Cart::total");
        assert!(got.contains(&("cart.rb".into(), 20)), "{got:?}");
        assert!(got.contains(&("co.rb".into(), 3)), "{got:?}");
        assert!(
            !got.iter()
                .any(|(p, l)| p == "cart.rb" && (10..=16).contains(l)),
            "{got:?}"
        );
        // A setter is spelled without `=` where it is used.
        let got = lines("Cart::total=");
        assert!(got.contains(&("co.rb".into(), 7)), "{got:?}");
        // A constant path is not a call.
        let got = lines("Shop::Total");
        assert!(got.contains(&("co.rb".into(), 9)), "{got:?}");
    }

    #[test]
    fn escaped_identifiers_match_names_and_filter_foreign_owners() {
        for (extension, source, query, expected_name) in [
            (
                "kt",
                "class Handler {\n    fun `when`() {}\n}\nclass Other {\n    fun `when`() { this.`when`() }\n}\nfun caller() {\n    Handler.`when`()\n    obj.`when`()\n    `when`()\n}\n",
                "Handler::when",
                "when",
            ),
            (
                "swift",
                "class Handler {\n    func `repeat`() {}\n}\nclass Other {\n    func `repeat`() { self.`repeat`() }\n}\nfunc caller() {\n    Handler.`repeat`()\n    obj.`repeat`()\n    `repeat`()\n}\n",
                "Handler::repeat",
                "repeat",
            ),
            (
                "kt",
                "class Handler {\n    fun `has space`() {}\n}\nclass Other {\n    fun `has space`() { this.`has space`() }\n}\nfun caller() {\n    Handler.`has space`()\n    obj.`has space`()\n    `has space`()\n}\n",
                "Handler::has space",
                "has space",
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            fs::write(dir.path().join(format!("app.{extension}")), source).unwrap();
            let cache = ParseCache::default();
            let parsed = parser::parse_source(
                Lang::from_path(Path::new(&format!("app.{extension}"))).unwrap(),
                source,
            )
            .unwrap();
            assert!(!parsed.has_errors, "{extension}");
            let hits = find_references(
                dir.path(),
                dir.path(),
                &cache,
                query,
                &RefOptions::default(),
            );
            assert_eq!(hits.total, 3, "{extension}: {query}: {:?}", hits.hits);
            assert_eq!(hits.iter().map(|h| h.line).collect::<Vec<_>>(), [8, 9, 10]);
            for hit in hits.iter() {
                let line = source.lines().nth(hit.line - 1).unwrap();
                assert!(line[hit.column..].starts_with(expected_name));
                assert!(!line[..hit.column].ends_with("Other.`"));
            }
            let with_definitions = find_references(
                dir.path(),
                dir.path(),
                &cache,
                query,
                &RefOptions {
                    include_definitions: true,
                    ..Default::default()
                },
            );
            assert_eq!(with_definitions.total, 4, "{extension}: {query}");
            if expected_name.contains(' ') {
                let prefixes = find_references(
                    dir.path(),
                    dir.path(),
                    &cache,
                    "has",
                    &RefOptions::default(),
                );
                assert_eq!(prefixes.total, 0);
            }
        }
    }

    #[test]
    fn includes_definitions_on_request_and_filters_by_dir() {
        let dir = fixture();
        let root = dir.path();
        let cache = ParseCache::default();
        let opts = RefOptions {
            include_definitions: true,
            ..Default::default()
        };
        let hits = find_references(root, &root.join("src"), &cache, "lib::load", &opts);
        let found: Vec<_> = hits.iter().map(|h| (h.line, h.is_definition)).collect();
        assert_eq!(found, [(1, true), (5, false)]);
        assert_eq!(hits[0].enclosing, None);
    }
}
