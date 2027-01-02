use super::{ScoredItem, SourceType};
use anyhow::{Context, Result};
use infigraph_docs::search::hybrid_doc_search;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::Path;

fn terms(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !c.is_alphanumeric() && !matches!(c, '_' | '-'))
        .filter(|s| s.len() > 1 || s.starts_with(|c: char| c.is_ascii_digit()))
}

// Score a local passage instead of returning the beginning of a long chunk.
fn passage(text: &str, weights: &HashMap<&str, f32>) -> (f32, String) {
    let mut best = (0.0, String::new());
    let mut seen = HashSet::new();
    let mut score = |s: &str| {
        seen.clear();
        terms(s)
            .filter_map(|t| weights.get_key_value(t))
            .filter(|(key, _)| seen.insert(**key))
            .map(|(_, value)| *value)
            .sum::<f32>()
    };
    // Structured rows carry their column labels. Never join neighboring rows.
    for row in text.lines().filter(|l| l.contains(" | ")) {
        // A table header alone cannot establish a value.
        let lower = row.to_lowercase();
        let first_cell = lower
            .trim()
            .trim_start_matches('|')
            .split('|')
            .next()
            .unwrap_or("")
            .trim();
        let named_row =
            first_cell.contains('-') && terms(first_cell).any(|t| weights.contains_key(t));
        if !named_row && !row.contains(": ") && !row.chars().any(|c| c.is_ascii_digit()) {
            continue;
        }

        // Fixed-size chunks can flatten prose and a later Markdown table onto one line.
        if first_cell.split_whitespace().count() > 28 {
            continue;
        }
        let key = first_cell.split_once(": ").map_or(first_cell, |(_, v)| v);
        // Row keys are more discriminating than a caption or repeated column names.
        let value = score(&lower) + score(key) + if sufficient(row, weights) { 4.0 } else { 0.0 };
        if value > best.0 {
            best = (value, row.trim().to_string());
        }
    }
    let row_score = best.0;
    // A short field definition between tables can have separators on both sides.
    for line in text.lines().filter(|line| !line.contains(" | ")) {
        let lower = line.to_lowercase();
        let mut words = lower.split_whitespace();
        let Some(key) = words.next() else { continue };
        if key.contains('_')
            && weights.contains_key(key)
            && matches!(words.next(), Some("uses" | "occupies" | "is" | "contains"))
            && lower.chars().any(|c| c.is_ascii_digit())
            && lower.split_whitespace().count() <= 56
        {
            let value = score(&lower) + 1.6 * score(key);
            if value > best.0 {
                best = (value, line.trim().to_owned());
            }
        }
    }
    let words: Vec<_> = text.split_whitespace().collect();
    let lower: Vec<_> = words.iter().map(|s| s.to_lowercase()).collect();
    for (i, word) in lower.iter().enumerate() {
        if !terms(word).any(|t| weights.contains_key(t)) {
            continue;
        }
        let end = (i + 28).min(words.len());
        let window = &lower[i..end];
        if window.iter().any(|s| s == "|") {
            continue;
        }
        let span = window.join(" ");
        let mut value = score(&span);
        // Prefer a local definition over a cross-reference to the same identifier.
        if window
            .get(1)
            .is_some_and(|w| w.starts_with("(0x") || w.starts_with("(type="))
            || window.get(2).is_some_and(|w| w.starts_with("(type="))
            || window.first().is_some_and(|w| w.ends_with(':'))
        {
            value += score(word) * 1.6;
        }
        // A numbered section introducing the term is stronger than an incidental mention.
        if i > 0
            && window
                .iter()
                .filter(|w| w.ends_with('.') && w.starts_with(|c: char| c.is_ascii_digit()))
                .count()
                < 3
            && lower[i - 1].ends_with('.')
            && lower[i - 1].bytes().filter(|&b| b == b'.').count() >= 2
            && lower[i - 1]
                .bytes()
                .all(|b| b.is_ascii_digit() || b == b'.')
        {
            value += 2.0 * score(word);
        }
        // Prefer a normative error condition to a diagram or list of error names.
        if weights.contains_key("error") && span.contains("_error") {
            value += if window.iter().any(|w| w == "must") {
                5.0
            } else {
                1.5
            };
        }
        // Some PDF extractors insert a word break after a ligature.
        for pair in window.windows(2) {
            if pair[0].ends_with("fi") || pair[0].ends_with("fl") {
                if let Some(weight) = weights.get(pair.concat().as_str()) {
                    value += weight;
                }
            }
        }
        if value > best.0 {
            let start = i.saturating_sub(7);
            let size = if span.contains("(0x") || span.contains("(type=") {
                74
            } else {
                56
            };
            best = (value, words[start..(i + size).min(words.len())].join(" "));
        }
    }
    // When different tables reuse a key, use the caption to distinguish their rows.
    if row_score > 0.0 && best.0 == row_score {
        let context = text
            .lines()
            .filter(|line| !line.contains(" | "))
            .collect::<Vec<_>>()
            .join(" ");
        best.0 += score(&context.to_lowercase()).min(row_score) * 0.5;
    }
    best
}

