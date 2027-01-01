mod documents;
mod evidence;
pub(crate) mod learning;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use anyhow::{Context, Result};
use serde_json::Value;

use infigraph_core::embed;
use infigraph_core::graph::{GraphBackend, SessionStore};

use super::helpers::open_prism_read_only;

#[derive(Clone)]
struct ScoredItem {
    id: String,
    source_type: SourceType,
    score: f32,
    rendered_text: String,
    detail: Option<CodeDetail>,
}

#[derive(Clone)]
struct CodeDetail {
    body: std::ops::Range<usize>,
    linked: bool,
    doc_bytes: usize,
    start_line: usize,
    follow_up: Option<evidence::Target>,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum SourceType {
    Code = 0,
    Skeleton = 1,
    Session = 2,
    Document = 3,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Depth {
    L1,
    L2,
    L3,
}

fn select_depth(query: &str, has_anchor: bool) -> Depth {
    let q = query.to_lowercase();
    let l3_keywords = [
        "refactor",
        "architecture",
        "design",
        "impact",
        "migrate",
        "migration",
        "restructure",
        "rewrite",
        "overview",
        "all ",
        "entire",
        "whole",
    ];
    let l2_keywords = [
        "caller",
        "callee",
        "uses",
        "used by",
        "related",
        "depends",
        "dependency",
        "calls",
        "called by",
        "how is",
        "how does",
        "where is",
        "who calls",
    ];

    for kw in &l3_keywords {
        if q.contains(kw) {
            return Depth::L3;
        }
    }
    for kw in &l2_keywords {
        if q.contains(kw) {
            return Depth::L2;
        }
    }
    if has_anchor {
        Depth::L1
    } else {
        Depth::L2
    }
}

pub fn tool_memory_context(args: &Value) -> Result<String> {
    let start = std::time::Instant::now();
    let path = args
        .get("path")
        .and_then(|p| p.as_str())
        .context("missing 'path'")?;
    let query = args
        .get("query")
        .and_then(|q| q.as_str())
        .context("missing 'query'")?;
    let anchor_file = args.get("file").and_then(|f| f.as_str());
    let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(10) as usize;
    let token_budget = args
        .get("token_budget")
        .map(|value| {
            value
                .as_u64()
                .filter(|&n| n > 0)
                .context("token_budget must be a positive integer")
        })
        .transpose()?;
    let sources_str = args
        .get("sources")
        .and_then(|s| s.as_str())
        .filter(|s| *s != "auto")
        .or_else(|| crate::routing::document_sources(args))
        .unwrap_or("code,sessions,skeleton");
    let want_code = sources_str.contains("code");
    let want_docs = sources_str.split(',').any(|s| s.trim() == "docs");
    let want_sessions = sources_str.contains("sessions");
    let want_skeleton = sources_str.contains("skeleton");

    let depth = match args.get("depth").and_then(|d| d.as_str()) {
        Some("L1" | "l1") => Depth::L1,
        Some("L2" | "l2") => Depth::L2,
        Some("L3" | "l3") => Depth::L3,
        _ => select_depth(query, anchor_file.is_some()),
    };

    let mut items: Vec<ScoredItem> = Vec::new();
    let mut always_include: Vec<ScoredItem> = Vec::new();

    if want_code {
        items.extend(gather_code(args, query, anchor_file, limit, depth)?);
    }

    let mut doc_expanded = false;
    let mut challenger = learning::Challenger::default();
    if want_docs {
        // A single named comparison needs the implementation, not other symbols
        // that happen to share words with the document question.
        let mut names = query.split_whitespace().filter_map(|w| w.rsplit_once("::"));
        if let (Some((_, name)), None) = (names.next(), names.next()) {
            let name = name.trim_end_matches(|c: char| !c.is_alphanumeric() && c != '_');
            let matches =
                |item: &ScoredItem| item.id.rsplit_once("::").is_some_and(|(_, n)| n == name);
            if items.iter().filter(|item| matches(item)).count() == 1 {
                items.retain(matches);
            }
        }
        let (documents, expanded) =
            documents::gather(args, path, query, limit, &mut items, &mut challenger)?;
        doc_expanded = expanded;
        items.extend(documents);
    }

    let session_store = want_sessions
        .then(|| SessionStore::open(std::path::Path::new(path)))
        .transpose()?;
    if let Some(store) = &session_store {
        let (session_items, constraint_items) =
            gather_sessions(store, query, sources_str == "sessions")?;
        items.extend(session_items);
        always_include.extend(constraint_items);
    }

    let skeleton_item = match anchor_file {
        Some(f) if want_skeleton => gather_skeleton(args, f)?,
        _ => None,
    };

    if let Some(f) = anchor_file {
        if want_code {
            apply_anchor_boost(&mut items, args, f)?;
        }
    }

    // Apply cluster boost from prior co-occurrence data
    if want_code {
        apply_cluster_boost(&mut items, path);
    }

    let constraint_count = always_include.len();
    let mut ranked = rank_and_assemble(
        items,
        skeleton_item,
        always_include,
        query,
        limit,
        token_budget,
    )?;

    // A caller-supplied ceiling already selected whole snippets. Avoid budgeting twice.
    if token_budget.is_none() {
        adapt_code_budget(&mut ranked, depth, query);
    }

    let followed = anchor_file.is_none()
        && want_code
        && !want_docs
        && if token_budget.is_some() || sources_str != "code" {
            evidence::replace_dependency(&mut ranked)
        } else {
            evidence::verify_sections(path, query, &mut ranked)
                || evidence::conditional_excerpt(query, &mut ranked)
                || evidence::collection_limit(query, &mut ranked)
                || evidence::complete(&mut ranked)
        };

    if want_docs {
        challenger.select(path, query, &mut ranked);
    } else if want_code && anchor_file.is_none() {
        learning::code(path, query, &mut ranked);
    }

    let depth_str = match depth {
        Depth::L1 => "L1",
        Depth::L2 => "L2",
        Depth::L3 => "L3",
    };
    if token_budget.is_none()
        && anchor_file.is_none()
        && matches!(sources_str, "code" | "docs" | "code,docs")
    {
        learning::cap_repeat(path, query, sources_str, limit, depth_str, &mut ranked)?;
    }

    if let Some(store) = session_store {
        for item in &ranked[constraint_count..] {
            if item.source_type == SourceType::Session && !item.id.starts_with("consolidated_") {
                let _ = store.touch_session(&item.id);
            }
        }
    }

    // Record co-occurrence for symbol clustering (Phase 5)
    let code_ids: Vec<String> = ranked
        .iter()
        .filter(|i| i.source_type == SourceType::Code)
        .map(|i| i.id.clone())
        .collect();
    let code_count = code_ids.len();
    record_cooccurrence(path, &code_ids);

    let output = render_output(query, &ranked)?;

    // Instrumentation: append usage log
    let session_count = ranked
        .iter()
        .filter(|i| i.source_type == SourceType::Session)
        .count();
    let elapsed_ms = start.elapsed().as_millis();
    let tokens = output.len().div_ceil(4);
    let log_path = PathBuf::from(path)
        .join(".infigraph")
        .join("memory_context_log.jsonl");
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
    {
        use std::io::Write;
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let _ = writeln!(
            f,
            r#"{{"ts":{},"query":"{}","depth":"{}","code":{},"sessions":{},"tokens":{},"ms":{},"follow_up":{},"doc_expanded":{}}}"#,
            ts,
            query.replace('"', "'"),
            depth_str,
            code_count,
            session_count,
            tokens,
            elapsed_ms,
            followed,
            doc_expanded
        );
    }

    Ok(output)
}

fn gather_code(
    args: &Value,
    query: &str,
    anchor_file: Option<&str>,
    limit: usize,
    mut depth: Depth,
) -> Result<Vec<ScoredItem>> {
    let prism = open_prism_read_only(args)?;
    let path = args.get("path").and_then(|p| p.as_str()).unwrap_or(".");
    let backend = prism
        .backend()
        .context("not indexed — run index_project first")?;

    // L1 requires anchor file; escalate to L2 if missing
    if depth == Depth::L1 && anchor_file.is_none() {
        depth = Depth::L2;
    }

    // --- L1: anchor file symbols + recent edits + active session ---
    if depth == Depth::L1 {
        let anchor = anchor_file.unwrap();
        let mut items = gather_file_symbols(backend, &prism, anchor, 0.8)?;
        let seen_ids: HashSet<String> = items.iter().map(|i| i.id.clone()).collect();

        // Recent edits: git diff --name-only for modified files in same dir
        if let Ok(output) = std::process::Command::new("git")
            .args(["diff", "--name-only", "HEAD"])
            .current_dir(prism.root())
            .output()
        {
            if output.status.success() {
                let diff_files = String::from_utf8_lossy(&output.stdout);
                for diff_file in diff_files.lines().take(3) {
                    let diff_file = diff_file.trim();
                    if diff_file == anchor || diff_file.is_empty() {
                        continue;
                    }
                    for sym in backend.symbols_in_file(diff_file).unwrap_or_default() {
                        if !seen_ids.contains(&sym.id) {
                            items.push(ScoredItem {
                                id: sym.id,
                                source_type: SourceType::Code,
                                score: 0.6,
                                detail: None,
                                rendered_text: format!(
                                    "#### {}::{} (recent edit)\nKind: {} | Lines: {}-{}\n\n",
                                    diff_file, sym.name, sym.kind, sym.start_line, sym.end_line
                                ),
                            });
                        }
                    }
                }
            }
        }

        // Auto-escalate: L1 < 3 results → L2
        if items.len() < 3 {
            depth = Depth::L2;
        } else {
            return Ok(items);
        }
    }

    let hybrid = || {
        gather_l3_hybrid(
            query,
            backend,
            &prism,
            path,
            limit,
            args.get("token_budget").is_none(),
        )
    };
    // --- L2: anchor symbols + callers/callees + file deps ---
    if depth == Depth::L2 {
        let mut items = Vec::new();
        let mut seen_ids: HashSet<String> = HashSet::new();

        if let Some(anchor) = anchor_file {
            let anchor_items = gather_file_symbols(backend, &prism, anchor, 0.8)?;
            for item in &anchor_items {
                seen_ids.insert(item.id.clone());
            }

            // Collect related symbol IDs via callers/callees
            let mut related_ids: HashSet<String> = HashSet::new();
            for item in &anchor_items {
                for caller in backend.callers_of(&item.id).unwrap_or_default() {
                    if !seen_ids.contains(&caller) {
                        related_ids.insert(caller);
                    }
                }
                for callee in backend.callees_of(&item.id).unwrap_or_default() {
                    if !seen_ids.contains(&callee) {
                        related_ids.insert(callee);
                    }
                }
            }

            // Collect related files via file deps
            if let Ok(deps) = backend.get_file_deps(anchor) {
                for imp_file in deps.imports.iter().chain(deps.imported_by.iter()) {
                    let file_syms = backend.symbols_in_file(imp_file).unwrap_or_default();
                    for sym in &file_syms {
                        if !seen_ids.contains(&sym.id) {
                            related_ids.insert(sym.id.clone());
                        }
                    }
                }
            }

            items.extend(anchor_items);

            // Render related symbols
            let related_rendered = render_symbol_ids(backend, &prism, &related_ids, 0.5)?;
            items.extend(related_rendered);
        } else {
            items = hybrid()?;
        }

        // Auto-escalate: L2 < 5 results → L3
        if items.len() < 5 && anchor_file.is_some() {
            let l3_items = hybrid()?;
            let existing_ids: HashSet<String> = items.iter().map(|i| i.id.clone()).collect();
            for item in l3_items {
                if !existing_ids.contains(&item.id) {
                    items.push(item);
                }
            }
        }

        return Ok(items);
    }

    // --- L3: full hybrid search (current behavior) ---
    hybrid()
}

fn gather_file_symbols(
    backend: &dyn GraphBackend,
    prism: &infigraph_core::Infigraph,
    file: &str,
    base_score: f32,
) -> Result<Vec<ScoredItem>> {
    let file_symbols = backend.symbols_in_file(file).unwrap_or_default();
    // An anchor may be repo-relative or a fully qualified search hit.
    let qualified;
    let file = if let Some(repo) = backend.repo_filter() {
        qualified = format!("{repo}/{file}");
        let key = if file.starts_with(&format!("{repo}/")) {
            file
        } else {
            &qualified
        };
        let Some(relative) = super::helpers::checkout_file(Some(repo), key) else {
            return Ok(Vec::new());
        };
        relative
    } else {
        file
    };
    let mut items = Vec::new();

    for sym in file_symbols {
        let start_line = sym.start_line;
        let end_line = sym.end_line;
        let mut text = format!(
            "#### {}::{} (anchor file)\nKind: {} | Lines: {}-{}\n",
            file, sym.name, sym.kind, start_line, end_line
        );

        let file_path = if std::path::Path::new(file).is_absolute() {
            std::path::PathBuf::from(file)
        } else {
            prism.root().join(file)
        };
        if let Ok(source) = std::fs::read_to_string(&file_path) {
            let lines: Vec<&str> = source.lines().collect();
            let start = (start_line as usize).saturating_sub(1);
            let end = (end_line as usize).min(lines.len());
            if start < end {
                text.push_str("```\n");
                for (i, line) in lines[start..end].iter().enumerate() {
                    text.push_str(&format!("{:4}  {}\n", start + i + 1, line));
                }
                text.push_str("```\n");
            }
        }
        text.push('\n');

        items.push(ScoredItem {
            id: sym.id,
            source_type: SourceType::Code,
            score: base_score,
            detail: None,
            rendered_text: text,
        });
    }

    Ok(items)
}

fn render_symbol_ids(
    backend: &dyn GraphBackend,
    prism: &infigraph_core::Infigraph,
    ids: &HashSet<String>,
    base_score: f32,
) -> Result<Vec<ScoredItem>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }

    let id_list: Vec<&str> = ids.iter().map(|s| s.as_str()).collect();
    let mut items = Vec::new();

    for id in &id_list {
        let mut detail = match backend.find_symbol_by_id(id) {
            Ok(Some(d)) => d,
            _ => continue,
        };
        let Some(file) = super::helpers::checkout_file(backend.repo_filter(), &detail.file) else {
            continue;
        };
        detail.file = file.to_owned();

        let mut text = format!(
            "#### {}::{} (related, score: {:.3})\nKind: {} | Lines: {}-{}\n",
            detail.file, detail.name, base_score, detail.kind, detail.start_line, detail.end_line
        );

        let body_start = text.len();
        let file_path = if std::path::Path::new(&detail.file).is_absolute() {
            std::path::PathBuf::from(&detail.file)
        } else {
            prism.root().join(&detail.file)
        };
        if let Ok(source) = std::fs::read_to_string(&file_path) {
            let lines: Vec<&str> = source.lines().collect();
            let start = (detail.start_line as usize).saturating_sub(1);
            let end = (detail.end_line as usize).min(lines.len());
            if start < end {
                text.push_str("```\n");
                for (i, line) in lines[start..end].iter().enumerate() {
                    text.push_str(&format!("{:4}  {}\n", start + i + 1, line));
                }
                text.push_str("```\n");
            }
        }
        let body = body_start..text.len();
        text.push('\n');

        items.push(ScoredItem {
            id: id.to_string(),
            source_type: SourceType::Code,
            score: base_score,
            detail: Some(CodeDetail {
                body,
                linked: false,
                doc_bytes: 0,
                start_line: detail.start_line as usize,
                follow_up: None,
            }),
            rendered_text: text,
        });
    }

    Ok(items)
}

fn identifier_words(name: &str) -> String {
    let mut words = String::new();
    let mut prev_lower = false;
    for c in name.chars() {
        if prev_lower && c.is_uppercase() {
            words.push(' ');
        }
        words.push(if c == '_' { ' ' } else { c });
        prev_lower = c.is_lowercase() || c.is_numeric();
    }
    words
}

fn query_terms(lower: &str) -> Vec<&str> {
    lower
        .split(|c: char| !c.is_alphanumeric() && c != '_')
        .filter(|word| {
            word.len() > 1
                && ![
                    "how", "does", "what", "from", "the", "and", "are", "with", "about", "were",
                    "work", "in", "to", "of", "is",
                ]
                .contains(word)
        })
        .collect()
}

// Very high fan-in or fan-out gives little evidence for a particular neighbor.
fn local_edges<'a>(
    callers: &'a [String],
    callees: &'a [String],
) -> impl Iterator<Item = &'a String> {
    [callers, callees]
        .into_iter()
        .filter(|v| v.len() <= 16)
        .flatten()
}

fn missing_terms<'a, 'b>(
    terms: &[&'a str],
    names: impl IntoIterator<Item = &'b str>,
) -> Vec<&'a str> {
    let mut missing: Vec<_> = terms
        .iter()
        .copied()
        .filter(|t| {
            t.len() >= 4 && !matches!(*t, "where" | "which" | "when" | "this" | "called" | "calls")
        })
        .collect();
    for name in names {
        let words = identifier_words(name).to_lowercase();
        missing.retain(|t| {
            !name.eq_ignore_ascii_case(t)
                && !words
                    .split_whitespace()
                    .any(|word| word == *t || (word.len() >= 4 && t.starts_with(word)))
        });
    }
    missing
}

fn python_module(file: &str, module: &str) -> bool {
    let Some(path) = file.strip_suffix(".py") else {
        return false;
    };
    let path = path.strip_suffix("/__init__").unwrap_or(path);
    path.strip_suffix(&module.replace('.', "/"))
        .is_some_and(|prefix| prefix.is_empty() || prefix.ends_with('/'))
}

fn qualified_method<'a>(query: &str, rows: &'a [Vec<String>]) -> Option<&'a str> {
    let mut words = query.split_whitespace();
    let import = match (words.next(), words.next(), words.next(), words.next()) {
        (Some("from"), Some(module), Some("import"), Some(name)) if !name.ends_with(',') => {
            Some((module, name))
        }
        _ => None,
    };
    let mut names = query
        .split(|c: char| !c.is_alphanumeric() && !matches!(c, '_' | '.'))
        .filter_map(|word| word.trim_matches('.').rsplit_once('.'));
    let (prefix, name) = import.or_else(|| names.next())?;
    if import.is_none() && names.next().is_some() {
        return None;
    }
    let mut symbols = rows.iter().filter(|r| {
        r[1] == name
            && matches!(r[2].as_str(), "Function" | "Class" | "Variable")
            && python_module(&r[3], prefix)
            && !evidence::auxiliary(&r[3])
    });
    if let Some(symbol) = symbols.next() {
        return symbols.next().is_none().then_some(symbol[0].as_str());
    }

    // Match a method only inside the named class in the requested module.
    let (module, owner) = prefix.rsplit_once('.').unwrap_or(("", prefix));
    if !owner.starts_with(char::is_uppercase) || import.is_some() {
        return None;
    }
    let mut classes = rows.iter().filter(|r| {
        r[2] == "Class"
            && r[1] == owner
            && !evidence::auxiliary(&r[3])
            && (module.is_empty() || python_module(&r[3], module))
    });
    let class = classes.next()?;
    if classes.next().is_some() {
        return None;
    }
    let start = class[5].parse::<usize>().ok()?;
    let end = class[6].parse::<usize>().ok()?;
    let mut methods = rows.iter().filter(|r| {
        r[1] == name
            && r[2] == "Method"
            && r[3] == class[3]
            && r[5].parse::<usize>().is_ok_and(|n| n > start)
            && r[6].parse::<usize>().is_ok_and(|n| n <= end)
    });
    let method = methods.next()?;
    methods.next().is_none().then_some(method[0].as_str())
}

fn commonjs_function(line: &str) -> Option<&str> {
    let (lhs, rhs) = line.split_once('=')?;
    if lhs.trim() != "module.exports" {
        return None;
    }
    let rhs = rhs.trim_start();
    let function = rhs.strip_prefix("async ").unwrap_or(rhs);
    let name = function
        .strip_prefix("function ")?
        .split_once('(')?
        .0
        .trim();
    (!name.is_empty()
        && name
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '_' | '$')))
    .then_some(name)
}

// Some Python indexes store a decorator as documentation and start at
// the def line. Include it as code only when the checkout confirms it.
fn python_decorator(lines: &[&str], line: usize, name: &str, doc: &str) -> bool {
    if line < 2
        || line > lines.len()
        || doc.len() > 512
        || !doc.starts_with('@')
        || doc.contains("```")
    {
        return false;
    }
    let def = lines[line - 1];
    if lines[line - 2] != doc
        || def
            .strip_prefix("async ")
            .unwrap_or(def)
            .strip_prefix("def ")
            .and_then(|s| s.split_once('('))
            .is_none_or(|(n, _)| n.trim() != name)
    {
        return false;
    }
    // Avoid representing part of a stack as the complete decoration.
    // Include blank lines and comments in the look-back.
    let prefix = &lines[..line - 2];
    for prev in prefix.iter().rev().take(32) {
        let prev = prev.split('#').next().unwrap_or_default().trim();
        if !prev.is_empty() {
            return !prev.starts_with('@') && !prev.ends_with([')', ']', '}']);
        }
    }
    prefix.len() <= 32
}

