//! Learn only from evidence that the current index can reproduce.
use super::{identifier_words, query_terms, ScoredItem, SourceType};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const TTL: u64 = 30 * 86400;
const CAP: usize = 256;

fn digest(input: &str) -> String {
    hex::encode(Sha256::digest(input.as_bytes()))
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[derive(Default, Serialize, Deserialize)]
struct History {
    requests: u64,
    gaps: u64,
    inspected: u64,
    applied: u64,
    revoked: u64,
    pending: Option<(u32, String)>,
    #[serde(default)]
    choices: Vec<String>,
    failures: u64,
    trials: Vec<Trial>,
    #[serde(default)]
    routes: Vec<Route>,
    #[serde(default)]
    budgets: Vec<(String, usize, u64)>,
}

#[derive(Serialize, Deserialize)]
struct Trial {
    intent: String,
    evidence: String,
    symbol: Option<String>,
    seen: u64,
    confirmed: bool,
}

impl History {
    fn ceiling(&mut self, key: String, size: usize, ts: u64) -> usize {
        self.budgets
            .retain(|(_, _, at)| ts.saturating_sub(*at) < TTL);
        if let Some((_, bytes, _)) = self.budgets.iter().find(|(k, _, _)| k == &key) {
            return *bytes;
        }
        if self.budgets.len() >= CAP {
            self.budgets.remove(0);
        }
        self.budgets.push((key, size, ts));
        size
    }

    // Stage a challenger without changing the original response. A later request
    // must independently recover the same evidence and pass the budget guard.
    fn decide(
        &mut self,
        intent: String,
        proposal: Option<(String, Option<String>)>,
        gap: bool,
        ts: u64,
    ) -> bool {
        self.pending = None;
        self.choices.clear();
        self.requests += 1;
        self.gaps += u64::from(gap);
        self.trials.retain(|r| ts.saturating_sub(r.seen) < TTL);
        let old = self
            .trials
            .iter()
            .position(|r| r.intent == intent)
            .map(|i| self.trials.remove(i));
        let Some((evidence, symbol)) = proposal else {
            self.revoked += u64::from(old.is_some());
            return false;
        };
        let same = old
            .as_ref()
            .is_some_and(|r| r.evidence == evidence && r.symbol == symbol);
        self.revoked += u64::from(old.is_some() && !same);
        // Transfer a confirmed preference to a rephrasing only when the
        // same source wins the independent comparison for the new query.
        let transfer = self
            .trials
            .iter()
            .any(|r| r.confirmed && r.symbol == symbol && r.evidence == evidence);
        let confirmed = symbol.is_none() || transfer || (same && old.is_some_and(|r| r.confirmed));
        if self.trials.len() >= CAP {
            self.trials.remove(0);
        }
        if symbol.is_some() {
            self.pending = Some((std::process::id(), intent.clone()));
        }
        self.trials.push(Trial {
            intent,
            evidence,
            symbol,
            seen: ts,
            confirmed,
        });
        (same || transfer) && confirmed
    }

    // Same-name matches need a concrete inspection to break the tie. Only
    // hashes from the last response are eligible, scoped to the serving process.
    fn tied(
        &mut self,
        key: String,
        evidence: String,
        choices: Vec<String>,
        ts: u64,
    ) -> Option<usize> {
        let selected = self
            .trials
            .iter()
            .find(|r| r.intent == key && r.evidence == evidence)
            .and_then(|r| r.symbol.as_ref())
            .and_then(|id| choices.iter().position(|c| c == id))
            .unwrap_or(0);
        let id = choices.get(selected)?.clone();
        let use_it = self.decide(key, Some((evidence, Some(id))), true, ts);
        self.choices = choices;
        (use_it && selected != 0).then_some(selected)
    }

    fn inspect(&mut self, symbol: &str, ts: u64) {
        let Some(last) = self.trials.last_mut() else {
            return;
        };
        if self.pending.take() != Some((std::process::id(), last.intent.clone())) {
            return;
        }
        if ts.saturating_sub(last.seen) > 180 {
            return;
        }
        if self.choices.iter().any(|id| id == symbol) {
            self.revoked += u64::from(last.confirmed && last.symbol.as_deref() != Some(symbol));
            last.symbol = Some(symbol.to_owned());
        }
        if last.symbol.as_deref() == Some(symbol) {
            last.confirmed = true;
            self.inspected += 1;
        } else if last.confirmed {
            // A contrary inspection suspends reuse, including paraphrases.
            let previous = last.evidence.clone();
            self.trials.retain(|r| r.evidence != previous);
            self.revoked += 1;
        }
    }
}

#[derive(Serialize, Deserialize)]
struct Route {
    query: String,
    result: String,
    source: String,
    pending: Option<(bool, u64)>,
    confirmed: Option<u64>,
}

impl History {
    fn stage(&mut self, query: String, result: String, source: &str, search: bool, ts: u64) {
        self.routes.retain(|r| {
            r.confirmed.is_some_and(|t| ts.saturating_sub(t) < TTL)
                || r.pending.is_some_and(|(_, t)| ts.saturating_sub(t) < 1800)
        });
        let confirmed = self
            .routes
            .iter()
            .position(|r| r.query == query && r.result == result && r.source == source)
            .and_then(|i| self.routes.remove(i).confirmed);
        if self.routes.len() >= 128 {
            self.routes.remove(0);
        }
        self.routes.push(Route {
            query,
            result,
            source: source.to_string(),
            pending: Some((search, ts)),
            confirmed,
        });
    }

    fn confirm(
        &mut self,
        query: &str,
        result: &str,
        search: bool,
        verified: bool,
        ts: u64,
    ) -> bool {
        let Some(route) = self.routes.iter_mut().rev().find(|r| {
            r.query == query
                && r.result == result
                && r.pending
                    .is_some_and(|(s, t)| s == search && ts.saturating_sub(t) < 1800)
        }) else {
            return false;
        };
        route.pending = None;
        route.confirmed = verified.then_some(ts);
        if !verified {
            self.revoked += 1;
        }
        true
    }

    fn best_route(&self, key: &str, ts: u64) -> Option<(&str, &str)> {
        self.routes
            .iter()
            .filter(|r| r.query == key && r.confirmed.is_some_and(|t| ts.saturating_sub(t) < TTL))
            .max_by_key(|r| r.confirmed)
            .map(|r| (r.source.as_str(), r.result.as_str()))
    }
}

pub(crate) fn stage_route(path: &str, query: &str, source: &str, search: bool, text: &str) {
    if mode().is_none() {
        return;
    }
    if let Some(dir) = location(path) {
        let _ = update(&dir, |h| {
            h.stage(
                digest(query.trim()),
                digest(text.trim()),
                source,
                search,
                now(),
            );
            false
        });
    }
}

/// Match the host's final-answer check to a recent MCP result, once.
pub fn record_verified_outcome(
    path: &str,
    query: &str,
    tool: &str,
    verified: bool,
    evidence: &str,
) -> bool {
    if mode().is_none() || !matches!(tool, "memory_context" | "search") {
        return false;
    }
    let Some(dir) = location(path) else {
        return false;
    };
    update(&dir, |h| {
        h.confirm(
            &digest(query.trim()),
            &digest(evidence.trim()),
            tool == "search",
            verified,
            now(),
        )
    })
    .unwrap_or(false)
}

// Never replay saved text. A changed result or a more costly alternative loses.
pub(crate) fn verified_route(
    path: &str,
    query: &str,
    baseline: &str,
    render: impl FnOnce(&str) -> Option<(&'static str, String)>,
) -> Option<(&'static str, String)> {
    if !mode()? {
        return None;
    }
    let file = location(path)?.join("state.json");
    if fs::metadata(&file).ok()?.len() > 256 * 1024 {
        return None;
    }
    let state: History = serde_json::from_slice(&fs::read(file).ok()?).ok()?;
    let (source, result) = state.best_route(&digest(query.trim()), now())?;
    let (tool, text) = render(source)?;
    (text.len() <= baseline.len()
        && crate::estimate_tokens(&text) <= crate::estimate_tokens(baseline)
        && digest(text.trim()) == result)
        .then_some((tool, text))
}

fn location(path: &str) -> Option<PathBuf> {
    let root = fs::canonicalize(path).ok()?;
    let scope = if std::env::var("INFIGRAPH_BACKEND").as_deref() == Ok("neo4j") {
        let registry = infigraph_core::multi::Registry::load().ok()?;
        let ns = registry.resolve_repo_namespace(&root)?;
        format!("remote:{ns}:{root:?}")
    } else {
        format!("local:{root:?}")
    };
    Some(
        dirs_next::home_dir()?
            .join(".infigraph/lm2-v1")
            .join(digest(&scope)),
    )
}

// A locked read-modify-rename prevents concurrent MCP processes from sharing
// partial state. A read-only home, contention or corrupt file leaves ranking alone.
fn update(dir: &Path, change: impl FnOnce(&mut History) -> bool) -> Option<bool> {
    fs::create_dir_all(dir).ok()?;
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join("lock"))
        .ok()?;
    lock.try_lock_exclusive().ok()?;
    let file = dir.join("state.json");
    let mut state: History = match fs::metadata(&file) {
        Ok(m) if m.len() <= 256 * 1024 => serde_json::from_slice(&fs::read(&file).ok()?).ok()?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => History::default(),
        _ => return None,
    };
    let apply = change(&mut state);
    let temp = dir.join("pending");
    fs::write(&temp, serde_json::to_vec(&state).ok()?).ok()?;
    fs::rename(temp, file).ok()?;
    Some(apply)
}

// Keep the first response size while the leading evidence is unchanged.
// A different lead starts a fresh budget so stale limits cannot hide a new answer.
pub(super) fn cap_repeat(
    path: &str,
    query: &str,
    sources: &str,
    limit: usize,
    depth: &str,
    items: &mut Vec<ScoredItem>,
) -> anyhow::Result<()> {
    if items.is_empty() || mode() != Some(true) {
        return Ok(());
    }
    let Some(dir) = location(path) else {
        return Ok(());
    };
    let key = digest(&format!(
        "{sources}:{limit}:{depth}:{}:{query}",
        digest(&items[0].rendered_text)
    ));
    let mut size = super::render_output(query, items)?.len();
    let mut ceiling = size;
    if update(&dir, |state| {
        ceiling = state.ceiling(key, size, now());
        size > ceiling
    }) == Some(true)
    {
        while size > ceiling && items.len() > 1 {
            items.pop();
            size = super::render_output(query, items)?.len();
        }
    }
    Ok(())
}

fn mode() -> Option<bool> {
    match std::env::var("INFIGRAPH_LM2_LEARNING").as_deref() {
        Ok("off") | Ok("0") => None,
        Ok("observe") => Some(false),
        _ => Some(true),
    }
}

pub(crate) fn inspected(args: &serde_json::Value, response: &str) {
    let (Some(path), Some(id)) = (args["path"].as_str(), args["symbol_id"].as_str()) else {
        return;
    };
    if mode().is_none()
        || !response.contains("Source:")
        || !response.contains("```")
        || !(response.starts_with("=== Method ") || response.starts_with("=== Function "))
    {
        return;
    }
    if let Some(dir) = location(path) {
        let _ = update(&dir, |h| {
            h.inspect(&digest(id), now());
            false
        });
    }
}

pub(crate) fn failure(args: &serde_json::Value) {
    if mode().is_none() {
        return;
    }
    if let Some(dir) = args["path"].as_str().and_then(location) {
        let _ = update(&dir, |h| {
            h.failures += 1;
            h.pending = None;
            false
        });
    }
}

fn intent(kind: &str, query: &str) -> String {
    let lower = query.to_lowercase();
    let mut words = query_terms(&lower);
    words.sort_unstable();
    words.dedup();
    digest(&format!("{kind}:{words:?}"))
}

fn observe(path: &str, key: String, proposal: Option<(String, Option<String>)>, gap: bool) -> bool {
    let Some(apply) = mode() else { return false };
    let Some(dir) = location(path) else {
        return false;
    };
    update(&dir, |state| {
        let use_it = state.decide(key, proposal, gap, now()) && apply;
        state.applied += u64::from(use_it);
        use_it
    })
    .unwrap_or(false)
}

fn implementation(text: &str) -> bool {
    let mut lines = text.lines();
    let path = lines.next().unwrap_or_default().trim_start_matches("#### ");
    if path
        .split("::")
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|part| {
            matches!(
                part,
                "bench"
                    | "benches"
                    | "benchmark"
                    | "benchmarks"
                    | "fixture"
                    | "fixtures"
                    | "examples"
                    | "test"
                    | "tests"
                    | "spec"
            )
        })
    {
        return false;
    }
    let Some(kind) = lines.next() else {
        return false;
    };
    (kind.starts_with("Kind: Function |") || kind.starts_with("Kind: Method |"))
        && text
            .split("```")
            .nth(1)
            .is_some_and(|body| !body.trim().is_empty())
}