// Keep short normative clauses together even when explanatory prose separates them.
fn requirements(text: &str, weights: &HashMap<&str, f32>) -> Option<(f32, String)> {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut clauses = Vec::new();
    let mut has_rule = false;
    for sentence in flat.split(". ") {
        if sentence.len() > 360 {
            continue;
        }
        let lower = sentence.to_lowercase();
        let matched: std::collections::BTreeSet<_> =
            terms(&lower).filter(|w| weights.contains_key(w)).collect();
        let rule = ["MUST ", "SHOULD ", "not permitted", "not allowed"]
            .iter()
            .any(|s| sentence.contains(s));
        if matched.len() >= if rule { 2 } else { 3 } {
            has_rule |= rule;
            let score = matched.into_iter().map(|w| weights[w]).sum::<f32>();
            let density = score / (sentence.split_whitespace().count() as f32).sqrt();
            clauses.push((density, score, sentence));
        }
    }
    if !has_rule {
        return None;
    }
    clauses.sort_by(|a, b| b.0.total_cmp(&a.0));
    let score = clauses.iter().take(2).map(|c| c.1).sum();
    let body = clauses
        .iter()
        .take(2)
        .map(|c| c.2)
        .collect::<Vec<_>>()
        .join(". ");
    Some((score, body))
}

// Use the explicit decimal equivalent when PDF text flattens a superscript.
fn decimal_equivalent(excerpt: &mut String) {
    for (at, _) in excerpt.match_indices(" (") {
        let Some(prev) = excerpt[..at].split_whitespace().next_back() else {
            continue;
        };
        let Some(exp) = prev.strip_prefix('2').and_then(|n| n.parse::<u32>().ok()) else {
            continue;
        };
        let Some((number, _)) = excerpt[at + 2..].split_once(')') else {
            continue;
        };
        let Ok(value) = number.replace(',', "").parse::<u64>() else {
            continue;
        };
        if exp >= 10 && 1u64.checked_shl(exp) == Some(value) {
            let start = excerpt[..at].trim_end().len() - prev.len();
            excerpt.remove(at + 2 + number.len());
            excerpt.replace_range(start..at + 2, "");
            return;
        }
    }
}

// PDF columns sometimes detach a field's value from its label. Require a
// matching identifier and corroborating detail in the same chunk.
fn field_evidence(text: &str, key: &str, weights: &HashMap<&str, f32>) -> Option<String> {
    let start = text
        .to_ascii_lowercase()
        .match_indices(key)
        .find(|(i, _)| {
            let boundary = |c: char| c.is_alphanumeric() || c == '_';
            !text[..*i].ends_with(boundary) && !text[*i + key.len()..].starts_with(boundary)
        })?
        .0;
    let tail = text.get(start..)?;
    let label = tail.get(..key.len())?;
    if let Some(name) = key.strip_suffix("_required") {
        let version = name.replacen('_', "/", 1).replace('_', ".");
        let (id, rest) = tail
            .strip_prefix(label)?
            .strip_prefix(" (")?
            .split_once("):")?;
        if id.starts_with("0x") && id.len() <= 8 {
            let line = rest
                .lines()
                .find(|s| s.to_lowercase().contains(&version) && s.contains("requires"))?;
            return Some(format!("{label} ({id}): {}", line.trim()));
        }
    }
    if !weights.contains_key("order") {
        return None;
    }
    let flat = tail
        .split_whitespace()
        .take(140)
        .collect::<Vec<_>>()
        .join(" ");
    let clauses: Vec<_> = flat.split(". ").collect();
    for pair in clauses.windows(2) {
        if weights.contains_key("range")
            && pair[0].contains("bytes")
            && pair[0].contains("0-")
            && pair[1].contains("endian")
        {
            return Some(format!("{label}: {}", pair.join(". ")));
        }
        if pair[0].contains("endian") && pair[1].starts_with("Value: 0x") && !pair[1].contains('?')
        {
            let prefix = text[..start].to_lowercase();
            if terms(&prefix)
                .any(|t| weights.contains_key(t) && !["value", "byte", "order", "use"].contains(&t))
            {
                return Some(format!("{label}: {}", pair.join(". ")));
            }
        }
    }
    None
}