fn gather_l3_hybrid(
    query: &str,
    backend: &dyn GraphBackend,
    prism: &infigraph_core::Infigraph,
    path: &str,
    limit: usize,
    progressive: bool,
) -> Result<Vec<ScoredItem>> {
    // Keep graph IDs for edge lookups, but rank and read checkout-relative files.
    let mut rows = backend.get_symbols_for_search()?;
    if let Some(repo) = backend.repo_filter() {
        rows.retain_mut(|row| {
            let Some(file) = super::helpers::checkout_file(Some(repo), &row[3]) else {
                return false;
            };
            row[3] = file.to_owned();
            true
        });
    }

    if rows.is_empty() {
        return Ok(Vec::new());
    }

    // CommonJS assignment nodes are indexed under "exports". Preserve the graph ID.
    let symbol = query.trim();
    if !symbol.is_empty()
        && symbol
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '_' | '$'))
        && !rows.iter().any(|row| row[1] == symbol)
    {
        for row in rows
            .iter_mut()
            .filter(|r| r[1] == "exports" && r[3].ends_with(".js"))
            .take(64)
        {
            let file = prism.root().join(&row[3]);
            if !file
                .canonicalize()
                .is_ok_and(|p| p.starts_with(prism.root()))
                || !file
                    .metadata()
                    .is_ok_and(|m| m.is_file() && m.len() <= 1_048_576)
            {
                continue;
            }
            if let (Ok(source), Ok(line)) = (std::fs::read_to_string(file), row[5].parse::<usize>())
            {
                if source
                    .lines()
                    .nth(line.saturating_sub(1))
                    .and_then(commonjs_function)
                    == Some(symbol)
                {
                    row[1] = symbol.to_owned();
                }
            }
        }
    }

    let docs: Vec<(String, String)> = rows
        .iter()
        .map(|row| {
            let id = row[0].clone();
            let text = if row.get(4).is_some_and(|s| !s.is_empty()) {
                format!("{} {}: {}", row[2], row[1], row[4])
            } else {
                format!("{} {}", row[2], row[1])
            };
            (id, text)
        })
        .collect();

    // Keep the original embedding text, but let keyword queries match identifier parts and modules.
    let bm25_index = infigraph_core::search::BM25Index::build(
        docs.iter()
            .zip(&rows)
            .map(|((id, text), row)| {
                let words = identifier_words(&row[1]);
                (
                    id.clone(),
                    format!("{text} {words} {}", row[3].replace('_', " ")),
                )
            })
            .collect(),
    );
    let embedder = embed::best_embedder();
    let emb_path = PathBuf::from(path)
        .join(".infigraph")
        .join("embeddings.bin");
    let symbol_embeddings: Vec<(String, Vec<f32>)> = if emb_path.exists() {
        let all: HashMap<String, Vec<f32>> = embed::load_embeddings_cached(&emb_path)?
            .into_iter()
            .collect();
        docs.iter()
            .filter_map(|(id, text)| {
                all.get(id)
                    .cloned()
                    .or_else(|| embedder.embed(text).ok())
                    .map(|emb| (id.clone(), emb))
            })
            .collect()
    } else {
        docs.iter()
            .map(|(id, text)| (id.clone(), embedder.embed(text).unwrap_or_default()))
            .collect()
    };

    let oversample = limit.saturating_mul(4);
    let lower = query.trim().to_lowercase();
    let terms = query_terms(&lower);
    let tg_dir = PathBuf::from(path).join(".infigraph");
    let hnsw_path = tg_dir.join("hnsw_index.usearch");
    let mut raw = infigraph_core::search::compute_raw_scores(
        query,
        &bm25_index,
        embedder.as_ref(),
        &symbol_embeddings,
        oversample,
        Some(&hnsw_path),
        Some(&emb_path),
    )?;

    // A module overview should include its implementation even when headings dominate search.
    let overview = terms
        .iter()
        .any(|w| matches!(*w, "module" | "architecture" | "overview"));
    let phrases: HashSet<_> = terms.windows(2).map(|pair| pair.concat()).collect();
    for row in &rows {
        let name = row[1].to_lowercase();
        let module = row[3].rsplit('/').nth(1).unwrap_or_default();
        if name == lower
            || phrases.contains(&name)
            || (name.len() > 4 && terms.contains(&name.as_str()))
            || (overview && module.len() > 2 && terms.contains(&module) && row[2] != "Variable")
        {
            raw.bm25.insert(row[0].clone(), 1.0);
        }
    }
    let wants_tests = terms.iter().any(|t| {
        matches!(*t, "tests" | "testing")
            || (*t == "test" && !(progressive && lower.contains("test environment")))
    });
    let wants_docs = terms
        .iter()
        .any(|t| matches!(*t, "docs" | "documentation" | "guide" | "readme"));
    let recover = progressive
        && terms.len() >= 2
        && !wants_tests
        && !wants_docs
        && !overview
        && !terms
            .iter()
            .any(|t| matches!(*t, "example" | "examples" | "fixtures" | "benchmarks"));
    let evidence = if recover {
        evidence::recover(prism.root(), &rows, &terms, &raw.bm25)
    } else {
        HashMap::new()
    };
    let qualified = qualified_method(query, &rows);
    if let Some(id) = qualified {
        raw.bm25.insert(id.to_owned(), 1.0);
    }
    for id in evidence.keys() {
        raw.bm25.entry((*id).to_owned()).or_default();
    }
    let keyword_results = infigraph_core::search::combine_scores(&raw, 0.3, usize::MAX);
    let semantic_results = infigraph_core::search::combine_scores(&raw, 0.85, usize::MAX);

    let mut merged: HashMap<String, infigraph_core::search::SearchResult> = HashMap::new();
    for r in keyword_results.into_iter().chain(semantic_results) {
        merged
            .entry(r.symbol_id.clone())
            .and_modify(|existing| {
                if r.score > existing.score {
                    *existing = r.clone();
                }
            })
            .or_insert(r);
    }

    let mut results: Vec<infigraph_core::search::SearchResult> = merged.into_values().collect();
    let row_map: HashMap<&str, &Vec<String>> =
        rows.iter().map(|row| (row[0].as_str(), row)).collect();
    for result in &mut results {
        let row = row_map[result.symbol_id.as_str()];
        let name = &row[1];
        let file = &row[3];
        if qualified == Some(result.symbol_id.as_str()) || name.eq_ignore_ascii_case(query.trim()) {
            result.score = 1.0;
            continue;
        }
        let words = identifier_words(name).to_lowercase();
        let parts: HashSet<_> = words.split_whitespace().collect();
        let matches = parts
            .iter()
            .filter(|&&part| {
                terms
                    .iter()
                    .any(|term| *term == part || (part.len() >= 4 && term.starts_with(part)))
            })
            .count();
        if matches >= 2
            && matches * 2 >= parts.len()
            && matches!(row[2].as_str(), "Function" | "Method" | "Class")
        {
            // Prefer specific names over longer identifiers with unrelated qualifiers.
            let precision = matches as f32 / parts.len() as f32;
            let recall = matches as f32 / terms.len() as f32;
            result.score = 0.94 + 0.03 * recall + 0.015 * precision + 0.015 * result.score;
        } else if phrases.contains(&name.to_lowercase())
            || (name.len() > 4 && terms.contains(&words.as_str()))
        {
            result.score = result.score.max(0.94);
        } else if overview
            && matches > 0
            && file.rsplit('/').nth(1).is_some_and(|m| terms.contains(&m))
        {
            result.score = (result.score + 0.25).min(0.99);
        }
        if let Some(floor) = evidence.get(result.symbol_id.as_str()) {
            result.score = result.score.max(*floor);
        }
        if recover
            && (evidence::auxiliary(file)
                || row[5] == "0"
                || (row[5] == row[6] && row[4].starts_with("```")))
        {
            result.score *= 0.4;
        } else if !wants_tests
            && (row[2] == "Test"
                || name.starts_with("test_")
                || file.starts_with("tests/")
                || file.contains("/tests/"))
        {
            result.score *= 0.55;
        } else if !wants_docs && file.ends_with(".md") && !terms.contains(&words.as_str()) {
            result.score *= 0.78;
        }
    }
    let neighbors = |id: &str| {
        (
            backend.callers_of(id).unwrap_or_default(),
            backend.callees_of(id).unwrap_or_default(),
        )
    };
    let mut links = HashMap::new();
    results.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| a.symbol_id.cmp(&b.symbol_id))
    });
    let mut expanded = HashMap::new();
    let eligible = |id: &str| {
        row_map.get(id).is_some_and(|row| {
            matches!(row[2].as_str(), "Function" | "Method" | "Class")
                && (!recover || !evidence::auxiliary(&row[3]))
                && (wants_tests || !(row[1].starts_with("test_") || row[3].contains("tests/")))
        })
    };
    for seed in results.iter().take(limit.min(3)) {
        let (callers, callees) = neighbors(&seed.symbol_id);
        for id in local_edges(&callers, &callees).filter(|id| eligible(id)) {
            expanded
                .entry(id.clone())
                .or_insert((seed.score * 0.75, true));
        }
        links.insert(seed.symbol_id.clone(), (callers, callees));
    }

    // Only spend a second hop on concepts absent from the seeds and direct neighbors.
    if progressive && limit > 1 && !results.is_empty() && results[0].score < 1.0 {
        let mut missing = missing_terms(
            &terms,
            links
                .keys()
                .chain(expanded.keys())
                .map(|id| row_map[id.as_str()][1].as_str()),
        );
        let mut frontier: Vec<_> = expanded
            .keys()
            .filter(|id| !links.contains_key(*id))
            .cloned()
            .collect();
        frontier.sort_by(|a, b| {
            expanded[b]
                .0
                .total_cmp(&expanded[a].0)
                .then_with(|| a.cmp(b))
        });
        for id in frontier.into_iter().take(3) {
            if missing.is_empty() {
                break;
            }
            let (callers, callees) = neighbors(&id);
            let mut candidates: Vec<_> = local_edges(&callers, &callees)
                .filter(|next| eligible(next))
                .collect();
            candidates.sort_unstable();
            for next in candidates {
                if links.contains_key(next) || *next == id {
                    continue;
                }
                let name = &row_map[next.as_str()][1];
                let left = missing_terms(&missing, [name.as_str()]);
                if left.len() < missing.len() {
                    expanded.insert(next.clone(), (results[0].score * 0.9, true));
                    missing = left;
                }
            }
            links.insert(id, (callers, callees));
        }
    }

    for r in results {
        let (score, _) = expanded.entry(r.symbol_id).or_insert((r.score, false));
        *score = score.max(r.score);
    }
    let mut results: Vec<_> = expanded.into_iter().collect();
    results.sort_by(|(id_a, (a, _)), (id_b, (b, _))| b.total_cmp(a).then_with(|| id_a.cmp(id_b)));
    // Leave alternatives for diversity reranking and whole-snippet budget selection.
    results.truncate(limit.saturating_mul(2));

    if let Some(id) = qualified {
        if results.iter().any(|(candidate, _)| candidate == id) {
            // Neighboring seeds may refer to unrelated classes with the same method.
            let incoming = terms
                .iter()
                .any(|w| matches!(*w, "caller" | "callers" | "calls" | "uses"));
            results.retain(|(candidate, _)| {
                candidate == id
                    || links.get(id).is_some_and(|(callers, callees)| {
                        callees.contains(candidate) || (incoming && callers.contains(candidate))
                    })
            });
        }
    }

    if results
        .iter()
        .any(|(id, _)| row_map[id.as_str()][1] == symbol)
    {
        results.retain(|(id, (_, linked))| *linked || row_map[id.as_str()][1] == symbol);
    }

    // Graph expansion can reintroduce generated declarations and example code.
    // An isolated variable in another file does not establish a call relationship.
    if let Some((best, _)) = results
        .first()
        .filter(|(id, _)| evidence.contains_key(id.as_str()))
    {
        let file = &row_map[best.as_str()][3];
        results.retain(|(id, (_, linked))| {
            let row = row_map[id.as_str()];
            let isolated = row[2] == "Variable" && &row[3] != file && !linked;
            !evidence::auxiliary(&row[3])
                && row[5] != "0"
                && !(row[5] == row[6] && (isolated || row[4].starts_with("```")))
        });
    }

    let mut scored_items = Vec::new();
    for (id, (score, linked)) in results {
        let row = match row_map.get(id.as_str()) {
            Some(row) => row,
            None => continue,
        };

        let start_line: usize = row.get(5).and_then(|s| s.parse().ok()).unwrap_or(0);
        let end_line: usize = row.get(6).and_then(|s| s.parse().ok()).unwrap_or(0);
        let file = &row[3];
        let kind = &row[2];
        let name = &row[1];
        let file_path = if std::path::Path::new(file).is_absolute() {
            std::path::PathBuf::from(file)
        } else {
            prism.root().join(file)
        };
        let source = std::fs::read_to_string(&file_path).ok();
        let lines: Vec<_> = source.as_deref().unwrap_or_default().lines().collect();
        let docstring = row.get(4).filter(|s| !s.is_empty());
        let (start_line, docstring) = match docstring {
            Some(doc)
                if file.ends_with(".py")
                    && kind == "Function"
                    && python_decorator(&lines, start_line, name, doc) =>
            {
                (start_line - 1, None)
            }
            _ => (start_line, docstring),
        };
        let mut text = format!("#### {}::{} (score: {:.3})\n", file, name, score);
        text.push_str(&format!(
            "Kind: {} | Lines: {}-{}\n",
            kind, start_line, end_line
        ));
        let body_start = text.len();
        if let Some(doc) = docstring {
            text.push_str(&format!("Doc: {}\n", doc));
        }

        let doc_bytes = text.len() - body_start;
        if !lines.is_empty() {
            let start = start_line.saturating_sub(1);
            let end = end_line.min(lines.len());
            if start < end {
                text.push_str("```\n");
                for line in &lines[start..end] {
                    text.push_str(line);
                    text.push('\n');
                }
                text.push_str("```\n");
                if end - start > 65 && evidence.contains_key(id.as_str()) {
                    if let Some(excerpt) =
                        source_excerpt(&text[body_start + doc_bytes..], start_line, &terms)
                    {
                        text.truncate(body_start + doc_bytes);
                        text.push_str(&excerpt);
                    }
                }
            }
        }

        let (callers, callees) = links.remove(&id).unwrap_or_else(|| neighbors(&id));
        let named = !wants_tests
            && !wants_docs
            && !overview
            && terms.iter().any(|term| name.eq_ignore_ascii_case(term));
        let follow_up =
            if (recover || named) && limit > 1 && matches!(kind.as_str(), "Function" | "Method") {
                let body = &text[body_start + doc_bytes..];
                evidence::delegate(
                    prism.root(),
                    row,
                    body,
                    &terms,
                    callees
                        .iter()
                        .filter_map(|c| row_map.get(c.as_str()).copied()),
                )
                .or_else(|| evidence::branch_input(prism.root(), row, body, &row_map))
            } else {
                None
            };
        let detail = Some(CodeDetail {
            follow_up,
            body: body_start..text.len(),
            doc_bytes,
            start_line,
            linked,
        });
        for (label, edges) in [("Callers", callers), ("Callees", callees)] {
            if !edges.is_empty() {
                let names: Vec<_> = edges
                    .iter()
                    .take(5)
                    .map(|edge| {
                        let edge = super::helpers::checkout_file(backend.repo_filter(), edge)
                            .unwrap_or(edge);
                        edge.strip_prefix(file)
                            .and_then(|rest| rest.strip_prefix("::"))
                            .unwrap_or(edge)
                    })
                    .collect();
                text.push_str(&format!("{label}: {}\n", names.join(", ")));
            }
        }
        text.push('\n');

        scored_items.push(ScoredItem {
            id,
            source_type: SourceType::Code,
            score,
            detail,
            rendered_text: text,
        });
    }

    Ok(scored_items)
}