// An inspection is a weak preference. Move an implementation only if the
// question matches more of its identifier and the body is still available.
fn exact_python_owner(query: &str, id: &str) -> bool {
    let Some((file, symbol)) = id.split_once("::") else {
        return false;
    };
    let Some(module) = file
        .strip_prefix("src/")
        .unwrap_or(file)
        .strip_suffix(".py")
    else {
        return false;
    };
    !module.is_empty()
        && query == format!("{}.{}", module.replace('/', "."), symbol.replace("::", "."))
}

// Import paths start at the checkout. History and graph edges still use the
// fully qualified ID, so equal paths in two repositories cannot share a vote.
fn matches_owner(path: &str, query: &str, id: &str) -> bool {
    if std::env::var("INFIGRAPH_BACKEND").as_deref() != Ok("neo4j") {
        return exact_python_owner(query, id);
    }
    infigraph_core::multi::Registry::load()
        .ok()
        .and_then(|registry| registry.resolve_repo_namespace(Path::new(path)))
        .and_then(|repo| super::super::helpers::checkout_file(Some(&repo), id))
        .is_some_and(|relative| exact_python_owner(query, relative))
}

#[test]
fn remote_python_ownership_keeps_the_module_exact() {
    let id = "org/repo/src/anyio/to_thread.py::run_sync";
    let relative = super::super::helpers::checkout_file(Some("org/repo"), id).unwrap();
    assert!(exact_python_owner("anyio.to_thread.run_sync", relative));
    assert!(!exact_python_owner("to_thread.run_sync", relative));
    assert!(!exact_python_owner("anyio.from_thread.run_sync", relative));
}