fn pdf_evidence(text: &str, weights: &HashMap<&str, f32>) -> Option<String> {
    if weights.contains_key("registry") {
        return None;
    }
    if weights.keys().filter(|k| k.contains('_')).count() == 1 {
        for &key in weights.keys().filter(|k| k.contains('_')) {
            if let Some(body) = field_evidence(text, key, weights) {
                return Some(body);
            }
        }
    }
    let flat = text
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .replace("fi eld", "field");
    let sentences: Vec<_> = flat.split(". ").collect();
    let mut best = None;
    let mut high = 0;
    for pair in sentences.windows(2) {
        let span = pair.join(". ");
        if span.len() > 520 || span.contains(" | ") {
            continue;
        }
        let lc = span.to_lowercase();
        let found: HashSet<_> = terms(&lc).filter(|k| weights.contains_key(k)).collect();
        if found.len() < 3 || found.len() <= high {
            continue;
        }
        let compound = found.iter().any(|k| k.contains('-'));
        if compound && pair[1].contains("either ") && pair[1].contains(" or ") {
            if let Some((_, options)) = pair[1].split_once("respond with either ") {
                return Some(format!("respond with either {options}"));
            }
        }
        // Require an explicit bound or status. Two nearby normative sentences
        // alone do not imply that both parts of the question are answered.
        let concrete = ["less than ", "greater than ", "more than ", "longer than "]
            .iter()
            .any(|bound| lc.contains(bound))
            || lc.contains("status code");
        if concrete
            && !span.contains(" MAY ")
            && (compound || found.len() >= 5)
            && pair
                .iter()
                .all(|s| s.contains(" MUST ") || s.contains(" SHOULD "))
        {
            high = found.len();
            let body = span
                .split_once("; in particular, ")
                .map(|(_, s)| s)
                .filter(|s| s.contains(" MUST ") && s.contains(" SHOULD "))
                .unwrap_or(&span);
            best = Some(body.to_owned());
        }
    }
    if weights.contains_key("range") {
        let relevant: Vec<_> = sentences
            .iter()
            .filter(|s| {
                let l = s.to_lowercase();
                terms(&l)
                    .filter(|t| weights.contains_key(t))
                    .collect::<HashSet<_>>()
                    .len()
                    >= 3
            })
            .take(2)
            .copied()
            .collect();
        if relevant.len() == 2 && relevant.iter().any(|s| s.contains("range")) {
            let answer = relevant.join(". ");
            if answer.len() < 480 {
                return Some(answer);
            }
        }
    }
    best
}

fn status_clause(text: &str, key: &str) -> Option<String> {
    text.split("\n\n")
        .map(|p| p.split_whitespace().collect::<Vec<_>>().join(" "))
        .find(|p| {
            p.len() <= 300
                && p.contains(key)
                && (p.contains("indicates") || (p.contains("MUST") && p.contains("cache")))
        })
}

// Prefer a short, self-contained rule over scattered matches in a long chunk.
// A mention of a field is insufficient for a bounds or calculation question.
// Prefer a declaration only when both the subject and the requested rule match.
fn declaration(text: &str, query: &str) -> Option<String> {
    let bounds = query.contains("length");
    if !bounds && !query.contains("calculat") && !query.contains("comput") {
        return None;
    }
    let normalized = query.replace(['_', '-'], " ");
    for block in text.split("\n\n") {
        let Some((left, right)) = block.split_once(" = ") else {
            continue;
        };
        let mut fields = left.split_whitespace().rev();
        let Some(field) = fields.next() else { continue };
        let name = field.to_lowercase().replace(['_', '-'], " ");
        if !name.contains(' ') || !normalized.contains(&name) || block.len() > 380 {
            continue;
        }
        if bounds {
            if !right.contains("minimum length") || !right.contains("maximum length") {
                continue;
            }
        } else {
            let Some(method) = fields.next() else {
                continue;
            };
            if fields.next().is_some()
                || !terms(query).any(|w| w.eq_ignore_ascii_case(method))
                || !right.contains('(')
                || !right.trim_end().ends_with(')')
            {
                continue;
            }
        }
        return Some(block.split_whitespace().collect::<Vec<_>>().join(" "));
    }
    None
}

// Keep formal declarations with their qualifiers instead of isolated keyword windows.
fn specification(text: &str, query: &str, weights: &HashMap<&str, f32>) -> Option<String> {
    let has = |term: &str| weights.contains_key(term);
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if has("lowercase") || has("uppercase") {
        let case = if has("lowercase") {
            "lower case"
        } else {
            "upper case"
        };
        for (i, _) in flat.match_indices(" = ") {
            let key = flat[..i].split_whitespace().next_back()?;
            let definition = flat[i - key.len()..].split(". ").next()?;
            if definition.len() <= 260
                && definition.contains('"')
                && definition.to_lowercase().contains(case)
                && key.split('-').filter(|w| has(w)).count() >= 2
            {
                return Some(definition.to_owned());
            }
        }
    }
    let mut sentences = flat.split(". ");
    while let Some(sentence) = sentences.next() {
        if sentence.len() > 320 {
            continue;
        }
        let lc = sentence.to_lowercase();
        let matched: HashSet<_> = terms(&lc).filter(|w| has(w)).collect();
        if has("definition")
            && matched.len() >= 3
            && lc.contains(" neither ")
            && lc.contains(" nor ")
        {
            return Some(sentence.to_owned());
        }
        if has("header")
            && has("values")
            && lc.contains("header specifies")
            && lc.contains("list")
            && terms(&lc).any(|key| key.contains('-') && key.split('-').any(has))
        {
            return Some(sentence.replace("- ", "-"));
        }
        if has("differ")
            && query.split_whitespace().any(|token| {
                token.contains(':')
                    && token.contains(|c: char| c.is_ascii_digit())
                    && sentence.contains(token)
            })
        {
            let next = sentences.next()?;
            if next.starts_with("This differs") && next.len() < 220 {
                return Some(format!("{sentence}. {next}"));
            }
        }
    }
    None
}

