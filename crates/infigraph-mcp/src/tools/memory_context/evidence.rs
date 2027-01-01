//! Recover implementations whose behavior is clearer in the body than in the symbol name.
use super::{CodeDetail, ScoredItem, SourceType};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

pub(super) fn auxiliary(file: &str) -> bool {
    file.split(['/', '\\']).any(|p| {
        matches!(
            p,
            "test"
                | "tests"
                | "__tests__"
                | "examples"
                | "_examples"
                | "benches"
                | "fixtures"
                | "benchmarks"
                | "test-helpers"
                | "dist"
        ) || p.starts_with("test_")
            || p.ends_with("_test.go")
            || p.contains(".test.")
            || p.contains(".spec.")
            || p.ends_with(".min.js")
            || p.ends_with(".d.ts")
    })
}

fn stem(word: &str) -> &str {
    if word.len() >= 5 {
        for suffix in ["ation", "ies", "ied", "ing", "ed", "er", "es", "s"] {
            if let Some(s) = word.strip_suffix(suffix).filter(|s| s.len() >= 4) {
                return s;
            }
        }
    }
    word
}

pub(super) fn ambiguity_terms(terms: &[&str]) -> Option<&'static [&'static str]> {
    (terms
        .iter()
        .any(|t| t.contains("ambig") || t.starts_with("overload"))
        && terms
            .iter()
            .any(|t| t.starts_with("resol") || t.starts_with("symbol")))
    .then_some(&["ambig", "overload", "scoping"])
}

// Score only indexed method/function spans in a bounded set of likely implementation files.
// Text outside a span can never create a candidate or be returned as evidence.
pub(super) fn recover<'a>(
    root: &Path,
    rows: &'a [Vec<String>],
    terms: &[&str],
    keywords: &HashMap<String, f32>,
) -> HashMap<&'a str, f32> {
    let mut keys = Vec::new();
    for word in terms.iter().take(24) {
        let key = stem(word);
        if key.len() >= 3
            && !matches!(
                key,
                "for" | "where" | "when" | "which" | "during" | "outside" | "happen" | "this"
            )
            && !keys.contains(&key)
        {
            keys.push(key);
        }
    }
    if keys.len() < 2 {
        return HashMap::new();
    }
    let compounds: Vec<_> = terms
        .windows(2)
        .filter(|w| w[0].len() + w[1].len() >= 6)
        .take(24)
        .map(|w| w.concat())
        .collect();
    let conversion = terms
        .iter()
        .any(|t| t.starts_with("convert") || *t == "conversion");
    let resolving = ambiguity_terms(terms).is_some();
    let mut files = HashMap::new();
    for row in rows {
        let file = row[3].as_str();
        if !matches!(row[2].as_str(), "Function" | "Method")
            || row[5] == "0"
            || row[5] == row[6]
            || auxiliary(file)
        {
            continue;
        }
        let name = super::identifier_words(&row[1]).to_lowercase();
        let hits = keys
            .iter()
            .filter(|&&k| {
                name.split_whitespace().any(|word| {
                    word.starts_with(k)
                        || word.ends_with(k)
                        || (word.len() >= 4 && k.starts_with(word))
                        || matches!((k, word), ("float", "f64" | "f32") | ("string", "str"))
                })
            })
            .count();
        let resolver = resolving
            && name
                .split_whitespace()
                .any(|w| w.starts_with("resolv") || w.starts_with("disambigu"));
        let weight = if resolver { 3.0 } else { 0.0 }
            + hits as f32
            + keywords.get(&row[0]).copied().unwrap_or_default();
        let (best, spans) = files.entry(file).or_insert_with(|| (0.0_f32, Vec::new()));
        *best = best.max(weight);
        spans.push((row, hits, resolver));
    }
    let mut files: Vec<_> = files
        .into_iter()
        .filter(|(_, (score, _))| *score > 0.0)
        .collect();
    files.sort_by(|(a, (x, _)), (b, (y, _))| y.total_cmp(x).then(a.cmp(b)));
    let Ok(root) = root.canonicalize() else {
        return HashMap::new();
    };
    let mut candidates = Vec::new();
    for (file, (_, spans)) in files.into_iter().take(12) {
        let Some(mut source) = read_source(&root, file) else {
            continue;
        };
        source.make_ascii_lowercase();
        let lines: Vec<_> = source.lines().collect();
        for (row, hits, resolver) in spans {
            let (Ok(start), Ok(end)) = (row[5].parse::<usize>(), row[6].parse::<usize>()) else {
                continue;
            };
            if start == 0 || end < start || end > lines.len() {
                continue;
            }
            let body = &lines[start - 1..end];

            if resolver
                && body
                    .iter()
                    .any(|line| line.contains("ambig") || line.contains("overload"))
            {
                let signals = ["ambig", "overload", "scope", "candidate", "unique"]
                    .iter()
                    .filter(|&&word| body.iter().any(|l| l.contains(word)))
                    .count();
                if signals >= 2 {
                    candidates.push((12 + signals * 4, body.len(), row[0].as_str(), false));
                    continue;
                }
            }
            if body.len() > 65 {
                continue;
            }
            let file_lower = file.to_ascii_lowercase();
            let support = keys
                .iter()
                .filter(|&&k| file_lower.contains(k) || body.iter().any(|line| line.contains(k)))
                .count();
            // Prefer event handlers that construct an error over generic forwarding callbacks.
            if file.ends_with(".js") && row[2] == "Function" {
                let name = row[1].to_ascii_lowercase();
                if name
                    .strip_prefix("on")
                    .is_some_and(|event| keys.iter().any(|k| k.len() >= 5 && event.starts_with(k)))
                    && body.iter().any(|line| line.contains("callback("))
                    && body.iter().any(|line| line.contains("new error("))
                {
                    candidates.push((support * 2 + 12, body.len(), row[0].as_str(), false));
                    continue;
                }
            }
            if support < 2 && hits < 2 {
                continue;
            }
            let pairs = compounds
                .iter()
                .filter(|pair| body.iter().any(|line| line.contains(pair.as_str())))
                .count();
            if hits == 0 && pairs == 0 && support < 3 {
                continue;
            }
            // Prefer conversions producing the requested type over visitors accepting it.
            let converts =
                conversion && hits > 0 && (row[1].starts_with("as_") || row[1].starts_with("to_"));
            let doc = row[4].to_lowercase();
            let corroborated = keys
                .iter()
                .filter(|&&k| doc.contains(k) && body.iter().any(|line| line.contains(k)))
                .count();
            let exact = compounds
                .iter()
                .any(|pair| row[1].eq_ignore_ascii_case(pair));
            // A generic hybrid score can normalize to 1.0 even without a single
            // matching identifier. Prefer a named operation corroborated by its source.
            let name = row[1].to_ascii_lowercase();
            let script = file.ends_with(".js") || file.ends_with(".ts");
            let in_module = script && keys.iter().any(|k| k.len() >= 4 && file_lower.contains(k));
            let named = script
                && name.len() >= 4
                && terms.contains(&name.as_str())
                && (terms.first() == Some(&name.as_str())
                    || (hits > 0 && support >= 3 && in_module))
                && !matches!(name.as_str(), "default" | "handler" | "handle");
            let full_name = name.replace('_', "");
            let phrase = name.contains('_') && compounds.contains(&full_name);
            let relevance = support * 2
                + hits * 3
                + pairs * 5
                + corroborated
                + usize::from(named) * 5
                + usize::from(in_module) * 3
                + usize::from(phrase) * 5
                + usize::from(converts || exact) * 5;
            let strong = (named && support >= 2)
                || (phrase && hits >= 2)
                || (in_module && support >= 3 && body.len() <= 24 && name != "default");
            candidates.push((relevance, body.len(), row[0].as_str(), converts || strong));
        }
    }
    candidates.sort_unstable_by_key(|&(score, len, id, _)| (std::cmp::Reverse(score), len, id));
    candidates
        .into_iter()
        .take(2)
        .enumerate()
        // Keep exact symbol lookups ahead of inferred body matches.
        .map(|(i, (_, _, id, strong))| {
            let floor = match (i, strong) {
                (0, true) => 1.0,
                (0, false) => 0.988,
                _ => 0.958,
            };
            (id, floor)
        })
        .collect()
}