pub(super) fn code(path: &str, query: &str, items: &mut [ScoredItem]) {
    if mode().is_none() {
        return;
    }
    let lower = query.to_lowercase();
    let terms = query_terms(&lower);
    let relevance = |item: &ScoredItem| {
        let name = item.id.rsplit("::").next().unwrap_or_default();
        let words = identifier_words(name).to_lowercase();
        let mut coverage = words
            .split_whitespace()
            .filter(|w| terms.contains(w))
            .count();
        if terms.contains(&name.to_lowercase().as_str()) {
            coverage += 2;
        }
        coverage
    };
    let mut code = items
        .iter()
        .enumerate()
        .filter(|(_, i)| i.source_type == SourceType::Code);
    let Some((first, top)) = code.next() else {
        observe(path, intent("code", query), None, true);
        return;
    };
    // A precise query or an anchor must retain its own ordering.
    let name = query.trim();
    // A fully qualified follow-up independently identifies a prior tied result.
    if top.score == 1.0
        && name.contains('.')
        && matches_owner(path, name, &top.id)
        && implementation(&top.rendered_text)
        && !code.clone().any(|(_, item)| item.score == 1.0)
    {
        if let Some(dir) = location(path) {
            let id = digest(&top.id);
            update(&dir, |h| {
                if h.choices.contains(&id) {
                    h.inspect(&id, now());
                }
                false
            });
        }
    }
    if top.id.rsplit("::").next() == Some(name)
        && name.chars().all(|c| c.is_alphanumeric() || c == '_')
        && top.score == 1.0
    {
        let matches = items
            .iter()
            .enumerate()
            .filter(|(_, item)| {
                item.source_type == SourceType::Code
                    && item.score == top.score
                    && item.id.rsplit("::").next() == Some(name)
            })
            .take(17)
            .collect::<Vec<_>>();
        if (2..=16).contains(&matches.len()) {
            let key = digest(&format!("tie:{name}"));
            let evidence = digest(
                &matches
                    .iter()
                    .map(|(_, item)| digest(&format!("{}\n{}", item.id, item.rendered_text)))
                    .collect::<String>(),
            );
            let choices = matches.iter().map(|(_, item)| digest(&item.id)).collect();
            let mut target = None;
            if let Some(dir) = location(path) {
                update(&dir, |h| {
                    let selected = h.tied(key, evidence, choices, now());
                    if mode() == Some(true) {
                        target = selected
                            .map(|i| matches[i])
                            .filter(|(_, item)| implementation(&item.rendered_text))
                            .map(|(i, _)| i);
                    }
                    h.applied += u64::from(target.is_some());
                    false
                });
            }
            if let Some(i) = target {
                items.swap(first, i);
            }
            return;
        }
    }
    let best = code
        .filter(|(_, i)| implementation(&i.rendered_text) && relevance(i) > relevance(top))
        .max_by_key(|(_, i)| relevance(i));
    let target = best.map(|(i, _)| i);
    let proposal = best.map(|(_, item)| {
        (
            digest(&format!("{}\n{}", top.rendered_text, item.rendered_text)),
            Some(digest(&item.id)),
        )
    });
    if observe(
        path,
        intent("code", query),
        proposal,
        target.is_some() || relevance(top) == 0,
    ) {
        if let Some(i) = target {
            items.swap(first, i);
        }
    }
}

