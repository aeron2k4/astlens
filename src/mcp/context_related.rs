//! Small syntax-only neighbourhood of a selected, verified definition.
//! Never searches other files or claims that a name resolves to a definition.
use super::*;
use crate::index::mentions::token_at;
use std::collections::HashSet;

pub(super) const MAX_RELATED_SEEDS: usize = 4;
const MAX_RELATED_PER_SEED: usize = 4;
const MAX_RELATED_TOTAL: usize = 8;
const MAX_LOCAL_SYMBOLS: usize = 1024;
const MAX_LOCAL_IDENTS: usize = 8192;
const MAX_DIRECT_IDENTS: usize = 1024;
const MAX_RELATED_BODY_BYTES: usize = 2400;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Reason {
    Owner,
    SignatureUse,
    LocalCallable,
    LocalType,
    OwnerFieldType,
    BodyUse,
}

impl Reason {
    fn label(self) -> &'static str {
        match self {
            Self::Owner => "matches declared owner name",
            Self::SignatureUse => "type name appears in signature",
            Self::LocalCallable => "callable name occurs in selected definition",
            Self::LocalType => "type name occurs in selected definition",
            Self::OwnerFieldType => "type name occurs in owner declaration",
            Self::BodyUse => "type name occurs in callable body",
        }
    }
}

fn is_type(sym: &Symbol) -> bool {
    matches!(
        sym.kind,
        SymbolKind::Struct
            | SymbolKind::Enum
            | SymbolKind::Class
            | SymbolKind::Trait
            | SymbolKind::Interface
            | SymbolKind::Type
    )
}

fn owner_matches(sym: &Symbol, owner: &str) -> bool {
    match owner.rsplit_once("::") {
        Some((parent, name)) => sym.name == name && sym.parent.as_deref() == Some(parent),
        None => sym.name == owner && sym.parent.is_none(),
    }
}

fn token_names<'a>(file: &'a CachedFile, sym: &Symbol, partial: &mut bool) -> HashSet<&'a str> {
    let idents = &file.parsed.idents;
    let first = idents.partition_point(|&offset| (offset as usize) < sym.start_byte);
    let last = idents.partition_point(|&offset| (offset as usize) < sym.end_byte);
    *partial |= last.saturating_sub(first) > MAX_DIRECT_IDENTS;
    idents[first..last]
        .iter()
        .take(MAX_DIRECT_IDENTS)
        .filter_map(|&offset| token_at(&file.source, offset as usize))
        .filter(|token| token.len() <= MAX_CANDIDATE_IDENTITY_BYTES)
        .collect()
}

struct LocalCandidate {
    index: usize,
    identity: Arc<CandidateIdentity>,
    span: (usize, usize),
    reason: Reason,
    line: usize,
}

pub(super) struct RelatedGroup {
    path: PathBuf,
    digest: [u8; 32],
    seed: String,
    owner: Option<String>,
    candidates: Vec<LocalCandidate>,
    partial: bool,
}