fn read_source(root: &Path, file: &str) -> Option<String> {
    let path = root.join(file).canonicalize().ok()?;
    if !path.starts_with(root) {
        return None;
    }
    let meta = path.metadata().ok()?;
    if !meta.is_file() || meta.len() > 512 * 1024 {
        return None;
    }
    std::fs::read_to_string(path).ok()
}

#[derive(Clone)]
pub(super) struct Target {
    root: PathBuf,
    row: Vec<String>,
}

// An edge alone is insufficient: a forwarder must visibly invoke a relevant helper.
pub(super) fn delegate<'a>(
    root: &Path,
    caller: &[String],
    body: &str,
    terms: &[&str],
    callees: impl Iterator<Item = &'a Vec<String>>,
) -> Option<Target> {
    let short = body.lines().count() <= 10;
    let named = short
        && terms
            .iter()
            .any(|term| caller[1].eq_ignore_ascii_case(term));
    let mut choices = callees.filter(|row| {
        let name = &row[1];
        let same = name == &caller[1];
        row[0] != caller[0]
            && matches!(row[2].as_str(), "Method" | "Function")
            && !auxiliary(&row[3])
            && !name.starts_with("test_")
            && (same
                || named
                    && body.lines().any(|line| {
                        let line = line.trim_start();
                        line.starts_with(&format!("return {name}("))
                            || line.contains(&format!(": return {name}("))
                            || line.contains(&format!("=> {name}("))
                    })
                || short
                    && terms.iter().any(|t| {
                        let key = stem(t);
                        key.len() >= 3 && name.to_lowercase().contains(key)
                    }))
            && body.matches(&format!("{name}(")).count() > usize::from(same)
    });
    let row = choices.next()?;
    if choices.next().is_some() {
        return None;
    }
    Some(Target {
        root: root.to_owned(),
        row: row.clone(),
    })
}

// A macro can hide the call edge for the value being matched. Only follow
// an explicit receiver in the same indexed scope, never a global name match.
pub(super) fn branch_input(
    root: &Path,
    caller: &[String],
    body: &str,
    rows: &HashMap<&str, &Vec<String>>,
) -> Option<Target> {
    if body.lines().count() > 10 || auxiliary(&caller[3]) {
        return None;
    }
    let mut branches = body
        .lines()
        .filter_map(|l| l.trim_start().strip_prefix("match "));
    let expression = branches.next()?;
    if branches.next().is_some() {
        return None;
    }
    let expression = expression
        .split_once("!(")
        .map_or(expression, |(_, tail)| tail);
    let (method, _) = expression.strip_prefix("self.")?.split_once('(')?;
    let (scope, _) = caller[0].rsplit_once("::")?;
    let row = *rows.get(format!("{scope}::{method}").as_str())?;
    (row[0] != caller[0] && row[1] == method && row[2] == "Method" && row[3] == caller[3]).then(
        || Target {
            root: root.to_owned(),
            row: row.clone(),
        },
    )
}