fn gather_sessions(
    store: &SessionStore,
    query: &str,
    history: bool,
) -> Result<(Vec<ScoredItem>, Vec<ScoredItem>)> {
    let emb_path = store.sessions_dir().join("embeddings.bin");

    let mut session_items = Vec::new();
    let mut constraint_items = Vec::new();

    if !emb_path.exists() {
        return Ok((session_items, constraint_items));
    }

    let emb_store = embed::load_embeddings(&emb_path)?;
    if emb_store.is_empty() {
        return Ok((session_items, constraint_items));
    }

    let embedder = embed::code_embedder();
    let query_vec = embedder.embed(query)?;
    if query_vec.is_empty() {
        return Ok((session_items, constraint_items));
    }

    let embeddings: HashMap<_, _> = emb_store.into_iter().collect();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);

    let mut scored: Vec<_> = store
        .list_active(now)?
        .into_iter()
        .filter_map(|session| {
            let vector = embeddings.get(&session.id)?;
            let confidence = session.compute_confidence(now);
            let score = embed::cosine_similarity(&query_vec, vector) * 0.7 * confidence;
            Some((score, confidence, session))
        })
        .collect();
    scored.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.2.id.cmp(&b.2.id)));

    for (weighted_score, confidence, session) in scored.into_iter().take(5) {
        let session_id = &session.id;
        let created = format_epoch(session.created_at);
        let updated = format_epoch(session.updated_at);
        let name_label = if session.name.is_empty() {
            String::new()
        } else {
            format!(" — \"{}\"", session.name)
        };

        let mut text = format!(
            "#### {}{} (relevance: {:.3}, confidence: {:.2})\n",
            session.id, name_label, weighted_score, confidence
        );
        text.push_str(&format!("Created: {} | Updated: {}\n", created, updated));

        if !session.summary.is_empty() {
            text.push_str(&format!("**Summary:** {}\n", session.summary));
        }
        if !session.pending_tasks.is_empty() {
            text.push_str(&format!("**Pending:** {}\n", session.pending_tasks));
        }
        if !session.decisions.is_empty() {
            text.push_str(&format!("**Decisions:** {}\n", session.decisions));
        }
        text.push('\n');

        session_items.push(ScoredItem {
            id: session_id.to_string(),
            source_type: SourceType::Session,
            score: weighted_score,
            detail: None,
            rendered_text: text,
        });

        if !session.constraints.is_empty() || !session.blockers.is_empty() {
            let mut ctext = String::new();
            if !session.constraints.is_empty() {
                ctext.push_str(&format!(
                    "**Constraint ({}):** {}\n",
                    session.id, session.constraints
                ));
            }
            if !session.blockers.is_empty() {
                ctext.push_str(&format!(
                    "**Blocker ({}):** {}\n",
                    session.id, session.blockers
                ));
            }
            constraint_items.push(ScoredItem {
                id: format!("{}_constraints", session_id),
                source_type: SourceType::Session,
                score: 1.0,
                detail: None,
                rendered_text: ctext,
            });
        }
    }

    if history {
        if let Some(item) = historical_match(store, query, &embeddings, now) {
            session_items = vec![item];
        }
    }
    Ok((session_items, constraint_items))
}

// The automatic route must never return nearest sessions or unrelated
// constraints when no exact evidence exists.
pub(crate) fn exact_history(args: &Value, topic: &str) -> Option<String> {
    let path = std::path::Path::new(args["path"].as_str()?);
    let store = SessionStore::open(path).ok()?;
    let vectors = embed::load_embeddings(&store.sessions_dir().join("embeddings.bin")).ok()?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_secs() as i64;
    let item = historical_match(&store, topic, &vectors.into_iter().collect(), now)?;
    let text = render_output(args["query"].as_str()?, &[item]).ok()?;
    if let Some(limit) = args.get("token_budget") {
        if text.len().div_ceil(4) as u64 > limit.as_u64()? {
            return None;
        }
    }
    Some(text)
}