fn complete_rule(text: &str, query: &str, weights: &HashMap<&str, f32>) -> Option<String> {
    let has = |term: &str| weights.contains_key(term);
    let overlap = |s: &str| {
        terms(&s.to_lowercase())
            .filter(|w| has(w))
            .collect::<HashSet<_>>()
            .len()
    };
    if has("default") && (has("parameter") || weights.keys().any(|k| k.contains('_'))) {
        let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
        let sentences: Vec<_> = flat.split(". ").collect();
        for (i, &definition) in sentences.iter().enumerate() {
            let lower = definition.to_lowercase();
            let Some(name) = terms(&lower).find(|w| {
                has(w)
                    && !matches!(
                        *w,
                        "parameter" | "value" | "default" | "type" | "range" | "http" | "priority"
                    )
            }) else {
                continue;
            };
            if !lower.contains("parameter value is") && !name.contains('_') {
                continue;
            }
            for &next in sentences.iter().skip(i + 1).take(2) {
                let lc = next.to_lowercase();
                if lc.contains("default")
                    && (lc.starts_with("the default is ")
                        || lc.starts_with("the default value is ")
                        || terms(&lc).any(|t| t == name))
                    && definition.len() + next.len() <= 390
                {
                    return Some(format!("{definition}. {next}"));
                }
            }
        }
    }
    // Prefer a statement of responsibility over a configuration table row.
    if has("who") {
        let setting = query
            .split_whitespace()
            .map(|w| w.trim_matches(|c: char| !c.is_alphanumeric()))
            .find(|w| w.matches('.').count() >= 2);
        for sentence in text.split(". ").flat_map(|s| s.split("\n\n")) {
            if sentence.len() <= 300
                && !sentence.contains('|')
                && sentence.split_whitespace().any(|w| {
                    w.matches('.').count() >= 2
                        && overlap(w) >= 2
                        && setting.is_none_or(|key| {
                            w.trim_matches(|c: char| !c.is_alphanumeric())
                                .eq_ignore_ascii_case(key)
                        })
                })
                && ((has("defines") && sentence.contains("defined")) || overlap(sentence) >= 5)
            {
                return Some(sentence.trim().to_owned());
            }
        }
    }
    if has("maximum") || has("minimum") {
        for block in text.split("\n\n") {
            let words = block.split_whitespace().collect::<Vec<_>>().join(" ");
            if words.len() <= 380
                && words.contains(" MUST ")
                && !words.contains('|')
                && words.chars().any(|c| c.is_ascii_digit())
                && overlap(&words) >= 4
                && (!has("alert") || words.contains("alert"))
                && (words.contains("exceed")
                    || words.contains("or less")
                    || words.contains("at least"))
            {
                return Some(words);
            }
        }
    }
    if has("type") && has("where") {
        let flat = text
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .replace("fi rst", "first");
        let mut sentences = flat.split(". ");
        let definition = sentences.find(|s| s.contains("(type=0x") && overlap(s) >= 3)?;
        let (label, _) = definition.split_once(" (type=")?;
        let name = label.split_whitespace().rev().nth(1)?;
        if !has(&name.to_lowercase()) {
            return None;
        }
        let rule = sentences
            .take(4)
            .find(|s| s.contains(name) && s.contains(" MUST ") && overlap(s) >= 4)?;
        let end = definition.find(')')?;
        return Some(format!("{}. {rule}", &definition[..=end]));
    }
    if has("status") && has("version") {
        let (heading, body) = text.split_once("\n\n")?;
        if heading
            .trim_start_matches('#')
            .trim()
            .eq_ignore_ascii_case("status")
        {
            let first = body.split(". ").next()?;
            if overlap(first) >= 3 && first.chars().any(|c| c.is_ascii_digit()) {
                // Keep the release label without the link target and separate coordinated facts.
                let label = first
                    .split_once("](")
                    .and_then(|(s, url)| url.ends_with(')').then(|| s.replace('[', "")))
                    .unwrap_or_else(|| first.to_owned());
                return Some(label.replace(" and ", "\n"));
            }
        }
    }
    if has("respectively") {
        let keys: Vec<_> = weights
            .keys()
            .filter(|s| s.contains('-'))
            .copied()
            .collect();
        if keys.len() != 2 {
            return None;
        }
        let mut parts = Vec::new();
        for clause in text.split(". ").flat_map(|s| s.split("\n\n")) {
            let lower = clause.to_lowercase();
            let mut matched = keys.iter().filter(|k| terms(&lower).any(|t| t == **k));
            if let (Some(key), None) = (matched.next(), matched.next()) {
                if parts.iter().any(|(k, _)| k == key) {
                    continue;
                }
                parts.push((*key, clause.split(", and ").next()?.trim()));
                if parts.len() == 2 && parts[0].1.len() + parts[1].1.len() <= 420 {
                    return Some(format!("{}. {}", parts[0].1, parts[1].1));
                }
            }
        }
    }
    None
}