impl RelatedGroup {
    pub(super) fn collect(
        path: &Path,
        digest: [u8; 32],
        file: &CachedFile,
        seed: &Symbol,
        deadline: Instant,
    ) -> Self {
        let mut partial = file.parsed.incomplete || file.parsed.has_errors;
        let symbols = &file.parsed.symbols[..file.parsed.symbols.len().min(MAX_LOCAL_SYMBOLS)];
        partial |= symbols.len() < file.parsed.symbols.len();
        let direct = token_names(file, seed, &mut partial);
        // Count identical local declarations before presenting a body. A
        // spelling shared by different owners is an unresolved candidate;
        // where possible retain only the seed's declared owner.
        let mut counts: HashMap<(&str, Option<&str>), usize> = HashMap::new();
        let mut type_counts: HashMap<&str, usize> = HashMap::new();
        let mut owner_callables = HashSet::new();
        for sym in symbols {
            if is_type(sym) || sym.kind.is_callable() {
                *counts
                    .entry((&sym.name, sym.parent.as_deref()))
                    .or_default() += 1;
            }
            if is_type(sym) {
                *type_counts.entry(sym.name.as_str()).or_default() += 1;
            }
            if sym.kind.is_callable() && sym.parent == seed.parent {
                owner_callables.insert(sym.name.as_str());
            }
        }
        let unique_type = |sym: &Symbol| type_counts.get(sym.name.as_str()) == Some(&1);
        let unique =
            |sym: &Symbol| counts.get(&(sym.name.as_str(), sym.parent.as_deref())) == Some(&1);
        let owner = seed.parent.as_deref().and_then(|parent| {
            symbols.iter().find(|sym| {
                is_type(sym)
                    && owner_matches(sym, parent)
                    && unique(sym)
                    // An enclosing class body includes the seed; never
                    // return the whole container solely to show its type.
                    && !(sym.start_byte <= seed.start_byte && seed.end_byte <= sym.end_byte)
            })
        });
        // One narrowly bounded extra hop: types named in the separate
        // owner declaration, e.g. Queue -> Job field type. Never recurse
        // through related function bodies or across file boundaries.
        let owner_types =
            owner.map_or_else(HashSet::new, |sym| token_names(file, sym, &mut partial));
        let mut mentions = Vec::new();
        if is_type(seed) {
            partial |= file.parsed.idents.len() > MAX_LOCAL_IDENTS;
            for &offset in file.parsed.idents.iter().take(MAX_LOCAL_IDENTS) {
                if token_at(&file.source, offset as usize) == Some(seed.name.as_str()) {
                    mentions.push(offset as usize);
                }
            }
        }
        let mut found = Vec::new();
        for (index, sym) in symbols.iter().enumerate() {
            if Instant::now() >= deadline {
                partial = true;
                break;
            }
            if sym.start_byte == seed.start_byte && sym.end_byte == seed.end_byte {
                continue;
            }
            // Exact token/owner spelling is evidence only, not type or
            // dispatch resolution. Do not expand unrelated methods with
            // the same terminal spelling under another owner.
            if (!is_type(sym) && !sym.kind.is_callable())
                || !unique(sym)
                || (sym.start_byte <= seed.start_byte && seed.end_byte <= sym.end_byte)
                || (seed.start_byte <= sym.start_byte && sym.end_byte <= seed.end_byte)
            {
                continue;
            }
            let reason = if owner.is_some_and(|owner| std::ptr::eq(owner, sym)) {
                Reason::Owner
            } else if sym.kind.is_callable() && is_type(seed) && unique_type(seed) {
                let at = mentions.partition_point(|&offset| offset < sym.start_byte);
                if let Some(&offset) = mentions.get(at).filter(|&&offset| offset < sym.end_byte) {
                    if sym.body.is_some_and(|(start, _)| offset < start) {
                        Reason::SignatureUse
                    } else {
                        Reason::BodyUse
                    }
                } else {
                    continue;
                }
            } else if sym.kind.is_callable()
                && direct.contains(sym.name.as_str())
                && (sym.parent == seed.parent
                    || (sym.parent.is_none() && !owner_callables.contains(sym.name.as_str())))
            {
                Reason::LocalCallable
            } else if is_type(sym) && unique_type(sym) && direct.contains(sym.name.as_str()) {
                Reason::LocalType
            } else if is_type(sym) && unique_type(sym) && owner_types.contains(sym.name.as_str()) {
                Reason::OwnerFieldType
            } else {
                continue;
            };
            let Some(identity) = candidate_identity(&sym.name, sym.parent.as_deref(), sym.kind)
            else {
                partial = true;
                continue;
            };
            found.push(LocalCandidate {
                index,
                identity,
                span: (sym.start_byte, sym.end_byte),
                reason,
                line: sym.start_line,
            });
        }
        found.sort_by_key(|c| (c.reason, c.line, c.index));
        partial |= found.len() > MAX_RELATED_PER_SEED;
        found.truncate(MAX_RELATED_PER_SEED);
        Self {
            path: path.to_owned(),
            digest,
            seed: seed.qualified_name(),
            owner: owner.map(Symbol::qualified_name),
            candidates: found,
            partial,
        }
    }