// Property reads often have no call edge. Require a visible receiver and
// a complete identifier, so reading this.keys never implies this.key.
fn reads_getter(caller: &ScoredItem, getter: &ScoredItem) -> bool {
    let Some((file, name)) = getter.id.rsplit_once("::") else {
        return false;
    };
    if caller.id.rsplit_once("::").map(|p| p.0) != Some(file)
        || !getter.rendered_text.contains(&format!("get {name}()"))
    {
        return false;
    }
    caller
        .rendered_text
        .lines()
        .filter(|l| !l.trim_start().starts_with("//"))
        .any(|l| {
            l.split("this.").skip(1).any(|s| {
                s.strip_prefix(name).is_some_and(|tail| {
                    !tail.starts_with(|c: char| c.is_alphanumeric() || matches!(c, '_' | '$' | '('))
                })
            })
        })
}

// For exact implementation queries, prefer an observed call and its
// implementation to a similarly named type, stub or neighboring method.
fn focus_implementation(items: &mut Vec<ScoredItem>) {
    let Some(first) = items.first() else { return };
    if first.score < 0.98 || items.len() < 3 {
        return;
    }
    let Some((file, symbol)) = first.id.split_once("::") else {
        return;
    };
    let Some(detail) = &first.detail else { return };
    let name = symbol.rsplit("::").next().unwrap_or(symbol);
    let lead = &first.rendered_text[detail.body.clone()];
    if file.ends_with(".py") && lead.contains(&format!("def {name}(")) {
        let call = format!("self.{name}(");
        let mut callers = items.iter().enumerate().skip(1).filter(|(_, i)| {
            i.id.rsplit_once("::").map(|p| p.0) == first.id.rsplit_once("::").map(|p| p.0)
                && i.detail.as_ref().is_some_and(|d| {
                    i.rendered_text[d.body.clone()]
                        .lines()
                        .any(|l| l.contains(&call) && !l.trim_start().starts_with('#'))
                })
        });
        if let Some((i, _)) = callers.next() {
            if callers.next().is_none() {
                items.swap(1, i);
                items.truncate(2);
            }
        } else if first.rendered_text.contains("Kind: Function")
            && items.iter().skip(1).any(|i| {
                i.id.rsplit("::").next() == Some(name)
                    && i.id.split_once("::").map(|p| p.0) == Some(file)
                    && i.rendered_text.contains("Kind: Method")
                    && i.rendered_text.matches(&format!("{name}(")).count() > 1
            })
        {
            if lead.contains("hasattr(") && lead.contains(".__") {
                items.truncate(1);
                return;
            }
            // Keep the named function ahead of homonymous wrappers. A
            // protocol declaration with an ellipsis has no implementation.
            let file = file.to_owned();
            let name = name.to_owned();
            items.retain(|i| {
                let duplicate = i.id.rsplit("::").next() == Some(name.as_str())
                    && i.id.split_once("::").map(|p| p.0) == Some(file.as_str())
                    && i.rendered_text.contains("Kind: Method")
                    && i.rendered_text.matches(&format!("{name}(")).count() > 1;
                !duplicate
                    && !i
                        .rendered_text
                        .lines()
                        .any(|l| l.trim_start().starts_with("def ") && l.ends_with(": ..."))
            });
        }
    } else if file.ends_with(".rs") {
        if let Some(target) = detail
            .follow_up
            .as_ref()
            .filter(|_| lead.lines().any(|l| l.trim_start().starts_with("match ")))
        {
            if let Some(i) = items
                .iter()
                .position(|it| it.id == target.row[0])
                .filter(|&i| i > 0)
            {
                items.swap(1, i);
                items.truncate(2);
                // The actual branch and helper supersede inferred edges on ambiguous names.
                for item in items {
                    if let Some(d) = &item.detail {
                        item.rendered_text.truncate(d.body.end);
                        item.rendered_text.push('\n');
                    }
                }
            }
        } else if first.rendered_text.contains("Doc: #[test]\n") && lead.contains("pub fn ") {
            // Ignore an attribute carried over from a neighboring example.
            let first = &mut items[0];
            if let Some(d) = &mut first.detail {
                if first.rendered_text[d.body.start..d.body.start + d.doc_bytes].trim()
                    == "Doc: #[test]"
                {
                    first
                        .rendered_text
                        .replace_range(d.body.start..d.body.start + d.doc_bytes, "");
                    d.body.end -= d.doc_bytes;
                    d.doc_bytes = 0;
                    if first.rendered_text.contains("return Ok(")
                        && first.rendered_text.contains("if !")
                    {
                        items.truncate(1);
                    }
                }
            }
        }
    }
}