// A document trial compares the ordinary passages with an independently
// extracted definition from the same source. Never persist passage text.
#[derive(Default)]
pub(super) struct Challenger {
    choice: Option<(String, String, String)>,
    ambiguous: bool,
}

impl Challenger {
    pub(super) fn consider(
        &mut self,
        query: &str,
        text: &str,
        id: &str,
        file: &str,
        location: &str,
    ) {
        if self.ambiguous || mode().is_none() {
            return;
        }
        let Some(body) = definition(query, text) else {
            return;
        };
        if let Some((_, prev, old)) = &self.choice {
            self.ambiguous =
                prev != file || old.split_once('\n').map(|(_, s)| s.trim()) != Some(body.trim());
        } else {
            self.choice = Some((
                id.into(),
                file.into(),
                format!("#### {location}\n{body}\n\n"),
            ));
        }
    }

    pub(super) fn select(self, path: &str, query: &str, items: &mut Vec<ScoredItem>) {
        if mode().is_none() {
            return;
        }
        let bytes: usize = items
            .iter()
            .filter(|i| i.source_type == SourceType::Document)
            .map(|i| i.rendered_text.len())
            .sum();
        let proposal = self.choice.filter(|(_, file, body)| {
            !self.ambiguous
                && bytes > body.len()
                && items
                    .iter()
                    .filter(|i| i.source_type == SourceType::Document)
                    .all(|i| {
                        i.rendered_text
                            .strip_prefix("#### ")
                            .and_then(|s| s.strip_prefix(file))
                            .is_some_and(|s| s.starts_with([' ', '\n']))
                            && definition(&query.to_lowercase(), &i.rendered_text).is_none()
                    })
        });
        let fingerprint = proposal
            .as_ref()
            .map(|(id, _, body)| (digest(&format!("{id}\n{body}")), None));
        if observe(
            path,
            intent("docs", query),
            fingerprint,
            bytes == 0 || self.ambiguous || proposal.is_some(),
        ) {
            if let Some((id, _, rendered_text)) = proposal {
                items.retain(|i| i.source_type != SourceType::Document);
                items.push(ScoredItem {
                    id,
                    source_type: SourceType::Document,
                    score: 1.01,
                    rendered_text,
                    detail: None,
                });
            }
        }
    }
}