// Consolidation removes the originals from active recall. Only explicit history
// requests can retrieve the indexed records, without refreshing their age.
fn historical_match(
    store: &SessionStore,
    query: &str,
    embeddings: &HashMap<String, Vec<f32>>,
    now: i64,
) -> Option<ScoredItem> {
    let lower = query.to_lowercase();
    let keys: HashSet<_> = query_terms(&lower)
        .into_iter()
        .filter(|w| {
            !matches!(
                *w,
                "decision"
                    | "decisions"
                    | "made"
                    | "past"
                    | "prior"
                    | "recent"
                    | "recently"
                    | "changes"
                    | "changed"
                    | "history"
            )
        })
        .collect();
    if keys.len() < 2 {
        return None;
    }
    let mut ids: Vec<_> = embeddings
        .keys()
        .filter(|id| {
            id.strip_prefix("consolidated_")
                .is_some_and(|v| v.parse::<u64>().is_ok())
        })
        .collect();
    ids.sort_unstable();
    let mut sessions = store.list_active(now).ok()?;
    let dir = store.sessions_dir().canonicalize().ok()?;
    for id in ids.into_iter().rev().take(64) {
        let path = dir.join(format!("{id}.json"));
        if !path
            .symlink_metadata()
            .is_ok_and(|m| m.is_file() && m.len() <= 512 * 1024)
        {
            continue;
        }
        if let Ok(Some(record)) = store.load(id) {
            if record.id == *id {
                sessions.push(record);
            }
        }
    }
    sessions.sort_by(|a, b| b.updated_at.cmp(&a.updated_at).then(a.id.cmp(&b.id)));
    for s in sessions {
        let Some(hit) = s
            .decisions
            .split(" | ")
            .chain(s.summary.split(" | "))
            .find_map(|p| {
                let words: Vec<_> = p
                    .split(|c: char| !c.is_alphanumeric())
                    .filter(|w| !w.is_empty())
                    .collect();
                let window = words.windows(words.len().clamp(1, 16)).find(|span| {
                    keys.iter()
                        .all(|key| span.iter().any(|w| w.eq_ignore_ascii_case(key)))
                })?;
                let offset = window[0].as_ptr() as usize - p.as_ptr() as usize;
                let start = p[..offset].rfind(". ").map_or(0, |i| i + 2);
                Some(&p[start..])
            })
        else {
            continue;
        };
        let excerpt = hit.split("Invalidates-if:").next()?.trim();
        let excerpt = if excerpt.chars().count() > 520 {
            excerpt.split_once(". ").map_or(excerpt, |(first, _)| first)
        } else {
            excerpt
        };
        let mut text = format!(
            "#### {} (historical record, updated {}, confidence: {:.2})\n{}\n",
            s.id,
            format_epoch(s.updated_at),
            s.compute_confidence(now),
            excerpt.chars().take(520).collect::<String>()
        );
        if !s.decisions.contains(hit) {
            let words: HashSet<_> = excerpt
                .split(". ")
                .next()?
                .split(|c: char| !c.is_alphanumeric())
                .filter(|w| w.len() >= 4)
                .collect();
            if let Some((_, decision)) = s
                .decisions
                .split(" | ")
                .map(|d| {
                    let shared: HashSet<_> = d
                        .split("Why:")
                        .next()
                        .unwrap_or(d)
                        .split(|c: char| !c.is_alphanumeric())
                        .filter(|w| words.contains(w))
                        .collect();
                    (shared.len(), d)
                })
                .filter(|(n, _)| *n >= 2)
                .max_by_key(|(n, _)| *n)
            {
                text.push_str(&decision.chars().take(420).collect::<String>());
                text.push('\n');
            }
        }
        text.push('\n');
        return Some(ScoredItem {
            id: s.id,
            source_type: SourceType::Session,
            score: 1.0,
            detail: None,
            rendered_text: text,
        });
    }
    None
}

fn gather_skeleton(args: &Value, file: &str) -> Result<Option<ScoredItem>> {
    let prism = open_prism_read_only(args)?;
    let backend = prism.backend().context("not indexed")?;

    match backend.skeleton(file) {
        Ok(skeleton_text) if !skeleton_text.is_empty() => {
            let text = format!("#### Skeleton: {}\n{}\n", file, skeleton_text);
            Ok(Some(ScoredItem {
                id: format!("skeleton_{}", file),
                source_type: SourceType::Skeleton,
                score: 0.9,
                detail: None,
                rendered_text: text,
            }))
        }
        _ => Ok(None),
    }
}

fn apply_anchor_boost(items: &mut [ScoredItem], args: &Value, anchor_file: &str) -> Result<()> {
    let prism = open_prism_read_only(args)?;
    let backend = match prism.backend() {
        Some(b) => b,
        None => return Ok(()),
    };

    let file_symbols = backend.symbols_in_file(anchor_file).unwrap_or_default();
    let anchor_ids: std::collections::HashSet<String> =
        file_symbols.iter().map(|s| s.id.clone()).collect();

    let mut related_ids: std::collections::HashSet<String> = anchor_ids.clone();
    for sym in &file_symbols {
        for caller in backend.callers_of(&sym.id).unwrap_or_default() {
            related_ids.insert(caller);
        }
        for callee in backend.callees_of(&sym.id).unwrap_or_default() {
            related_ids.insert(callee);
        }
    }

    for item in items.iter_mut() {
        if item.source_type == SourceType::Code && related_ids.contains(&item.id) {
            item.score = (item.score + 0.15).min(1.0);
            if let Some(detail) = &mut item.detail {
                detail.linked = true;
            }
        }
    }

    Ok(())
}

fn fit_exact_symbol(item: &mut ScoredItem, available: usize) {
    let Some(detail) = &mut item.detail else {
        return;
    };
    let text = &mut item.rendered_text;
    if text.len() <= available {
        return;
    }
    let start = detail.body.start;
    text.replace_range(start..start + detail.doc_bytes, "");
    detail.body.end -= detail.doc_bytes;
    detail.doc_bytes = 0;
    if text.len() <= available {
        return;
    }
    let Some(body) = text[detail.body.clone()]
        .strip_prefix("```\n")
        .and_then(|b| b.strip_suffix("```\n"))
    else {
        return;
    };
    let lines: Vec<_> = body.lines().collect();
    let mut skip = 0;
    if item.id.contains(".py::") {
        // Skip a multiline Python docstring before taking implementation lines.
        if let Some((i, _)) = lines
            .iter()
            .enumerate()
            .find(|(_, l)| l.trim_start().starts_with("\"\"\""))
        {
            if let Some(j) = lines[i + 1..].iter().position(|l| l.trim() == "\"\"\"") {
                skip = i + j + 2;
            }
        }
    }
    let budget = available.saturating_sub(start + 48).min(1800);
    let mut code = String::new();
    for line in &lines[skip..] {
        if code.len() + line.len() + 1 > budget {
            break;
        }
        code.push_str(line);
        code.push('\n');
    }
    if code.trim().is_empty() {
        return;
    }
    let first = detail.start_line + skip;
    let end = first + code.lines().count() - 1;
    text.truncate(start);
    text.push_str(&format!("Excerpt L{first}-{end}\n```\n{code}```\n\n"));
    detail.body.end = text.len();
}

fn rank_and_assemble(
    mut items: Vec<ScoredItem>,
    skeleton: Option<ScoredItem>,
    always_include: Vec<ScoredItem>,
    query: &str,
    limit: usize,
    token_budget: Option<u64>,
) -> Result<Vec<ScoredItem>> {
    // Sort by score descending, then source_type, then id (deterministic)
    items.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.source_type.cmp(&b.source_type))
            .then(a.id.cmp(&b.id))
    });

    let mut result = always_include;
    let max_bytes = token_budget.unwrap_or(u64::MAX).saturating_mul(4) as usize;
    let mut used = render_output(query, &result)?.len();
    anyhow::ensure!(
        used <= max_bytes,
        "token_budget too small for query and required constraints (minimum {} estimated tokens)",
        used.div_ceil(4)
    );

    if token_budget.is_some() {
        let available = (max_bytes - used).saturating_sub("### Code (1 results)\n\n".len());
        for item in &mut items {
            if item.source_type == SourceType::Code
                && (item.id.rsplit("::").next() == Some(query.trim())
                    || (item.score == 1.0 && (query.contains('.') || query.starts_with("from "))))
            {
                fit_exact_symbol(item, available);
            }
        }
    }

    let mut candidates: Vec<_> = items
        .iter()
        .enumerate()
        .map(|(index, item)| {
            let terms: HashSet<_> = item
                .rendered_text
                .split("```")
                .nth(1)
                .unwrap_or_default()
                .split(|c: char| !c.is_alphanumeric() && c != '_')
                .filter(|word| word.chars().next().is_some_and(char::is_alphabetic))
                .collect();
            (index, item.score, terms)
        })
        .collect();
    let mut code_count = 0;
    let mut skeleton = skeleton;
    loop {
        candidates.retain(|(i, _, _)| {
            (code_count < limit || items[*i].source_type != SourceType::Code)
                && items[*i].rendered_text.len() <= max_bytes - used
        });
        // Preserve the strongest code match, then discount the share of remaining space used.
        let utility = |index: usize, score: f32| {
            if code_count == 0
                || token_budget.is_none()
                || items[index].source_type != SourceType::Code
            {
                return score;
            }
            let fraction =
                items[index].rendered_text.len() as f32 / (max_bytes - used).max(1) as f32;
            score / (1.0 + 0.12 * fraction)
        };
        let (item, terms) = if let Some(skel) = skeleton.take() {
            (skel, HashSet::new())
        } else if let Some((pos, _)) = candidates
            .iter()
            .enumerate()
            .min_by(|(_, a), (_, b)| utility(b.0, b.1).total_cmp(&utility(a.0, a.1)))
        {
            let (i, _, terms) = candidates.remove(pos);
            (items[i].clone(), terms)
        } else {
            break;
        };
        let is_code = item.source_type == SourceType::Code;
        result.push(item);
        if token_budget.is_some() {
            let size = render_output(query, &result)?.len();
            if size > max_bytes {
                result.pop();
                continue;
            }
            used = size;
        }
        code_count += usize::from(is_code);
        if is_code && !terms.is_empty() && code_count < limit {
            // Maximal marginal relevance: penalize the largest Jaccard overlap with selected code.
            for (i, score, other) in &mut candidates {
                if items[*i].source_type == SourceType::Code {
                    let shared = terms.intersection(other).count();
                    let overlap = shared as f32 / (terms.len() + other.len() - shared) as f32;
                    *score = score.min(items[*i].score - 0.2 * overlap);
                }
            }
        }
    }
    Ok(result)
}