// Show the branch named in the question without unrelated fallback paths.
pub(super) fn conditional_excerpt(query: &str, items: &mut Vec<ScoredItem>) -> bool {
    let Some(first) = items.first() else {
        return false;
    };
    let Some(d) = &first.detail else { return false };
    let Some((file, _)) = first.id.split_once("::") else {
        return false;
    };
    if first.score < 0.98 || !(file.ends_with(".py") || file.ends_with(".rs")) {
        return false;
    }
    let body = &first.rendered_text[d.body.start + d.doc_bytes..d.body.end];
    let Some(code) = body
        .strip_prefix("```\n")
        .and_then(|s| s.strip_suffix("\n```\n"))
    else {
        return false;
    };
    let mut words = query.split(|c: char| !c.is_alphanumeric() && c != '_');
    let snippet = if file.ends_with(".py") {
        let Some(attr) = words.find(|w| w.starts_with("__") && w.ends_with("__") && w.len() > 4)
        else {
            return false;
        };
        let Some(signature) = code
            .lines()
            .next()
            .filter(|l| l.trim_start().starts_with("def ") && l.ends_with(':'))
        else {
            return false;
        };
        if signature.trim_start().starts_with(&format!("def {attr}(")) {
            // Preserve an early size/value check before an unrelated mutation path.
            if !words.any(|w| matches!(w, "exceeds" | "above" | "larger" | "greater")) {
                return false;
            }
            let Some((prefix, rest)) = code.split_once("\n        if ") else {
                return false;
            };
            let Some((guard, rest)) = rest.split_once(":\n            raise ") else {
                return false;
            };
            if !guard.contains(" > ")
                || guard.contains('\n')
                || prefix.lines().skip(1).any(|l| !l.contains(" = "))
            {
                return false;
            }
            let Some(raise) = rest.lines().next().filter(|s| s.ends_with(')')) else {
                return false;
            };
            format!("{prefix}\n        if {guard}:\n            raise {raise}")
        } else {
            let mut lines = code
                .lines()
                .skip_while(|l| !l.trim_start().starts_with("if hasattr(") || !l.contains(attr));
            let Some(guard) = lines.next() else {
                return false;
            };
            let Some(ret) = lines.next().filter(|l| {
                l.trim_start().starts_with("return ")
                    && l.contains(&format!(".{attr}("))
                    && l.trim_end().ends_with(')')
            }) else {
                return false;
            };
            format!("{signature}\n    ...\n{guard}\n{ret}")
        }
    } else {
        // If an early return is guarded by the opposite flag, retain the
        // common read and the positive branch that consumes its result.
        if !words.any(|w| matches!(w, "avoid" | "skip" | "exclude")) {
            return false;
        }
        let Some((signature, rest)) = code.split_once(" {\n") else {
            return false;
        };
        let Some((early, tail)) = rest.split_once("\n        }\n        let ") else {
            return false;
        };
        if !early.trim_start().starts_with("if !")
            || !early.contains("return ")
            || !early.split('!').skip(1).any(|s| {
                let flag = s.split_whitespace().next().unwrap_or_default();
                flag.contains('.') && tail.contains(&format!("if {flag} {{"))
            })
        {
            return false;
        }
        let statements = tail
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        format!("{signature} {{\n        ...\n        let {statements}")
    };
    if snippet.len() >= code.len() {
        return false;
    }
    let selected = ScoredItem {
        rendered_text: format!(
            "{}```\n{snippet}\n```\n\n",
            &first.rendered_text[..d.body.start]
        ),
        detail: None,
        ..first.clone()
    };
    items.clear();
    items.push(selected);
    true
}

// When a getter reads a bounded collection, cite the guard and slice together.
pub(super) fn collection_limit(query: &str, items: &mut Vec<ScoredItem>) -> bool {
    let Some(first) = items.first() else {
        return false;
    };
    if !first.id.contains(".js::")
        || first.score < 0.94
        || !first.rendered_text.contains("get ")
        || !query.split(|c: char| !c.is_alphanumeric()).any(|w| {
            matches!(
                w.to_ascii_lowercase().as_str(),
                "limit" | "limits" | "limited" | "maximum" | "bounded"
            )
        })
    {
        return false;
    }
    let mut matches = items
        .iter()
        .skip(1)
        .filter(|i| reads_getter(first, i) && i.rendered_text.contains(".slice("));
    let Some(item) = matches.next() else {
        return false;
    };
    let Some(d) = &item.detail else { return false };
    let Some((file, _)) = item.id.split_once("::") else {
        return false;
    };
    let source = &item.rendered_text[d.body.start + d.doc_bytes..d.body.end];
    let Some((_, body)) = source.split_once("{\n") else {
        return false;
    };
    let Some((guard, _)) = body.split_once("return ") else {
        return false;
    };
    if matches.next().is_some()
        || !guard.contains("if (")
        || !guard.contains(".slice(")
        || guard.len() > 512
    {
        return false;
    }
    let mut selected = item.clone();
    selected.rendered_text = format!("{file}:{}\n{}", d.start_line, guard.trim());
    selected.detail = None;
    items.clear();
    items.push(selected);
    true
}

// Trace a cached first element through the producing getter's empty-list branch.
fn cached_fallback(producer: &ScoredItem, consumer: &ScoredItem) -> Option<String> {
    if !reads_getter(consumer, producer) {
        return None;
    }
    let (file, field) = producer.id.rsplit_once("::")?;
    let src = |item: &ScoredItem| {
        item.detail
            .as_ref()
            .map(|d| d.body.start + d.doc_bytes..d.body.end)
    };
    let a = &producer.rendered_text[src(producer)?];
    let b = &consumer.rendered_text[src(consumer)?];
    let binding = format!("let {field} = ");
    let (condition, rest) = a.split_once(&binding)?.1.split_once('?')?;
    let condition = condition.trim();
    let (yes, rest) = rest.split_once(": [];")?;
    if !condition.contains(" && ")
        || condition.contains('\n')
        || yes.contains(':')
        || !rest.contains(&format!("return {field};"))
    {
        return None;
    }
    let mut lines = b.lines().map(str::trim);
    let key = lines.find_map(|s| s.strip_prefix("if (!")?.strip_suffix(") {"))?;
    let expr = lines
        .next()?
        .strip_prefix(&format!("{key} = "))?
        .strip_suffix(';')?;
    if !key.starts_with("this[")
        || !key.ends_with(']')
        || !expr.starts_with(&format!("this.{field}[0] || "))
        || lines.next()? != "}"
        || lines.next()? != format!("return {key};")
    {
        return None;
    }
    Some(format!("{file}:{}\nCached in {key}\nFallback order: {expr}\n{file}:{}\nthis.{field} requires {condition}; otherwise []", consumer.detail.as_ref()?.start_line,producer.detail.as_ref()?.start_line))
}