// Use only passage content here. Headings, query echoes and paths are not evidence.
fn sufficient(text: &str, weights: &HashMap<&str, f32>) -> bool {
    let lower = text.to_lowercase();
    let found: HashSet<_> = terms(&lower).collect();
    let mut covered = 0.0;
    for (&word, &weight) in weights {
        if found.contains(word) {
            covered += weight;
        } else if word.starts_with("0x") || word.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
    }
    if text.contains(" | ") {
        return text.split(" | ").any(|cell| {
            let Some((_, value)) = cell.split_once(": ") else {
                return false;
            };
            let value = value.trim().to_lowercase();
            !value.starts_with("0x")
                && terms(&value).next().is_some()
                && terms(&value).all(|t| weights.contains_key(t))
        });
    }
    covered > 0.0 && covered >= 0.72 * weights.values().sum::<f32>()
}

pub(super) fn gather(
    args: &Value,
    path: &str,
    query: &str,
    limit: usize,
    code: &mut [ScoredItem],
    challenger: &mut super::learning::Challenger,
) -> Result<(Vec<ScoredItem>, bool)> {
    let index = super::super::docs::open_doc_index(args)?;
    let store = index.store().context("doc store not initialized")?;
    let search = |n| hybrid_doc_search(query, store, Path::new(path), n, 0.5);
    let hits = search(24)?;
    let lower = query.to_lowercase();
    let stop = "an and are as at be between by can do does each for from give how in is it its of on or that the this to what when which with you meaning correspond concerning";
    let mut weights: HashMap<_, _> = terms(&lower)
        .filter(|t| !stop.split_whitespace().any(|word| word == *t))
        .take(48)
        .map(|t| (t, 0.0f32))
        .collect();
    for hit in &hits {
        let text = hit.text.to_lowercase();
        let words: HashSet<_> = terms(&text).collect();
        for (word, df) in &mut weights {
            if words.contains(*word) {
                *df += 1.0
            }
        }
    }
    for (term, df) in &mut weights {
        let identifier = term.contains(['_', '-']) || term.chars().any(|c| c.is_ascii_digit());
        *df = (1.0 + (hits.len() as f32 + 1.0) / (*df + 1.0)).ln()
            * if identifier { 2.0 } else { 1.0 };
    }
    if weights.is_empty() {
        return Ok((Vec::new(), false));
    }
    let mut codes = weights
        .keys()
        .filter(|k| k.len() == 3 && k.bytes().all(|b| b.is_ascii_digit()));
    let status = codes
        .next()
        .filter(|_| {
            codes.next().is_none()
                && weights.contains_key("cache")
                && weights.contains_key("status")
        })
        .map(|code| format!(" {code} status code "));
    let mut expanded = false;
    let mut hits = hits;
    let mut out = Vec::new();
    let mut visited = HashSet::new();
    let mut focused = HashSet::new();
    for round in 0..2 {
        // A quoted default and its definition can lie in different chunks of one document.
        let mut meanings = HashMap::new();
        if weights.contains_key("default")
            && weights.contains_key("absent")
            && (weights.contains_key("indicate") || weights.contains_key("imply"))
        {
            for h in hits.iter().filter(|h| h.doc_file.ends_with(".txt")) {
                let flat = h.text.split_whitespace().collect::<Vec<_>>().join(" ");
                for line in flat.split(". ") {
                    if let Some((label, meaning)) = line.split_once(" indicates that ") {
                        if let Some(name) = label.split('"').nth(1).filter(|s| s.contains(':')) {
                            if meaning.len() < 160 {
                                meanings.insert(
                                    (h.doc_file.clone(), name.to_owned()),
                                    meaning.to_owned(),
                                );
                            }
                        }
                    }
                }
            }
        }
        for hit in hits.drain(..) {
            if !visited.insert(hit.chunk_id.clone()) {
                continue;
            }
            let (mut matched, mut excerpt) = passage(&hit.text, &weights);
            if let Some(rule) = declaration(&hit.text, &lower)
                .or_else(|| complete_rule(&hit.text, &lower, &weights))
            {
                matched += weights.values().sum::<f32>();
                focused.insert(hit.chunk_id.clone());
                excerpt = rule;
            } else if hit.doc_file.ends_with(".txt") {
                // Keep cross-chunk rules separately attributable to the requested code.
                let default = (!meanings.is_empty())
                    .then(|| {
                        let flat = hit.text.split_whitespace().collect::<Vec<_>>().join(" ");
                        let (before, _) = flat.split_once(" is the default value")?;
                        let name = before.rsplit('"').nth(1)?;
                        let meaning = meanings.get(&(hit.doc_file.clone(), name.to_owned()))?;
                        let label = before.rsplit_once("), ").map_or(before, |p| p.1);
                        (label.len() < 90 && label.contains(name)).then(|| {
                            format!("{label} is the default value. It indicates that {meaning}")
                        })
                    })
                    .flatten();
                if let Some(rule) = default.or_else(|| specification(&hit.text, &lower, &weights)) {
                    matched += weights.values().sum::<f32>();
                    focused.insert(hit.chunk_id.clone());
                    excerpt = rule;
                } else if let Some(body) = status
                    .as_ref()
                    .and_then(|key| status_clause(&hit.text, key))
                {
                    matched = 2.0 * weights.values().sum::<f32>();
                    excerpt = body;
                } else if let Some((value, clauses)) = requirements(&hit.text, &weights) {
                    matched = value.max(matched);
                    excerpt = clauses;
                }
            } else if hit.page.is_some() {
                if let Some(body) = pdf_evidence(&hit.text, &weights) {
                    excerpt = body;
                    matched += weights.values().sum::<f32>();
                    focused.insert(hit.chunk_id.clone());
                }
                if !code.is_empty() && weights.contains_key("status") {
                    if let Some((n, description)) = excerpt
                        .strip_prefix("Value: ")
                        .and_then(|row| row.split_once(" | Description: "))
                    {
                        excerpt = format!(
                            "{n} = {}",
                            description.split(" | ").next().unwrap_or_default()
                        );
                    }
                }
                if excerpt.contains("octets") {
                    decimal_equivalent(&mut excerpt);
                }
                // PDF windows can end halfway through a separate paragraph or footer.
                if let Some((body, tail)) = excerpt.rsplit_once(". ") {
                    if body.split_whitespace().count() >= 40
                        && !tail.ends_with('.')
                        && !tail.contains(['|', '='])
                        && !tail.chars().any(|c| c.is_ascii_digit())
                        && !terms(&tail.to_lowercase()).any(|w| weights.contains_key(w))
                    {
                        excerpt.truncate(body.len() + 1);
                    }
                }
            } else if !excerpt.starts_with('|') && excerpt.split_whitespace().count() >= 50 {
                // Stop at a sentence boundary once the scoring window is covered.
                if let Some((end, _)) = excerpt
                    .match_indices(". ")
                    .find(|(i, _)| excerpt[..*i].split_whitespace().count() >= 30)
                {
                    excerpt.truncate(end + 1);
                }
            }
            if excerpt.is_empty() || excerpt.contains(". . . . . .") {
                continue;
            }
            let mut location = hit.doc_file.clone();
            if let Some(page) = hit.page {
                location.push_str(&format!(" p.{page}"))
            } else if let Some(heading) = hit.heading.filter(|_| !location.ends_with(".txt")) {
                location.push_str(&format!(" > {heading}"))
            }
            challenger.consider(&lower, &hit.text, &hit.chunk_id, &hit.doc_file, &location);
            // A negative normalized cosine score must not erase an exact passage.
            let mut value = matched + hit.score.clamp(0.0, 1.0);
            if let Some(id) = symbol_match(&excerpt, code) {
                location.push_str(&format!(" → {id}"));
                value += 1.0;
            }
            out.push(ScoredItem {
                id: hit.chunk_id,
                source_type: SourceType::Document,
                score: value,
                detail: None,
                rendered_text: format!("#### {location}\n{excerpt}\n\n"),
            });
        }
        out.sort_by(|a, b| b.score.total_cmp(&a.score).then(a.id.cmp(&b.id)));
        if out.first().is_some_and(|item| {
            focused.contains(&item.id)
                || item
                    .rendered_text
                    .split_once('\n')
                    .is_some_and(|(_, body)| sufficient(body, &weights))
        }) {
            out.truncate(1);
            break;
        }
        if round == 0 {
            if visited.len() < 24 {
                break;
            }
            expanded = true;
            hits = search(48)?;
        }
    }
    if let Some(best) = out.first().map(|item| item.score) {
        let mut seen = HashSet::new();
        out.retain(|item| item.score >= best * 0.50 && seen.insert(item.rendered_text.clone()));
        out.truncate(limit.min(2));
        for (i, item) in out.iter_mut().enumerate() {
            item.score = if i == 0 {
                1.01
            } else {
                0.85 * item.score / best
            };
        }
    }
    Ok((out, expanded))
}