/// Budget optional source after ranking so shortening a result cannot change diversity
/// or displace a higher-ranked match. Keep the first implementation and all graph links.
fn adapt_code_budget(items: &mut [ScoredItem], depth: Depth, query: &str) {
    let lower = query.trim().to_lowercase();
    let terms = query_terms(&lower);
    let mut bodies: Vec<_> = items
        .iter_mut()
        .filter_map(|item| {
            let detail = item.detail.as_mut()?;
            if detail.doc_bytes > 0 {
                // A Python docstring is often repeated verbatim in the source.
                let (doc, code) =
                    item.rendered_text[detail.body.clone()].split_at(detail.doc_bytes);
                let normalize = |s: &str| s.lines().map(str::trim).collect::<Vec<_>>().join("\n");
                if normalize(code).contains(&normalize(doc.strip_prefix("Doc: ").unwrap_or(doc))) {
                    let start = detail.body.start;
                    item.rendered_text
                        .replace_range(start..start + detail.doc_bytes, "");
                    detail.body.end -= detail.doc_bytes;
                    detail.doc_bytes = 0;
                }
            }
            let symbol = item.id.rsplit("::").next().unwrap_or_default();
            let name = symbol.to_lowercase();
            let explicit = !name.is_empty()
                && (name == lower
                    || (terms.contains(&name.as_str()) && identifier_words(symbol).contains(' ')));
            (!detail.body.is_empty()).then_some((
                &mut item.rendered_text,
                detail,
                item.score,
                explicit,
            ))
        })
        .collect();
    let Some(((_, _, best, _), rest)) = bodies.split_first_mut() else {
        return;
    };
    if rest.is_empty() {
        return;
    }

    // Use the upper quartile so short declarations do not crowd out implementations.
    // Limit the impact of outliers to 192–512 estimated tokens per slot.
    rest.sort_by_key(|(_, d, _, _)| d.body.len());
    let typical = rest[(rest.len() - 1) * 3 / 4].1.body.len().clamp(768, 2048);
    let linked = rest.iter().filter(|(_, d, _, _)| d.linked).count();
    let close = rest
        .iter()
        .filter(|(_, _, score, _)| *score >= *best * 0.9)
        .count();
    let slots = rest.len()
        + linked
        + close / 2
        + if depth == Depth::L3 {
            rest.len() / 2
        } else {
            0
        };
    let budget = typical * slots;
    let mut used: usize = rest.iter().map(|(_, d, _, _)| d.body.len()).sum();
    if used <= budget {
        return;
    }

    // Retain more source for close matches and direct neighbors of retrieval seeds.
    rest.sort_by_key(|(_, d, score, _)| {
        let weight = 1 + usize::from(d.linked) + usize::from(*score >= *best * 0.9);
        std::cmp::Reverse(d.body.len() / weight)
    });
    for (text, detail, _, explicit) in rest {
        if used <= budget {
            break;
        }
        if *explicit {
            continue;
        }
        let source = &text[detail.body.start + detail.doc_bytes..detail.body.end];
        let excerpt = source_excerpt(source, detail.start_line, &terms);
        // A soft budget must never force a relevant but indivisible body out.
        if excerpt.is_none() && detail.linked {
            continue;
        }
        let replacement = excerpt.as_deref().unwrap_or("(source omitted)\n");
        if replacement.len() < detail.body.len() {
            text.replace_range(detail.body.clone(), replacement);
            used -= detail.body.len() - replacement.len();
            detail.body.end = detail.body.start + replacement.len();
            detail.doc_bytes = 0;
        }
    }
}

/// Keep the signature and disjoint windows around distinctive query terms.
/// Source locations are relative to the indexed symbol, never to its Markdown header.
fn source_excerpt(source: &str, first: usize, terms: &[&str]) -> Option<String> {
    let source = source.strip_prefix("```\n")?.strip_suffix("```\n")?;
    let lines: Vec<_> = source.lines().collect();
    let mut scores = vec![0; lines.len()];
    let lower: Vec<_> = lines.iter().map(|s| s.to_lowercase()).collect();
    let focus = evidence::ambiguity_terms(terms);
    for term in focus
        .unwrap_or(terms)
        .iter()
        .filter(|t| t.len() >= 3 && !matches!(**t, "where" | "which" | "when" | "this"))
    {
        let hits: Vec<_> = lower
            .iter()
            .enumerate()
            .filter(|(_, line)| line.contains(*term))
            .map(|(i, _)| i)
            .collect();
        for &i in &hits {
            scores[i] += 1 + lines.len() / hits.len();
        }
    }
    let mut ranges = Vec::new();
    for _ in 0..4 {
        let Some((i, _)) = scores
            .iter()
            .enumerate()
            .filter(|(_, score)| **score > 0)
            .max_by_key(|(i, score)| (**score, std::cmp::Reverse(*i)))
        else {
            break;
        };
        if focus.is_some() {
            let window = i.saturating_sub(3)..(i + 6).min(lines.len());
            scores[window.clone()].fill(0);
            ranges.push(window);
            continue;
        }
        // Recover enclosing conditions when a match is buried inside a branch.
        let indent = |s: &str| s.len() - s.trim_start().len();
        let mut level = indent(lines[i]);
        let mut start = i.saturating_sub(6);
        for j in (i.saturating_sub(48)..i).rev() {
            let line = lines[j].trim_end();
            if !line.is_empty() && indent(line) < level {
                level = indent(line);
                if line.ends_with(['{', ':']) {
                    start = start.min(j);
                }
            }
        }
        let window = start..(i + 10).min(lines.len());
        scores[window.clone()].fill(0);
        ranges.push(window);
    }
    if ranges.is_empty() {
        return None;
    }
    ranges.push(0..lines.len().min(3));
    ranges.sort_by_key(|range| range.start);
    let mut out = String::new();
    let mut end = 0;
    for range in ranges {
        let start = range.start.max(end);
        if start >= range.end {
            continue;
        }
        end = range.end;
        out.push_str(&format!(
            "Excerpt L{}-{}\n```\n{}\n```\n",
            first + start,
            first + end - 1,
            lines[start..end].join("\n")
        ));
    }
    Some(out)
}

fn render_output(query: &str, items: &[ScoredItem]) -> Result<String> {
    let mut out = format!("## Memory Context: \"{}\"\n\n", query);

    let code_items: Vec<&ScoredItem> = items
        .iter()
        .filter(|i| i.source_type == SourceType::Code)
        .collect();
    let skeleton_items: Vec<&ScoredItem> = items
        .iter()
        .filter(|i| i.source_type == SourceType::Skeleton)
        .collect();
    let session_items: Vec<&ScoredItem> = items
        .iter()
        .filter(|i| i.source_type == SourceType::Session)
        .collect();

    if !code_items.is_empty() {
        out.push_str(&format!("### Code ({} results)\n\n", code_items.len()));
        for item in &code_items {
            out.push_str(&item.rendered_text);
        }
    }

    let mut docs = items
        .iter()
        .filter(|i| i.source_type == SourceType::Document)
        .peekable();
    if docs.peek().is_some() {
        out.push_str("### Documents\n\n");
        for item in docs {
            out.push_str(&item.rendered_text);
        }
    }

    if !skeleton_items.is_empty() {
        out.push_str("### Skeleton\n\n");
        for item in &skeleton_items {
            out.push_str(&item.rendered_text);
        }
    }

    if !session_items.is_empty() {
        out.push_str(&format!(
            "### Sessions ({} results)\n\n",
            session_items.len()
        ));
        for item in &session_items {
            out.push_str(&item.rendered_text);
        }
    }

    Ok(out)
}

/// Co-occurrence matrix: tracks how often symbol pairs appear together in memory_context results.
/// Stored as JSON: { "sym_a\tsym_b": count, ... } where sym_a < sym_b lexicographically.
fn cooccurrence_path(path: &str) -> PathBuf {
    PathBuf::from(path)
        .join(".infigraph")
        .join("symbol_cooccurrence.json")
}

fn cluster_path(path: &str) -> PathBuf {
    PathBuf::from(path)
        .join(".infigraph")
        .join("symbol_clusters.json")
}