// A dense JS graph can return several full middleware bodies for one action.
// Keep the lead implementation and prefer nearby evidence within its size.
fn compact_javascript(items: &mut Vec<ScoredItem>) {
    let Some(first) = items.first() else { return };
    let file = first.id.split("::").next().unwrap_or_default();
    if items.len() < 3 || first.score < 0.94 || !file.ends_with(".js") || auxiliary(file) {
        return;
    }
    let Some(detail) = &first.detail else { return };
    if detail.body.len() <= detail.doc_bytes {
        return;
    }
    let mut space = (detail.body.len() - detail.doc_bytes).clamp(768, 2048);
    let exact = first.score >= 1.0;
    let getter = if first.rendered_text.contains("get ") {
        items
            .iter()
            .skip(1)
            .find(|i| reads_getter(first, i) || reads_getter(i, first))
            .map(|i| i.id.clone())
    } else {
        None
    };
    let mut lead = true;
    items.retain_mut(|item| {
        let Some(detail) = &mut item.detail else {
            return true;
        };
        let text = &mut item.rendered_text;
        let start = detail.body.start;
        let code = start + detail.doc_bytes;
        if item
            .id
            .split("::")
            .next()
            .is_some_and(|f| f.ends_with(".js"))
            && detail.doc_bytes > 0
            && text[code..detail.body.end].starts_with("```")
        {
            text.replace_range(start..code, "");
            detail.body.end -= detail.doc_bytes;
            detail.doc_bytes = 0;
        }
        if lead {
            lead = false;
            return true;
        }
        if let Some(id) = &getter {
            return item.id == *id && text.len() <= space;
        }
        // Event subscriptions do not require a direct call from the wrapper.
        let callback = item
            .id
            .rsplit("::")
            .next()
            .is_some_and(|name| name.starts_with("on"))
            && text[detail.body.clone()].contains("callback(");
        if text.len() > space || (!detail.linked && (item.score < 0.94 || (exact && !callback))) {
            return false;
        }
        space -= text.len();
        true
    });
    if getter.is_some() && items.len() == 2 {
        if let Some(summary) = cached_fallback(&items[0], &items[1]) {
            items.remove(0);
            items[0].rendered_text = summary;
            items[0].detail = None;
        }
    }
}

// Read at most one additional span, after diversity selection, without displacing the first hit.
// A heading by itself is not evidence. Recheck the indexed line before
// selecting its section, and require coverage of every named API in the query.
pub(super) fn verify_sections(path: &str, query: &str, items: &mut Vec<ScoredItem>) -> bool {
    let names: Vec<_> = query
        .split(|c: char| !c.is_alphanumeric() && c != '_')
        .filter(|s| s.starts_with(char::is_lowercase) && s.contains(char::is_uppercase))
        .collect();
    if names.is_empty() || names.len() > 3 || !items.iter().any(|i| i.id.contains(".md::")) {
        return false;
    }
    let Ok(root) = Path::new(path).canonicalize() else {
        return false;
    };
    let mut verified = Vec::new();
    for name in names {
        let mut candidates = items.iter().filter_map(|item| {
            let (file, title) = item.id.split_once("::")?;
            let member = title.trim_end_matches("()").rsplit('.').next()?;
            (file.ends_with(".md") && member == name).then_some((file, title, item))
        });
        let Some((file, title, item)) = candidates.next() else {
            return false;
        };
        if candidates.next().is_some()
            || items.iter().any(|i| {
                i.id.ends_with(&format!("::{name}")) && i.rendered_text.contains("Kind: Function")
            })
        {
            return false;
        }
        let Some(detail) = &item.detail else {
            return false;
        };
        let Some(text) = read_source(&root, file) else {
            return false;
        };
        let mut lines = text.lines().skip(detail.start_line.saturating_sub(1));
        let Some(heading) = lines.next() else {
            return false;
        };
        if !heading.starts_with('#') || heading.trim_start_matches('#').trim() != title {
            return false;
        }
        let body = lines
            .take_while(|s| !s.starts_with('#'))
            .take(17)
            .collect::<Vec<_>>();
        if body.len() > 16 {
            return false;
        }
        let passage = body.join("\n");
        let passage = passage.trim();
        if passage.is_empty() || passage.contains("```") || item.rendered_text.contains(passage) {
            return false;
        }
        verified.push(ScoredItem {
            rendered_text: format!("#### {file}:{} {title}\n{passage}\n\n", detail.start_line),
            detail: None,
            ..item.clone()
        });
    }
    let cost = |items: &[ScoredItem]| items.iter().map(|i| i.rendered_text.len()).sum::<usize>();
    if cost(&verified) * 4 > cost(items) * 3 {
        return false;
    }
    *items = verified;
    true
}

pub(super) fn complete(items: &mut Vec<ScoredItem>) -> bool {
    focus_implementation(items);
    compact_javascript(items);
    if !replace_dependency(items) {
        return false;
    }
    focus_implementation(items);
    true
}