    fn verify<'a>(file: &'a CachedFile, candidate: &LocalCandidate) -> Option<&'a Symbol> {
        let sym = file.parsed.symbols.get(candidate.index)?;
        let (name, parent, kind) = candidate.identity.as_ref();
        (sym.name == *name
            && sym.parent == *parent
            && sym.kind == *kind
            && sym.start_line == candidate.line
            && (sym.start_byte, sym.end_byte) == candidate.span)
            .then_some(sym)
    }
}

impl Workspace {
    pub(super) fn append_related(
        &self,
        out: &mut ContextOutput,
        state: &RootState,
        groups: Vec<RelatedGroup>,
        deadline: Instant,
    ) -> Result<()> {
        let count = groups.iter().map(|g| g.candidates.len()).sum::<usize>();
        let mut slots = count.min(MAX_RELATED_TOTAL);
        let mut partial = count > MAX_RELATED_TOTAL;
        for group in groups {
            self.ensure_context_root(state)?;
            partial |= group.partial;
            if group.candidates.is_empty() {
                continue;
            }
            if slots == 0 || Instant::now() >= deadline || out.remaining() == 0 {
                partial = true;
                break;
            }
            let display = self.display_in(&state.path, &group.path);
            let Ok(file) = self.context_snapshot(state, &group.path) else {
                out.note(format!(
                    "… related context changed or unreadable: {display}\n"
                ));
                continue;
            };
            if content_digest(file.source.as_bytes()) != group.digest {
                out.note(format!("… related context changed: {display}\n"));
                continue;
            }
            for candidate in group.candidates {
                if slots == 0 || Instant::now() >= deadline {
                    partial = true;
                    break;
                }
                let Some(sym) = RelatedGroup::verify(&file, &candidate) else {
                    partial = true;
                    continue;
                };
                let start = symbol_start(&file.parsed, &file.source, sym);
                if out.covered(&group.path, &group.digest, start, sym.end_byte) {
                    continue;
                }
                let cap = (out.remaining() / slots).min(MAX_RELATED_BODY_BYTES);
                slots -= 1;
                let label = format!(
                    "… related same-file candidate from {} ({}; syntax only, not resolved)\n",
                    group.seed,
                    candidate.reason.label()
                );
                if label.len() > cap || !out.note(label.clone()) {
                    partial = true;
                    continue;
                }
                if !out.body_with_limit(&group.path, &display, &file, sym, Some(cap - label.len()))
                {
                    partial = true;
                    let signature = if sym.signature.len() <= 240 {
                        sym.signature.as_str()
                    } else {
                        "[oversized signature]"
                    };
                    out.note(format!(
                        "… {display}:{}-{} [{}] {} [signature only; {signature}]\n",
                        sym.start_line,
                        sym.end_line,
                        sym.kind.as_str(),
                        sym.qualified_name(),
                    ));
                }
            }
            if let Some(owner) = &group.owner
                && Instant::now() < deadline
                && out.remaining() >= 256
            {
                // Small locator-only outline of the same declared owner;
                // no unrelated sibling bodies. Useful when a task must
                // preserve surrounding transitions or public entry points.
                let mut outline = format!(
                    "… {display}: same-owner callable locators ({owner}; signatures not expanded):"
                );
                let mut count = 0;
                for sym in file.parsed.symbols.iter().take(MAX_LOCAL_SYMBOLS) {
                    if !sym.kind.is_callable() || sym.parent.as_ref() != Some(owner) {
                        continue;
                    }
                    let start = symbol_start(&file.parsed, &file.source, sym);
                    if out.covered(&group.path, &group.digest, start, sym.end_byte) {
                        continue;
                    }
                    let locator = format!(" {}:{}", sym.name, sym.start_line);
                    if count >= 8 || outline.len() + locator.len() > 512 {
                        partial = true;
                        break;
                    }
                    outline.push_str(&locator);
                    count += 1;
                }
                if count > 0 {
                    outline.push('\n');
                    out.note(outline);
                }
            }
        }
        if partial {
            out.note(
                "… related context bounded/partial; only batch omitted definitions if necessary\n"
                    .to_owned(),
            );
        }
        Ok(())
    }
}