// Link only complete symbol mentions, with a unique candidate for an unqualified name.
fn symbol_match<'a>(text: &str, code: &'a mut [ScoredItem]) -> Option<&'a str> {
    let names: HashSet<_> = text
        .split(|c: char| !c.is_alphanumeric() && !matches!(c, '_' | ':'))
        .collect();
    let mut matches = code.iter().enumerate().filter(|(_, item)| {
        let Some((_, name)) = item.id.split_once("::") else {
            return false;
        };
        names.contains(name)
            && (name.contains("::")
                || name.contains('_')
                || name.chars().skip(1).any(char::is_uppercase))
    });
    let (idx, _) = matches.next()?;
    if matches.next().is_some() {
        return None;
    }
    code[idx].score = 1.0;
    Some(&code[idx].id)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn grammar_keeps_its_case_qualifier() {
        let weights = HashMap::from([("zone", 1.), ("offset", 1.), ("lowercase", 1.)]);
        let data = r#"zone-offset = "Z" NOTE: lower case is valid. End."#;
        assert!(specification(data, "", &weights)
            .unwrap()
            .contains("lower case"));
        assert!(specification("other = lower case.", "", &weights).is_none());
    }

    #[test]
    fn declaration_requires_the_named_field_and_method() {
        let data = "raw\n  item_id = input\n\nupper\n  item_id = uppercase(input)";
        assert!(declaration(data, "how is the upper item id computed?")
            .unwrap()
            .contains("uppercase(input)"));
        assert!(declaration(data, "how is the lower item id computed?").is_none());
        let bounds = "item_name = text with minimum length 3 and maximum length 8.";
        assert!(declaration(bounds, "length of item name").is_some());
        assert!(declaration(bounds, "length of other name").is_none());
    }

    #[test]
    fn keeps_a_bound_and_its_consequence_in_the_same_paragraph() {
        let w = HashMap::from([
            ("maximum", 1.),
            ("packet", 1.),
            ("length", 1.),
            ("fragment", 1.),
            ("alert", 1.),
        ]);
        let text = "Header.length MUST NOT exceed 256. Raise an alert.\n\nPacket.fragment length MUST NOT exceed 64. Raise an alert.";
        let body = complete_rule(text, "", &w).unwrap();
        assert!(body.contains("64") && !body.contains("256"));
    }

    #[test]
    fn status_rule_excludes_examples_and_other_codes() {
        let text="<html>example</html>\n\nResponses with the 403 status code MUST NOT be stored by a cache.";
        assert!(status_clause(text, " 401 status code ").is_none());
        assert!(status_clause(text, " 403 status code ")
            .unwrap()
            .starts_with("Responses"));
    }

    #[test]
    fn keeps_the_default_attached_to_the_requested_parameter() {
        let w = HashMap::from([("urgency", 1.), ("parameter", 1.), ("default", 1.)]);
        let text="The rate parameter value is Integer. The default is 9. The urgency parameter value is Integer. The default is 3.";
        let rule = complete_rule(text, "", &w).unwrap();
        assert!(rule.ends_with("is 3.") && !rule.contains('9'));
    }

    #[test]
    fn comparison_requires_distinct_explanations() {
        let w = HashMap::from([("respectively", 1.), ("read-only", 1.), ("write-only", 1.)]);
        let both = "Read-only and write-only are modes. Read-only allows viewing.";
        assert!(complete_rule(both, "", &w).is_none());
        let body = complete_rule(&format!("{both} Write-only allows updates."), "", &w).unwrap();
        assert!(body.contains("viewing") && body.contains("updates"));
    }

    #[test]
    fn preserves_decimal_values_unless_power_matches() {
        let mut s = "Limit 215 (32,768) octets. Other 216 (100)".to_string();
        decimal_equivalent(&mut s);
        decimal_equivalent(&mut s);
        assert_eq!(s, "Limit 32,768 octets. Other 216 (100)");
    }

    #[test]
    fn versioned_error_uses_the_matching_description() {
        let w = HashMap::from([("net_2_0_required", 3.)]);
        let s = "NET_2_0_REQUIRED (0x2):\nOther text\nEndpoint requires NET/2.0.";
        assert_eq!(
            pdf_evidence(s, &w).unwrap(),
            "NET_2_0_REQUIRED (0x2): Endpoint requires NET/2.0."
        );
    }

    #[test]
    fn unrelated_obligations_do_not_override_registry_rows() {
        let w = HashMap::from([("registry", 1.), ("status", 1.), ("code", 1.), ("http", 1.)]);
        assert!(pdf_evidence(
            "HTTP implementations MUST parse requests. They MUST respond with a status code.",
            &w
        )
        .is_none());
    }

    #[test]
    fn exclusion_is_not_a_quantitative_bound() {
        let w = HashMap::from([
            ("control", 1.),
            ("stream", 1.),
            ("type", 1.),
            ("frame", 1.),
            ("settings", 1.),
        ]);
        assert!(pdf_evidence("A second settings frame MUST cause an error of type X. Settings MUST NOT use a stream other than the control stream.", &w).is_none());
    }

    #[test]
    fn retains_both_sides_of_a_protocol_limit() {
        let w = HashMap::from([("client", 1.), ("proxy", 1.), ("request-target", 1.)]);
        let text = "A client SHOULD reject a request-target longer than allowed. A proxy MUST return status code 414.";
        let body = pdf_evidence(text, &w).unwrap();
        assert!(body.contains("client") && body.contains("414"));
    }

    #[test]
    fn keeps_separated_requirements() {
        let w = HashMap::from([
            ("events", 1.),
            ("ordered", 1.),
            ("sequence", 1.),
            ("numbers", 1.),
        ]);
        let (_, body) = requirements(
            "Events MUST be ordered. Extra rationale. Sequence numbers SHOULD increase.",
            &w,
        )
        .unwrap();
        assert!(body.contains("MUST") && body.contains("SHOULD") && !body.contains("rationale"));
    }

    #[test]
    fn pairs_a_rule_with_its_consequence() {
        let w = HashMap::from([("names", 1.), ("object", 1.), ("behavior", 1.)]);
        let (_, body) = requirements(
            "Object names SHOULD be distinct. Repeated object names cause inconsistent behavior.",
            &w,
        )
        .unwrap();
        assert!(body.contains("distinct") && body.contains("inconsistent"));
    }

    #[test]
    fn markdown_command_row_can_match_without_digits() {
        let w = HashMap::from([("show-config", 3.), ("deprecated", 1.)]);
        let (_, selected) = passage(
            "| list-files | deprecated |\n| show-config | supported |",
            &w,
        );
        assert!(selected.contains("supported"));
    }

    #[test]
    fn definition_between_tables_survives_neighboring_separators() {
        let (_, selected) = passage(
            "Field | Data\n3 | 4\nPacket_Size uses 2 bytes in network order.\nFlag | Offset\n1 | 2",
            &HashMap::from([("packet_size", 3.0), ("order", 1.0)]),
        );
        assert_eq!(selected, "Packet_Size uses 2 bytes in network order.");
    }

    #[test]
    fn one_row_includes_headers_without_neighboring_values() {
        let (_, row) = passage(
            "Region: A | Limit: 17\n\nRegion: B | Limit: 39",
            &HashMap::from([("39", 2.0)]),
        );
        assert_eq!(row, "Region: B | Limit: 39");
    }
    #[test]
    fn flattened_markdown_table_does_not_turn_prose_into_one_row() {
        let text = format!(
            "Service returns 406. {} | Version | Date | 2024 |",
            "detail ".repeat(130)
        );
        let (_, selected) = passage(&text, &HashMap::from([("406", 2.0)]));
        assert!(selected.contains("406") && !selected.contains("2024"));
    }

    #[test]
    fn caption_disambiguates_identical_row_keys_without_displacing_the_row() {
        let weights = HashMap::from([("0x12", 3.0), ("events", 2.0), ("registry", 2.0)]);
        let (a, row) = passage("ID: 0x12 | Name: Ready\n\nEvents registry", &weights);
        let (b, _) = passage("ID: 0x12 | Name: Gold\n\nProducts registry", &weights);
        assert!(a > b);
        assert_eq!(row, "ID: 0x12 | Name: Ready");
    }

    #[test]
    fn sufficient_requires_the_requested_key_or_broad_coverage() {
        let w = HashMap::from([("0x03", 5.0), ("type", 2.0)]);
        assert!(!sufficient("Type: 0x03 | Name: Reset", &w));
        assert!(sufficient(
            "Type: 3 | Name: Reset",
            &HashMap::from([("reset", 3.0)])
        ));
        assert!(!sufficient("Type | Name", &w));
        assert!(!sufficient("Type: 0x04 | Name: Reset", &w));
        assert!(!sufficient("Type definitions", &w));
        assert!(sufficient("The type is 0x03.", &w));
    }

    #[test]
    fn favors_a_definition_over_an_earlier_reference() {
        let w = HashMap::from([("example_flag", 3.0), ("value", 1.0)]);
        let text = format!(
            "The value depends on EXAMPLE_FLAG. {} EXAMPLE_FLAG (0x23): set to enable uploads.",
            "detail ".repeat(90)
        );
        let (_, selected) = passage(&text, &w);
        assert!(selected.contains("0x23") && !selected.contains("depends"));
    }

    #[test]
    fn links_only_unambiguous_mentions() {
        let mut code = ["a.py::retry_payment", "b.py::retry_payment"].map(|id| ScoredItem {
            id: id.into(),
            source_type: SourceType::Code,
            score: 0.3,
            detail: None,
            rendered_text: String::new(),
        });
        assert_eq!(symbol_match("retry_payment()", &mut code), None);
        assert_eq!(symbol_match("retry_payments", &mut code[..1]), None);
        assert_eq!(
            symbol_match("retry_payment()", &mut code[..1]),
            Some("a.py::retry_payment")
        );
    }
}