// Reuse only the bytes and slots occupied by lower-ranked evidence.
pub(super) fn replace_dependency(items: &mut Vec<ScoredItem>) -> bool {
    let Some((index, target)) = items
        .iter()
        .enumerate()
        .filter(|(_, item)| item.source_type == SourceType::Code)
        .take(2)
        .find_map(|(i, item)| {
            let target = item.detail.as_ref()?.follow_up.as_ref()?;
            (!items.iter().any(|x| x.id == target.row[0])).then_some((i, target))
        })
    else {
        return false;
    };
    let slots = (index + 1..items.len())
        .rev()
        .filter(|&j| items[j].source_type == SourceType::Code && items[j].score < 1.0)
        .collect::<Vec<_>>()
        .into_iter();
    let available: usize = slots.clone().map(|j| items[j].rendered_text.len()).sum();
    if available == 0 {
        return false;
    };
    let row = &target.row;
    let (Ok(start), Ok(end)) = (row[5].parse::<usize>(), row[6].parse::<usize>()) else {
        return false;
    };
    if start == 0 || end < start || end - start >= 80 {
        return false;
    }
    let Ok(root) = target.root.canonicalize() else {
        return false;
    };
    let Some(source) = read_source(&root, &row[3]) else {
        return false;
    };
    let lines: Vec<_> = source
        .lines()
        .skip(start - 1)
        .take(end - start + 1)
        .collect();
    if lines.len() != end - start + 1 {
        return false;
    }
    let mut text = format!(
        "#### {}::{} (score: {:.3})\nKind: {} | Lines: {}-{}\n",
        row[3], row[1], items[index].score, row[2], start, end
    );
    let begin = text.len();
    text.push_str(&format!("```\n{}\n```\n", lines.join("\n")));
    if text.len() >= available.min(4096) {
        return false;
    }
    let body = begin..text.len();
    text.push('\n');
    let item = ScoredItem {
        id: row[0].clone(),
        source_type: SourceType::Code,
        score: items[index].score,
        rendered_text: text,
        detail: Some(CodeDetail {
            body,
            linked: true,
            doc_bytes: 0,
            start_line: start,
            follow_up: None,
        }),
    };
    // Use the lowest-ranked slot that fits, or reclaim multiple tail slots.
    if let Some(j) = slots
        .clone()
        .find(|&j| items[j].rendered_text.len() >= item.rendered_text.len())
    {
        items[j] = item;
    } else {
        let mut needed = item.rendered_text.len();
        for j in slots {
            needed = needed.saturating_sub(items.remove(j).rendered_text.len());
            if needed == 0 {
                break;
            }
        }
        items.push(item);
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn focuses_on_direct_caller_in_same_class_only() {
        let snippet = |id: &str, body: &str| ScoredItem {
            id: format!("app.py::{id}"),
            score: 1.0,
            source_type: SourceType::Code,
            detail: Some(CodeDetail {
                body: 0..body.len(),
                linked: false,
                doc_bytes: 0,
                start_line: 1,
                follow_up: None,
            }),
            rendered_text: body.into(),
        };
        let mut items = vec![
            snippet("Worker::work", "def work(self): return True"),
            snippet("Other::run", "def run(self): return self.work()"),
            snippet("Worker::start", "def start(self): return self.work()"),
        ];
        focus_implementation(&mut items);
        assert_eq!(items.len(), 2);
        assert_eq!(items[1].id, "app.py::Worker::start");
    }

    #[test]
    fn protocol_excerpt_requires_a_named_guard_and_call() {
        let body="```\ndef wrap(value):\n    # Some unrelated implementation details\n    if hasattr(value, \"__bytes__\"):\n        return Blob(value.__bytes__())\n    return None\n```\n";
        let mut v = vec![ScoredItem {
            id: "a.py::wrap".into(),
            score: 1.0,
            source_type: SourceType::Code,
            rendered_text: body.into(),
            detail: Some(CodeDetail {
                body: 0..body.len(),
                linked: false,
                doc_bytes: 0,
                start_line: 1,
                follow_up: None,
            }),
        }];
        assert!(!conditional_excerpt("What does __repr__ do?", &mut v));
        assert!(conditional_excerpt("What if __bytes__ exists?", &mut v));
        assert!(v[0]
            .rendered_text
            .contains("return Blob(value.__bytes__())"));
        assert!(!v[0].rendered_text.contains("return None"));
    }

    #[test]
    fn oversize_excerpt_stops_before_unrelated_mutations() {
        let body="```\n    def __put__(self, value):\n        size = len(value)\n        if size > maxsize:\n            raise ValueError(size)\n        self.store(value)\n```\n";
        let mut v = vec![ScoredItem {
            id: "a.py::__put__".into(),
            score: 1.0,
            source_type: SourceType::Code,
            rendered_text: body.into(),
            detail: Some(CodeDetail {
                body: 0..body.len(),
                linked: false,
                doc_bytes: 0,
                start_line: 1,
                follow_up: None,
            }),
        }];
        assert!(!conditional_excerpt("What does __put__ store?", &mut v));
        assert!(conditional_excerpt(
            "What if __put__ exceeds a limit?",
            &mut v
        ));
        assert!(v[0].rendered_text.contains("raise ValueError"));
        assert!(!v[0].rendered_text.contains("self.store"));
    }

    #[test]
    fn preserves_getter_read_across_js_compaction() {
        let getter = |name: &str, body: &str| {
            let rendered_text = format!("get {name}() {{ return {body} }}");
            ScoredItem {
                id: format!("req.js::{name}"),
                score: 1.0,
                source_type: SourceType::Code,
                detail: Some(CodeDetail {
                    body: 0..rendered_text.len(),
                    linked: false,
                    doc_bytes: 0,
                    start_line: 1,
                    follow_up: None,
                }),
                rendered_text,
            }
        };
        let mut items = vec![
            getter("first", "this.keys[0]"),
            getter("key", "null"),
            getter("keys", "Object.keys(this.headers)"),
        ];
        compact_javascript(&mut items);
        assert_eq!(items.len(), 2);
        assert_eq!(items[1].id, "req.js::keys");
        items[1] = getter("keys", "null");
        items[1].rendered_text =
            "get keys() {\nif (max > 0) { keys = keys.slice(-max); }\nreturn keys; }".into();
        items[1].detail.as_mut().unwrap().body.end = items[1].rendered_text.len();
        assert!(!collection_limit("Where are keys read?", &mut items));
        assert!(collection_limit("How are keys limited?", &mut items));
        assert_eq!(
            items[0].rendered_text,
            "req.js:1\nif (max > 0) { keys = keys.slice(-max); }"
        );
    }

    #[test]
    fn verifies_the_section_and_rejects_stale_headings() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("guide.md");
        std::fs::write(
            &file,
            "### Task.isReady()\nOnly after startup.\n### Other\nDo not include.",
        )
        .unwrap();
        let item = ScoredItem {
            id: "guide.md::Task.isReady()".into(),
            source_type: SourceType::Code,
            rendered_text: "heading only ".repeat(16),
            score: 1.0,
            detail: Some(CodeDetail {
                body: 0..0,
                linked: false,
                doc_bytes: 0,
                start_line: 1,
                follow_up: None,
            }),
        };
        let mut items = vec![item.clone()];
        let path = root.path().to_str().unwrap();
        assert!(!verify_sections(path, "isReady and isStopped", &mut items));
        assert!(verify_sections(path, "When isReady?", &mut items));
        assert!(items[0].rendered_text.contains("Only after startup."));
        assert!(!items[0].rendered_text.contains("Do not include"));
        std::fs::write(file, "### Stale\nOther text").unwrap();
        assert!(!verify_sections(path, "When isReady?", &mut vec![item]));
    }

    #[test]
    fn named_operation_beats_generated_and_supporting_symbols() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("events.js"),
            "function emit() {\n if (!listener) return false;\n}\nfunction listenerCount() {\n return listeners.length;\n}").unwrap();
        let rows = [("emit", "1", "3"), ("listenerCount", "4", "6")].map(|(name, a, b)| {
            [name, name, "Function", "events.js", "", a, b]
                .map(String::from)
                .to_vec()
        });
        let scores = recover(dir.path(), &rows, &["emit", "listener"], &HashMap::new());
        assert_eq!(scores["emit"], 1.0);
        assert!(auxiliary("dist/vendor.js"));
        assert!(auxiliary("test-helpers/context.js"));
        assert!(!auxiliary("lib/distance.js"));
    }

    #[test]
    fn recovers_event_callback_from_its_name_and_body() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("socket.js"),
            "function onTimeout() {\n callback(new Error());\n}\nfunction onTimeoutStats() {\n callback(err);\n}").unwrap();
        let rows = [("onTimeout", "1", "3"), ("onTimeoutStats", "4", "6")].map(|(name, a, b)| {
            [name, name, "Function", "socket.js", "", a, b]
                .map(String::from)
                .to_vec()
        });
        let scores = recover(
            dir.path(),
            &rows,
            &["connection", "timeouts"],
            &HashMap::new(),
        );
        assert!(scores.contains_key("onTimeout"));
        assert!(!scores.contains_key("onTimeoutStats"));
    }

    #[test]
    fn compact_js_preserves_the_lead_and_a_short_link() {
        let snippet = |id: &str, len, linked| ScoredItem {
            id: format!("app.js::{id}"),
            source_type: SourceType::Code,
            score: if linked { 0.8 } else { 1.0 },
            rendered_text: format!("Doc: A\n```\n{}\n```\n", "x".repeat(len)),
            detail: Some(CodeDetail {
                body: 0..len + 16,
                linked,
                doc_bytes: 7,
                start_line: 1,
                follow_up: None,
            }),
        };
        let mut items = vec![
            snippet("run", 120, false),
            snippet("other", 90, false),
            snippet("large", 2500, true),
            snippet("end", 90, true),
        ];
        let mut handler = snippet("onClose", 90, false);
        handler.rendered_text.replace_range(11..20, "callback(");
        items.push(handler);
        compact_javascript(&mut items);
        assert_eq!(items[2].id, "app.js::onClose");
        assert_eq!(items.len(), 3);
        assert_eq!(items[0].id, "app.js::run");
        assert_eq!(items[1].id, "app.js::end");
        assert!(items[0].rendered_text.starts_with("```"));
        assert_eq!(
            items[0].detail.as_ref().unwrap().body.end,
            items[0].rendered_text.len()
        );
    }

    #[test]
    fn match_reads_the_local_selector_even_inside_a_macro() {
        let caller = ["input.rs::Reader::finish", "finish", "Method", "input.rs"].map(String::from);
        let local = ["input.rs::Reader::skip", "skip", "Method", "input.rs"]
            .map(String::from)
            .to_vec();
        let foreign = ["input.rs::Other::skip", "skip", "Method", "input.rs"]
            .map(String::from)
            .to_vec();
        let rows = HashMap::from([(local[0].as_str(), &local), (foreign[0].as_str(), &foreign)]);
        let select = |body| branch_input(Path::new("."), &caller, body, &rows);
        assert_eq!(select("match check!(self.skip()) {").unwrap().row, local);
        assert!(select("match other.skip() {").is_none());
        assert!(select("match self.unknown() {").is_none());
        assert!(select("match self.skip() {\nmatch self.again() {").is_none());
    }

    #[test]
    fn budgeted_forwarder_reclaims_a_lower_ranked_slot() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let mut args = serde_json::json!({
            "path":dir.path(), "query":"read_value", "sources":"code", "limit":2,
            "token_budget":180
        });
        std::fs::write(
            dir.path().join("api.py"),
            "def read_value(n):\n    return fetch_inner(n)\n\n\
             def fetch_inner(n): return n + 1\n\n\
             def read_value_cached(n):\n    return read_value(n) if n > 0 else False\n",
        )?;
        crate::tools::helpers::open_prism(&args)?.index()?;
        for source in ["code", "auto"] {
            args["sources"] = source.into();
            let output = super::super::tool_memory_context(&args)?;
            assert!(output.contains("#### api.py::read_value "), "{output}");
            assert!(
                output.contains("def fetch_inner(n): return n + 1"),
                "{output}"
            );
            assert!(!output.contains("def read_value_cached("), "{output}");
            assert!(output.len() <= 180 * 4);
        }
        Ok(())
    }

    #[test]
    fn follows_only_a_missing_implementation_once() {
        let dir = tempfile::tempdir().unwrap();
        let caller = ["entry", "entry", "Function", "api.py", "", "1", "2"]
            .map(String::from)
            .to_vec();
        let helper = [
            "helper",
            "validate_input",
            "Function",
            "impl.py",
            "",
            "1",
            "2",
        ]
        .map(String::from)
        .to_vec();
        let detect = |body| {
            delegate(
                dir.path(),
                &caller,
                body,
                &["validate", "input"],
                [&helper].into_iter(),
            )
        };
        assert!(detect("def entry(): return True").is_none());
        let mut items = ["entry", "other", "extra"]
            .map(|id| ScoredItem {
                id: id.to_string(),
                source_type: SourceType::Code,
                score: 0.9,
                rendered_text: "x".repeat(85),
                detail: None,
            })
            .to_vec();
        items[0].detail = Some(CodeDetail {
            body: 0..0,
            linked: false,
            doc_bytes: 0,
            start_line: 1,
            follow_up: detect("def entry(): return validate_input()"),
        });
        assert!(!complete(&mut items));
        std::fs::write(
            dir.path().join("impl.py"),
            "def validate_input():\n    return False\n",
        )
        .unwrap();
        let mut small = items[..2].to_vec();
        assert!(!complete(&mut small));
        assert_eq!(small[1].id, "other");
        let mut mixed = items.clone();
        mixed[2].source_type = SourceType::Session;
        assert!(!replace_dependency(&mut mixed));
        assert_eq!(mixed[2].id, "extra");
        mixed[2].source_type = SourceType::Code;
        mixed[2].score = 1.0;
        assert!(!replace_dependency(&mut mixed));
        assert!(complete(&mut items));
        assert_eq!(items.len(), 2);
        assert!(items[1].rendered_text.contains("return False"));
        assert!(!complete(&mut items));
        assert_eq!(items[0].id, "entry");
    }

    #[test]
    fn long_resolver_requires_evidence_of_ambiguity() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("bindings.rs"),
            format!(
                "fn resolve_names() {{\n{}// ambiguous overloads: skip the call\n}}",
                "    next();\n".repeat(90)
            ),
        )
        .unwrap();
        let rows = [[
            "resolver",
            "resolve_names",
            "Function",
            "bindings.rs",
            "",
            "1",
            "93",
        ]
        .map(String::from)
        .to_vec()];
        let search = |terms: &[&str]| recover(dir.path(), &rows, terms, &HashMap::new());
        assert!(search(&["symbol", "resolution", "ambiguous"]).contains_key("resolver"));
        assert!(search(&["symbol", "resolution"]).is_empty());
        std::fs::write(
            dir.path().join("bindings.rs"),
            "fn resolve_names() {\n".repeat(93),
        )
        .unwrap();
        assert!(search(&["symbol", "resolution", "ambiguous"]).is_empty());
    }

    #[test]
    fn conversion_prefers_output_over_visitor() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("decimal.rs"), "fn visit_f32(value: f32) {\n  input_float(value)\n}\nfn as_f32() -> f32 {\n  read_float()\n}").unwrap();
        let rows = [("visit_f32", "1", "3"), ("as_f32", "4", "6")].map(|(name, a, b)| {
            [name, name, "Method", "decimal.rs", "", a, b]
                .map(String::from)
                .to_vec()
        });
        let scores = recover(
            dir.path(),
            &rows,
            &["convert", "decimal", "value", "float"],
            &HashMap::new(),
        );
        assert!(scores["as_f32"] > scores["visit_f32"]);
    }

    #[test]
    fn short_identifier_suffix_beats_a_related_helper() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("lookup.go"),
            "func UserID() {\n    lookup()\n}\nfunc UserLookup() {\n    other()\n}",
        )
        .unwrap();
        let rows = [("UserID", "1", "3"), ("UserLookup", "4", "6")].map(|(name, a, b)| {
            [name, name, "Function", "lookup.go", "", a, b]
                .map(String::from)
                .to_vec()
        });
        let scores = recover(
            dir.path(),
            &rows,
            &["user", "id", "lookup"],
            &HashMap::new(),
        );
        assert!(scores["UserID"] > scores["UserLookup"]);
    }

    #[test]
    fn ignores_unindexed_text_and_missing_sources() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("decoder.rs"),
            "fn read() {\n   next();\n}\n// invalid delimiter",
        )
        .unwrap();
        let rows = ["decoder.rs", "missing.rs"].map(|file| {
            [file, "read", "Function", file, "", "1", "3"]
                .map(String::from)
                .to_vec()
        });
        assert!(recover(
            dir.path(),
            &rows,
            &["read", "invalid", "delimiter"],
            &HashMap::new()
        )
        .is_empty());
    }

    #[test]
    fn abbreviated_name_outranks_comment_only_overlap() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("schema.go"),
            "func columnConfig() {\n  return columns\n}\nfunc unrelated() {\n  return other\n}",
        )
        .unwrap();
        let rows = [
            ("columnConfig", "", "1", "3"),
            ("unrelated", "column configuration", "4", "6"),
        ]
        .map(|(name, doc, a, b)| {
            [name, name, "Function", "schema.go", doc, a, b]
                .map(String::from)
                .to_vec()
        });
        let scores = recover(
            dir.path(),
            &rows,
            &["column", "configuration"],
            &HashMap::new(),
        );
        assert!(scores.contains_key("columnConfig"));
        assert!(!scores.contains_key("unrelated"));
    }

    #[test]
    fn recovers_compound_error_in_method_body_only() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("reader.rs"),
            "fn finish() {\n    fail(InvalidDelimiter);\n}\nfn read() {\n    next();\n}\n",
        )
        .unwrap();
        let rows = [("finish", "1", "3"), ("read", "4", "6")].map(|(name, a, b)| {
            [name, name, "Function", "reader.rs", "", a, b]
                .map(String::from)
                .to_vec()
        });
        let hits = recover(
            dir.path(),
            &rows,
            &["read", "invalid", "delimiter"],
            &HashMap::new(),
        );
        assert!(hits.contains_key("finish"));
        assert!(!hits.contains_key("read"));
        assert!(auxiliary("packages/a/test/loader.js"));
        assert!(auxiliary("_examples/demo/main.go"));
        assert!(!auxiliary("src/contest/routes.go"));
    }
}