fn record_cooccurrence(path: &str, symbol_ids: &[String]) {
    if symbol_ids.len() < 2 {
        return;
    }
    let co_path = cooccurrence_path(path);
    let mut counts: HashMap<String, u32> = if co_path.exists() {
        std::fs::read_to_string(&co_path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    } else {
        HashMap::new()
    };

    let ids: Vec<&str> = symbol_ids.iter().map(|s| s.as_str()).take(10).collect();
    for i in 0..ids.len() {
        for j in (i + 1)..ids.len() {
            let (a, b) = if ids[i] < ids[j] {
                (ids[i], ids[j])
            } else {
                (ids[j], ids[i])
            };
            let key = format!("{}\t{}", a, b);
            *counts.entry(key).or_insert(0) += 1;
        }
    }

    if let Ok(json) = serde_json::to_string(&counts) {
        let _ = std::fs::write(&co_path, json);
    }
}

/// Build clusters from co-occurrence data using union-find.
/// Pairs with count >= min_cooccurrence get merged.
pub fn build_symbol_clusters(
    path: &str,
    min_cooccurrence: u32,
) -> Result<HashMap<String, Vec<String>>> {
    let co_path = cooccurrence_path(path);
    if !co_path.exists() {
        return Ok(HashMap::new());
    }

    let counts: HashMap<String, u32> = serde_json::from_str(&std::fs::read_to_string(&co_path)?)?;

    let mut all_ids: Vec<String> = Vec::new();
    let mut id_index: HashMap<String, usize> = HashMap::new();

    for (key, &count) in &counts {
        if count < min_cooccurrence {
            continue;
        }
        let parts: Vec<&str> = key.split('\t').collect();
        if parts.len() != 2 {
            continue;
        }
        for &part in &parts {
            if !id_index.contains_key(part) {
                id_index.insert(part.to_string(), all_ids.len());
                all_ids.push(part.to_string());
            }
        }
    }

    if all_ids.len() < 2 {
        return Ok(HashMap::new());
    }

    let n = all_ids.len();
    let mut parent: Vec<usize> = (0..n).collect();

    fn find(parent: &mut [usize], i: usize) -> usize {
        if parent[i] != i {
            parent[i] = find(parent, parent[i]);
        }
        parent[i]
    }

    for (key, &count) in &counts {
        if count < min_cooccurrence {
            continue;
        }
        let parts: Vec<&str> = key.split('\t').collect();
        if parts.len() != 2 {
            continue;
        }
        if let (Some(&a), Some(&b)) = (id_index.get(parts[0]), id_index.get(parts[1])) {
            let pa = find(&mut parent, a);
            let pb = find(&mut parent, b);
            if pa != pb {
                parent[pa] = pb;
            }
        }
    }

    let mut raw_clusters: HashMap<usize, Vec<String>> = HashMap::new();
    for (i, id) in all_ids.iter().enumerate().take(n) {
        let root = find(&mut parent, i);
        raw_clusters.entry(root).or_default().push(id.clone());
    }

    // Only keep clusters with 2+ members, key by first member
    let mut clusters: HashMap<String, Vec<String>> = HashMap::new();
    for (_root, members) in raw_clusters {
        if members.len() >= 2 {
            let key = members[0].clone();
            clusters.insert(key, members);
        }
    }

    // Persist clusters
    let cl_path = cluster_path(path);
    if let Ok(json) = serde_json::to_string(&clusters) {
        let _ = std::fs::write(&cl_path, json);
    }

    Ok(clusters)
}

/// Load persisted clusters. Returns map: symbol_id → all peers in its cluster.
fn load_cluster_peers(path: &str) -> HashMap<String, Vec<String>> {
    let cl_path = cluster_path(path);
    if !cl_path.exists() {
        return HashMap::new();
    }

    let clusters: HashMap<String, Vec<String>> = std::fs::read_to_string(&cl_path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();

    let mut peer_map: HashMap<String, Vec<String>> = HashMap::new();
    for members in clusters.values() {
        for member in members {
            peer_map.insert(member.clone(), members.clone());
        }
    }
    peer_map
}

/// Boost scores for symbols that are cluster peers of already-matched symbols.
fn apply_cluster_boost(items: &mut [ScoredItem], path: &str) {
    let peer_map = load_cluster_peers(path);
    if peer_map.is_empty() {
        return;
    }

    let matched_ids: HashSet<_> = items
        .iter()
        .filter(|item| item.source_type == SourceType::Code)
        .map(|item| item.id.clone())
        .collect();

    for item in items
        .iter_mut()
        .filter(|item| item.source_type == SourceType::Code)
    {
        if peer_map.get(&item.id).is_some_and(|peers| {
            peers
                .iter()
                .any(|peer| peer != &item.id && matched_ids.contains(peer))
        }) {
            item.score = (item.score + 0.1).min(1.0);
        }
    }
}

fn format_epoch(epoch: i64) -> String {
    let days = epoch / 86400;
    let y = (days * 400 / 146097) + 1970;
    let rem = days - ((y - 1970) * 365 + (y - 1969) / 4 - (y - 1901) / 100 + (y - 1601) / 400);
    let (y, rem) = if rem < 0 {
        let y = y - 1;
        let r = days - ((y - 1970) * 365 + (y - 1969) / 4 - (y - 1901) / 100 + (y - 1601) / 400);
        (y, r)
    } else {
        (y, rem)
    };
    let is_leap = (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
    let months = if is_leap {
        [31, 29, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31]
    } else {
        [31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31]
    };
    let mut m = 0;
    let mut d = rem;
    for (i, &days_in_month) in months.iter().enumerate() {
        if d < days_in_month {
            m = i + 1;
            break;
        }
        d -= days_in_month;
    }
    if m == 0 {
        m = 12;
    }
    format!("{:04}-{:02}-{:02}", y, m, d + 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn python_decorator_requires_exact_source_and_no_stack() {
        let d = "@broker.subscriber('orders')";
        let f = "def receive(event): return event";
        let ok = |lines: &[&str]| python_decorator(lines, lines.len(), "receive", d);
        assert!(ok(&[d, f]));
        assert!(ok(&["import broker", d, f]));
        assert!(!ok(&["@wrong()", f]));
        assert!(!ok(&["@wrapper", "# comment", "", d, f]));
        assert!(!ok(&["@other(", ")", d, f]));
        assert!(!ok(&[d, "def other(event): pass"]));
        assert!(!ok(&["# decorator in doc only", f]));
    }

    #[test]
    fn python_qualifiers_select_only_unambiguous_definitions() {
        let mut rows = [
            ["a", "run", "Function", "src/pool/worker.py", "", "1", "3"],
            ["b", "run", "Function", "pool/other.py", "", "1", "3"],
            ["c", "run", "Function", "pool/nonworker.py", "", "1", "3"],
            ["d", "run", "Function", "pkg/__init__.py", "", "1", "3"],
            ["e", "Pool", "Class", "pool/worker.py", "", "4", "15"],
            ["f", "submit", "Method", "pool/worker.py", "", "6", "10"],
            ["g", "Pool", "Class", "pool/other.py", "", "4", "15"],
        ]
        .map(|r| r.map(str::to_owned).to_vec())
        .to_vec();
        assert_eq!(qualified_method("pool.worker.run", &rows), Some("a"));
        assert_eq!(
            qualified_method("from pool.other import run as work", &rows),
            Some("b")
        );
        assert_eq!(qualified_method("pkg.run", &rows), Some("d"));
        assert_eq!(qualified_method("Pool.submit", &rows), None);
        assert_eq!(
            qualified_method("pool.worker.Pool.submit()", &rows),
            Some("f")
        );
        rows.push(
            ["h", "run", "Function", "other/worker.py", "", "1", "3"]
                .map(str::to_owned)
                .to_vec(),
        );
        assert_eq!(qualified_method("worker.run", &rows), None);
        assert_eq!(qualified_method("other.worker.run", &rows), Some("h"));
    }

    #[test]
    fn qualified_method_requires_unambiguous_class_and_member() {
        let rows = [
            ["C", "Channel", "Class", "bus.py", "", "1", "50"],
            ["C::emit", "emit", "Method", "bus.py", "", "5", "10"],
            ["D::emit", "emit", "Method", "bus.py", "", "55", "60"],
        ]
        .map(|r| r.map(str::to_owned).to_vec());
        assert_eq!(
            qualified_method("What does Channel.emit() do?", &rows),
            Some("C::emit")
        );
        assert_eq!(
            qualified_method("Channel.emit and Client.close", &rows),
            None
        );
        assert_eq!(qualified_method("emit", &rows), None);
        assert_eq!(qualified_method("Other.emit", &rows), None);
        assert_eq!(
            qualified_method("Channel.emit", &[rows[0].clone(), rows[2].clone()]),
            None
        );
    }

    #[test]
    fn expands_to_caller_and_callee_without_matching_names() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let args = serde_json::json!({"path":dir.path(),"query":"authorize_payment","limit":3,"sources":"code"});
        std::fs::write(dir.path().join("checkout.py"),
            "def gateway(): pass\ndef authorize_payment(): gateway()\ndef checkout(): authorize_payment()\n")?;
        crate::tools::helpers::open_prism(&args)?.index()?;
        let output = tool_memory_context(&args)?;
        for name in ["authorize_payment", "checkout", "gateway"] {
            assert!(
                output.contains(&format!("#### checkout.py::{name} ")),
                "{output}"
            );
        }
        Ok(())
    }

    #[test]
    fn adaptive_budget_keeps_top_hit_and_spends_more_on_linked_code() {
        let code = |size, linked| ScoredItem {
            id: String::new(),
            source_type: SourceType::Code,
            score: if size == 4000 { 1.0 } else { 0.6 },
            rendered_text: format!("{}Callers: λ", "x".repeat(size)),
            detail: Some(CodeDetail {
                body: 0..size,
                doc_bytes: 0,
                start_line: 1,
                follow_up: None,
                linked,
            }),
        };
        let mut sparse = [code(4000, false), code(1600, false), code(400, false)];
        let mut connected = sparse.clone();
        connected[1].detail.as_mut().unwrap().linked = true;
        let mut broad = sparse.clone();
        adapt_code_budget(&mut sparse, Depth::L2, "lookup");
        adapt_code_budget(&mut connected, Depth::L2, "lookup");
        adapt_code_budget(&mut broad, Depth::L3, "overview");
        assert_eq!(sparse[1].rendered_text, "(source omitted)\nCallers: λ");
        assert_eq!(sparse[0].rendered_text, connected[0].rendered_text);
        assert!(connected[1].rendered_text.starts_with('x'));
        assert_eq!(connected[1].rendered_text, broad[1].rendered_text);

        let mut mixed =
            [4000, 100, 100, 100, 100, 100, 700, 1600, 2800, 3100].map(|n| code(n, false));
        adapt_code_budget(&mut mixed, Depth::L2, "lookup");
        assert!(mixed.iter().all(|item| item.rendered_text.starts_with('x')));
    }

    #[test]
    fn graph_followup_stops_when_concepts_are_covered() {
        let query = query_terms("how does checkout validate payments");
        let missing = missing_terms(&query, ["checkout", "validateCard"]);
        assert_eq!(missing, ["payments"]);
        assert!(missing_terms(&missing, ["payment_gateway"]).is_empty());
        let hub = vec!["common".to_owned(); 17];
        let direct = ["specific".to_owned()];
        assert_eq!(local_edges(&hub, &direct).collect::<Vec<_>>(), [&direct[0]]);
    }

    #[test]
    fn excerpt_includes_the_condition_that_selects_the_branch() {
        let source = format!("```\n{}if same_class {{\n{}    if duplicate {{\n        return None;\n    }}\n}}\n```\n",
            "setup();\n".repeat(80), "    prepare();\n".repeat(20));
        let excerpt = source_excerpt(&source, 1, &["duplicate"]).unwrap();
        assert!(excerpt.contains("if same_class"));
        assert!(excerpt.contains("return None"));
        assert!(!excerpt.contains("setup();\n".repeat(80).as_str()));
    }

    #[test]
    fn oversized_evidence_keeps_matching_branches_and_exact_lookups() {
        let source = format!(
            "```\nfn resolve_pairs() {{\n{}// ambiguous overload\ncontinue;\n{} }}\n```\n",
            "let x = 0;\n".repeat(400),
            "let y = 1;\n".repeat(400)
        );
        let code = |id: &str, text: &str| ScoredItem {
            id: id.into(),
            score: 0.8,
            source_type: SourceType::Code,
            rendered_text: text.to_owned(),
            detail: Some(CodeDetail {
                body: 0..text.len(),
                linked: false,
                doc_bytes: 0,
                start_line: 20,
                follow_up: None,
            }),
        };
        let mut items = [
            code("first", "first"),
            code("calls.rs::resolve_pairs", &source),
        ];
        let mut exact = items.clone();
        adapt_code_budget(&mut items, Depth::L2, "How are ambiguous names handled?");
        assert!(items[1].rendered_text.contains("Excerpt L415-430"));
        assert!(items[1]
            .rendered_text
            .contains("ambiguous overload\ncontinue;"));
        assert!(items[1].rendered_text.len() < source.len() / 2);
        adapt_code_budget(&mut exact, Depth::L2, "show resolve_pairs");
        assert_eq!(exact[1].rendered_text, source);
    }

    #[test]
    fn adaptive_budget_deduplicates_docs_and_respects_manual_selection() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut args =
            serde_json::json!({"path":dir.path(), "query":"submit_order", "sources":"code"});
        std::fs::write(dir.path().join("orders.py"),
            "def submit_order():\n    \"\"\"Send order λ.\n    Record receipt.\"\"\"\n    return 1\n")?;
        crate::tools::helpers::open_prism(&args)?.index()?;
        let auto = tool_memory_context(&args)?;
        assert_eq!(auto.matches("Send order λ.").count(), 1);
        assert!(auto.contains("return 1"));
        args["token_budget"] = serde_json::json!(1000);
        let manual = tool_memory_context(&args)?;
        assert_eq!(manual.matches("Send order λ.").count(), 2);
        Ok(())
    }

    #[test]
    fn focused_function_ranks_first() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let args = serde_json::json!({"path":dir.path(), "query":"How are invoices exported as CSV?", "sources":"code"});
        std::fs::write(
            dir.path().join("billing.py"),
            "def export_archived_invoice_csv(): pass\ndef export_invoice_csv(): pass\n",
        )?;
        crate::tools::helpers::open_prism(&args)?.index()?;
        let output = tool_memory_context(&args)?;
        let first = output
            .lines()
            .find(|line| line.starts_with("#### "))
            .unwrap();
        assert!(first.contains("::export_invoice_csv "), "{output}");
        Ok(())
    }

    #[test]
    fn splits_compound_identifiers() {
        assert_eq!(identifier_words("authorizePayment"), "authorize Payment");
        assert_eq!(identifier_words("authorize_payment"), "authorize payment");
    }

    #[test]
    fn natural_language_finds_compound_names_before_tests() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let args = serde_json::json!({
            "path": dir.path(), "query": "How does payment authorization work?",
            "limit": 1, "sources": "code"
        });
        std::fs::write(
            dir.path().join("billing.py"),
            "def payment_authorization(): pass\n",
        )?;
        std::fs::write(dir.path().join("test_billing.py"),
            "def test_payment_authorization():\n    \"\"\"How does payment authorization work?\"\"\"\n    pass\n")?;
        crate::tools::helpers::open_prism(&args)?.index()?;
        let output = tool_memory_context(&args)?;
        assert!(
            output.contains("#### billing.py::payment_authorization "),
            "{output}"
        );
        Ok(())
    }

    #[test]
    fn parser_context_excludes_unrelated_example_routes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        std::fs::create_dir(dir.path().join("examples"))?;
        std::fs::write(
            dir.path().join("parser.js"),
            "function parseSearchQuery(raw) {\n  return decode(raw);\n}\n",
        )?;
        std::fs::write(
            dir.path().join("examples/search.js"),
            "function searchQueryRoute(raw) {\n  return database.get(raw);\n}\n",
        )?;
        std::fs::write(
            dir.path().join("other.js"),
            "const search = unrelated(this);\n",
        )?;
        let mut args = serde_json::json!({"path":dir.path(), "query":"How does the search query parser work?", "sources":"code", "limit":4});
        crate::tools::helpers::open_prism(&args)?.index()?;
        let out = tool_memory_context(&args)?;
        assert!(
            out.contains("parseSearchQuery")
                && !out.contains("database.get")
                && !out.contains("unrelated(this)"),
            "{out}"
        );
        args["query"] = "How does the search query route work in examples?".into();
        assert!(tool_memory_context(&args)?.contains("database.get"));
        Ok(())
    }

    #[test]
    fn diversity_prefers_distinct_code_over_a_near_duplicate() -> Result<()> {
        let code = |id: &str, score, body: &str| ScoredItem {
            id: id.into(),
            score,
            source_type: SourceType::Code,
            detail: None,
            rendered_text: format!("```\n1 {body}\n```\n"),
        };
        let items = vec![
            code("first", 0.9, "validate(user, password)"),
            code("repeat", 0.85, "validate(user, password, salt)"),
            code("other", 0.8, "create_session(account)"),
        ];
        let ranked = rank_and_assemble(items, None, vec![], "login", 2, None)?;
        assert_eq!(
            ranked.iter().map(|i| i.id.as_str()).collect::<Vec<_>>(),
            ["first", "other"]
        );
        Ok(())
    }

    #[test]
    fn named_commonjs_assignment() {
        assert_eq!(
            commonjs_function("module.exports = function isReady(x) {"),
            Some("isReady")
        );
        assert_eq!(commonjs_function("module.exports = function(x) {"), None);
        assert_eq!(
            commonjs_function("// module.exports = function f() {"),
            None
        );
    }

    #[test]
    fn exact_function_retains_implementation_under_budget() -> Result<()> {
        let body = format!(
            "```\ndef encode():\n    \"\"\"{}\n    \"\"\"\n    return raw()\n```\n",
            "doc".repeat(300)
        );
        let item = ScoredItem {
            id: "lib.py::encode".into(),
            source_type: SourceType::Code,
            score: 1.0,
            detail: Some(CodeDetail {
                body: 0..body.len(),
                linked: false,
                doc_bytes: 0,
                start_line: 10,
                follow_up: None,
            }),
            rendered_text: body,
        };
        let selected = rank_and_assemble(vec![item], None, vec![], "encode", 1, Some(60))?;
        let out = render_output("encode", &selected)?;
        assert!(out.contains("Excerpt L13-13") && out.contains("return raw()"));
        assert!(out.len() <= 240);
        Ok(())
    }

    #[test]
    fn budget_prefers_two_compact_matches_after_the_best_hit() -> Result<()> {
        let code = |id: &str, score, size| ScoredItem {
            id: id.into(),
            score,
            source_type: SourceType::Code,
            detail: None,
            rendered_text: "x".repeat(size),
        };
        let candidates = vec![
            code("best", 1.0, 300),
            code("large", 0.9, 400),
            code("small", 0.86, 180),
            code("extra", 0.85, 180),
        ];
        let full = rank_and_assemble(candidates.clone(), None, vec![], "query", 4, None)?;
        assert_eq!(full[1].id, "large");
        let selected = rank_and_assemble(candidates, None, vec![], "query", 4, Some(200))?;
        assert_eq!(
            selected.iter().map(|i| i.id.as_str()).collect::<Vec<_>>(),
            ["best", "small", "extra"]
        );
        Ok(())
    }

    #[test]
    fn budget_counts_headers_and_preserves_constraints() -> Result<()> {
        let item = |source_type, text: &str| ScoredItem {
            id: text.into(),
            source_type,
            score: 0.5,
            detail: None,
            rendered_text: text.into(),
        };
        let required = item(SourceType::Session, "required\n");
        let small = item(SourceType::Code, "short\n");
        let expected = render_output("λ", &[required.clone(), small.clone()])?;
        let budget = expected.len().div_ceil(4) as u64;
        let selected = rank_and_assemble(
            vec![item(SourceType::Code, &"a".repeat(200)), small],
            None,
            vec![required.clone()],
            "λ",
            1,
            Some(budget),
        )?;
        assert_eq!(render_output("λ", &selected)?, expected);
        assert!(rank_and_assemble(vec![], None, vec![required], "λ", 1, Some(1)).is_err());
        Ok(())
    }

    #[test]
    fn boost_requires_another_matching_symbol() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_str().unwrap();
        std::fs::create_dir(dir.path().join(".infigraph")).unwrap();
        std::fs::write(cluster_path(path), r#"{"a":["a","b"],"c":["c","d"]}"#).unwrap();
        let mut items = ["a", "b", "c"].map(|id| ScoredItem {
            id: id.into(),
            source_type: SourceType::Code,
            score: 0.5,
            detail: None,
            rendered_text: String::new(),
        });
        apply_cluster_boost(&mut items, path);
        assert_eq!(items.map(|i| i.score), [0.6, 0.6, 0.5]);
    }

    #[test]
    fn l2_limits_after_boosting() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().to_str().unwrap();
        let args = serde_json::json!({
            "path": path, "file": "sample.py", "query": "sample",
            "depth": "L2", "sources": "code", "limit": 2
        });
        std::fs::write(
            dir.path().join("sample.py"),
            "def a(): pass\ndef b(): pass\ndef c(): pass\ndef d(): pass\ndef e(): pass\n",
        )?;
        crate::tools::helpers::open_prism(&args)?.index()?;
        let all = gather_code(&args, "sample", Some("sample.py"), 5, Depth::L2)?;
        let peers = serde_json::json!({"pair": [all[3].id, all[4].id]});
        std::fs::write(cluster_path(path), peers.to_string())?;
        let output = tool_memory_context(&args)?;
        assert!(output.contains("Code (2 results)"));
        for item in &all[3..5] {
            assert!(output.contains(&item.rendered_text));
        }
        Ok(())
    }

    #[test]
    fn history_search_requires_explicit_intent_and_exact_evidence() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = SessionStore::open(dir.path())?;
        let id = "consolidated_234";
        store.save(&serde_json::from_value(serde_json::json!({
            "id":id,"summary":"Archived compatibility notes","decisions":"Goal: browser support. Decision: keep Safari.",
            "constraints":"private details","updated_at":234,"confidence":0.9
        }))?)?;
        embed::save_embeddings(
            &store.sessions_dir().join("embeddings.bin"),
            &[(id.to_string(), vec![1.0])],
        )?;
        let mut args = serde_json::json!({"path":dir.path(),"query":"What decisions were made about browser support?"});
        let (tool, answer) = crate::routing::invoke("search", &args)?;
        assert_eq!(tool, "memory_context");
        assert!(
            answer.contains("keep Safari")
                && answer.contains("confidence:")
                && !answer.contains("private details")
        );
        assert!(exact_history(&args, "server security").is_none());
        args["token_budget"] = 1.into();
        assert!(exact_history(&args, "browser support").is_none());
        Ok(())
    }

    #[test]
    fn explicit_history_recovers_only_the_indexed_decision() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = SessionStore::open(dir.path())?;
        let id = "consolidated_123";
        let query = "prior decisions about invoice export";
        store.save(&serde_json::from_value(serde_json::json!({
            "id":id,"summary":"Archived billing notes","decisions":"unrelated | Goal: invoice export. Decision: use CSV. | later notes",
            "updated_at":123,"confidence":0.9
        }))?)?;
        embed::save_embeddings(
            &store.sessions_dir().join("embeddings.bin"),
            &[(id.to_string(), embed::code_embedder().embed(query)?)],
        )?;
        assert!(gather_sessions(&store, query, false)?.0.is_empty());
        let args = serde_json::json!({"path":dir.path(),"query":query,"sources":"sessions","token_budget":100});
        let out = tool_memory_context(&args)?;
        assert!(
            out.contains("use CSV") && !out.contains("unrelated"),
            "{out}"
        );
        assert!(out.len() <= 400);
        assert_eq!(store.load(id)?.unwrap().last_accessed, 0);
        assert!(gather_sessions(&store, "invoice deletion", true)?
            .0
            .is_empty());
        Ok(())
    }

    #[test]
    fn sessions_filter_and_weight_before_taking_five() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = SessionStore::open(dir.path())?;
        let query = "session ranking";
        let vector = embed::code_embedder().embed(query)?;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_secs();
        let mut embeddings = Vec::new();
        for i in 0..11 {
            let id = format!("named_{i:02}");
            store.save(&serde_json::from_value(serde_json::json!({
                "id": id, "summary": query, "constraints": id,
                "updated_at": now, "confidence": if i < 5 { 0.1 } else if i == 5 { 0.4 } else { 0.9 }
            }))?)?;
            embeddings.push((id, vector.clone()));
        }
        embed::save_embeddings(&store.sessions_dir().join("embeddings.bin"), &embeddings)?;
        let (items, constraints) = gather_sessions(&store, query, false)?;
        assert_eq!(items.len(), 5);
        assert_eq!(constraints.len(), 5);
        assert!(items.iter().all(|item| item.id.as_str() >= "named_06"));
        let budget = render_output(query, &constraints)?.len().div_ceil(4);
        let output = tool_memory_context(&serde_json::json!({
            "path": dir.path(), "query": query, "sources": "sessions", "token_budget": budget
        }))?;
        assert_eq!(output, render_output(query, &constraints)?);
        assert_eq!(store.load("named_06")?.unwrap().last_accessed, 0);
        assert_eq!(store.load("named_05")?.unwrap().last_accessed, 0);
        Ok(())
    }
}