fn definition(query: &str, text: &str) -> Option<String> {
    if query.contains("field")
        && (query.contains("required") || query.contains("mandatory") || query.contains("appear"))
    {
        for (i, block) in text.split("\n\n").enumerate() {
            let Some(name) = block.split('"').nth(1) else {
                continue;
            };
            if name.is_empty()
                || name.len() > 100
                || !query_terms(query).contains(&name.to_lowercase().as_str())
                || !block.contains("field")
            {
                continue;
            }
            for rule in text.split("\n\n").skip(i).take(3) {
                if rule.starts_with("This field MUST")
                    && rule.contains("present")
                    && rule.contains("MUST NOT")
                {
                    return Some(format!("{name}: {rule}"));
                }
                if rule != block && rule.contains('"') {
                    break;
                }
            }
        }
    }
    if query.contains("encoding") && query.contains("type") {
        for p in text.split("\n\n") {
            if p.len() < 460
                && p.contains("MIME")
                && p.contains("MUST")
                && p.contains("encoded")
                && p.split('"')
                    .nth(1)
                    .is_some_and(|name| !name.is_empty() && query.contains(&name.to_lowercase()))
            {
                return Some(p.split_whitespace().collect::<Vec<_>>().join(" "));
            }
        }
    }
    // Direct declarations resolve questions about the members of a type
    // or the behavior of a default callback better than migration examples.
    if query.contains("two") || query.contains("values") || query.contains("variants") {
        for decl in text.split("enum ").skip(1) {
            let Some((name, tail)) = decl.split_once('{') else {
                continue;
            };
            if name.trim().is_empty()
                || name.len() > 80
                || !identifier_words(name)
                    .to_lowercase()
                    .split_whitespace()
                    .all(|w| query.contains(w))
            {
                continue;
            }
            let Some((members, _)) = tail.split_once([';', '}']) else {
                continue;
            };
            if members.len() < 180 && members.matches(',').count() == 1 && !members.contains('{') {
                return Some(format!("enum {name}{{{members}"));
            }
        }
    }
    if query.contains("default") && (query.contains("callback") || query.contains("method")) {
        for decl in text.split("default ").skip(1) {
            let Some((sig, tail)) = decl.split_once('{') else {
                continue;
            };
            let name = sig.split('(').next()?.split_whitespace().last()?;
            let words = identifier_words(name).to_lowercase();
            if sig.len() > 160
                || words
                    .split_whitespace()
                    .filter(|w| w.len() > 2 && query.contains(w))
                    .count()
                    < 2
            {
                continue;
            }
            let body = tail.split_once('}')?.0;
            if body.len() < 160 && body.contains('(') && !body.contains('{') {
                return Some(format!("default {sig}{{{body}}}"));
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn repeated_budget_does_not_ratchet_or_leak_across_scopes() {
        let mut h = History::default();
        assert_eq!(h.ceiling("a".into(), 700, 1), 700);
        assert_eq!(h.ceiling("a".into(), 400, 2), 700);
        assert_eq!(h.ceiling("a".into(), 900, 3), 700);
        assert_eq!(h.ceiling("b".into(), 900, 3), 900);
        assert_eq!(h.ceiling("a".into(), 800, TTL + 1), 800);
    }

    #[test]
    fn route_needs_recent_matching_confirmation_and_rejects_replays() {
        let mut h = History::default();
        h.stage("first".to_owned(), "hash".to_owned(), "docs", false, 1);
        assert!(h.best_route("first", 2).is_none());
        assert!(!h.confirm("other", "hash", false, true, 2));
        assert!(!h.confirm("first", "other", false, true, 2));
        assert!(!h.confirm("first", "hash", true, true, 2));
        assert!(h.confirm("first", "hash", false, true, 2));
        assert!(!h.confirm("first", "hash", false, true, 2));
        assert_eq!(h.best_route("first", 3), Some(("docs", "hash")));
        assert!(h.best_route("first", 3 + TTL).is_none());
        h.stage("first".to_owned(), "hash".to_owned(), "docs", true, 4);
        assert!(h.confirm("first", "hash", true, false, 5));
        assert!(h.best_route("first", 6).is_none());
        h.stage("first".to_owned(), "hash".to_owned(), "docs", false, 7);
        assert!(!h.confirm("first", "hash", false, true, 2000));
    }

    #[test]
    fn requires_a_fresh_inspection_and_revokes_stale_evidence() {
        let mut h = History::default();
        let candidate = || Some(("v1".into(), Some("id".into())));
        assert!(!h.decide("q".into(), candidate(), true, 1));
        h.inspect("wrong", 2);
        assert!(!h.decide("q".into(), candidate(), true, 3));
        h.inspect("id", 4);
        assert!(h.decide("q".into(), candidate(), true, 5));
        assert!(!h.decide("q".into(), Some(("v2".into(), Some("id".into()))), true, 6));
        assert_eq!(h.revoked, 1);
        assert!(!h.decide("q".into(), None, true, 7));
        assert_eq!(h.revoked, 2);
    }
    #[test]
    fn shadow_restart_scope_and_expiry() {
        let root = tempfile::tempdir().unwrap();
        let run = |name: &str, ts| {
            update(&root.path().join(name), |h| {
                h.decide(
                    intent("docs", "what is mode"),
                    Some((digest("source"), None)),
                    true,
                    ts,
                )
            })
        };
        assert_eq!(run("a", 1), Some(false));
        assert_eq!(run("a", 2), Some(true));
        assert_eq!(run("b", 2), Some(false));
        assert_eq!(run("a", TTL + 3), Some(false));
        let file = root.path().join("a/state.json");
        let text = fs::read_to_string(&file).unwrap();
        assert!(!text.contains("what is mode") && !text.contains("source"));
        fs::write(file, "bad").unwrap();
        assert_eq!(run("a", 4), None);
    }
    #[test]
    fn test_helper_cannot_displace_production_code() {
        assert!(!implementation("#### test-helpers/context.js::request\nKind: Method | Lines: 19-19\n```\nmodule.exports.request = helper;\n```"));
    }

    #[test]
    fn benchmark_handler_cannot_displace_production_code() {
        assert!(!implementation("#### benchmarks/run/once.js::handle\nKind: Function | Lines: 14-16\n```\nfunction handle() {}\n```"));
    }

    #[test]
    fn markdown_and_empty_bodies_are_not_implementations() {
        assert!(!implementation(
            "#### readme.md::limit\nKind: Section | Lines: 1-2\n```\n## limit\n```"
        ));
        assert!(!implementation(
            "#### f.py::run\nKind: Function | Lines: 1-2\n"
        ));
        assert!(implementation(
            "#### f.py::run\nKind: Function | Lines: 1-2\n```\ndef run(): pass\n```"
        ));
    }
    #[test]
    fn qualified_followup_requires_full_owner() {
        let id = "src/pkg/worker.py::Client::send";
        assert!(exact_python_owner("pkg.worker.Client.send", id));
        for q in [
            "send",
            "Client.send",
            "other.worker.Client.send",
            "pkg.worker.send",
        ] {
            assert!(!exact_python_owner(q, id));
        }
        assert!(!exact_python_owner(
            "pkg.worker.send",
            "pkg/worker.js::send"
        ));
    }

    #[test]
    fn exact_ties_require_fresh_matching_inspections() {
        let mut h = History::default();
        let rank = |h: &mut History, evidence: &str, ts| {
            h.tied(
                "name".into(),
                evidence.into(),
                vec!["a".into(), "b".into(), "c".into()],
                ts,
            )
        };
        assert_eq!(rank(&mut h, "files", 1), None);
        h.inspect("absent", 2);
        assert_eq!(rank(&mut h, "files", 3), None);
        h.inspect("c", 4);
        assert_eq!(rank(&mut h, "files", 5), Some(2));
        h.inspect("a", 6);
        assert_eq!(rank(&mut h, "files", 7), None);
        h.inspect("b", 8);
        assert_eq!(rank(&mut h, "changed", 9), None);
        h.inspect("b", 200);
        assert_eq!(rank(&mut h, "changed", 201), None);
    }

    #[test]
    fn an_inspection_can_transfer_and_rollback() {
        let mut h = History::default();
        let offer = || Some(("same pair".to_owned(), Some("fn".to_owned())));
        assert!(!h.decide("initial".into(), offer(), true, 1));
        h.inspect("fn", 2);
        assert!(h.decide("paraphrase".into(), offer(), true, 3));
        h.inspect("other", 4);
        assert!(!h.decide("initial".into(), offer(), true, 5));
        assert_eq!(h.revoked, 1);
    }
    #[test]
    fn alternatives_require_matching_source() {
        let doc = "enum ReadMode { OPEN, CLOSED; }";
        assert!(definition("which two read modes exist", doc)
            .unwrap()
            .contains("CLOSED"));
        assert!(definition("which two write modes exist", doc).is_none());
        assert!(definition("which two read modes exist", "enum ReadMode { A, B, C }").is_none());
        let mut c = Challenger::default();
        for f in ["a", "b"] {
            c.consider("which two read modes exist", doc, "id", f, f);
        }
        assert!(c.ambiguous);
    }
}
