//! Clone detection over symbol bodies.
//!
//! Symbols are compared by the source between their `start_line` and
//! `end_line`, not by name or docstring, so a function that was copied and
//! renamed is still found, and two unrelated functions that happen to share a
//! name pattern are not.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::Result;
use serde::Serialize;

use crate::embed::{cosine_similarity, EmbedProvider};
use crate::graph::GraphBackend;

/// One side of a clone pair.
#[derive(Debug, Clone, Serialize)]
pub struct CloneSymbol {
    pub id: String,
    pub name: String,
    pub file: String,
}

/// Two symbols in different files whose bodies are similar.
#[derive(Debug, Clone, Serialize)]
pub struct ClonePair {
    pub score: f32,
    pub a: CloneSymbol,
    pub b: CloneSymbol,
}

#[derive(Debug, Default)]
pub struct CloneReport {
    /// Pairs at or above the threshold, highest score first.
    pub pairs: Vec<ClonePair>,
    /// Symbols whose body was read and compared.
    pub checked: usize,
    /// Symbols left out because their source could not be read.
    pub skipped: usize,
}

const EMBED_BATCH: usize = 256;

/// Find symbols of the given kinds whose bodies are at least `threshold`
/// similar. Source files are read from `root`. Pairs in the same file are
/// not reported.
pub fn find_clones(
    backend: &dyn GraphBackend,
    root: &Path,
    kinds: &[&str],
    threshold: f32,
    embedder: &dyn EmbedProvider,
) -> Result<CloneReport> {
    let syms = backend.symbols_with_docstring(Some(kinds))?;

    let mut files: HashMap<String, Option<String>> = HashMap::new();
    let mut symbols = Vec::new();
    let mut texts = Vec::new();
    let mut skipped = 0;

    for s in &syms {
        let source = files
            .entry(s.file.clone())
            .or_insert_with(|| std::fs::read_to_string(source_path(backend, root, &s.file)).ok());
        let body = source
            .as_deref()
            .map(|src| lines(src, s.start_line, s.end_line))
            .unwrap_or_default();
        let text = body_text(&s.name, &body);
        if text.is_empty() {
            skipped += 1;
            continue;
        }
        symbols.push(CloneSymbol {
            id: s.id.clone(),
            name: s.name.clone(),
            file: s.file.clone(),
        });
        texts.push(text);
    }

    let mut vecs = Vec::with_capacity(texts.len());
    for chunk in texts.chunks(EMBED_BATCH) {
        let refs: Vec<&str> = chunk.iter().map(String::as_str).collect();
        vecs.extend(embedder.embed_batch(&refs)?);
    }

    let n = symbols.len();
    let mut pairs = Vec::new();
    for i in 0..n {
        for j in (i + 1)..n {
            if symbols[i].file == symbols[j].file {
                continue;
            }
            let score = cosine_similarity(&vecs[i], &vecs[j]);
            if score >= threshold {
                pairs.push(ClonePair {
                    score,
                    a: symbols[i].clone(),
                    b: symbols[j].clone(),
                });
            }
        }
    }
    pairs.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    Ok(CloneReport {
        pairs,
        checked: n,
        skipped,
    })
}

/// The text a symbol is compared by: its body with whitespace collapsed and
/// its own name replaced by `_`, so reformatting or renaming a copy does not
/// change it.
pub fn body_text(name: &str, body: &str) -> String {
    let mut out = String::with_capacity(body.len());
    for word in body.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        let mut ident = String::new();
        for c in word.chars() {
            if c.is_alphanumeric() || c == '_' {
                ident.push(c);
            } else {
                push_ident(&mut out, &mut ident, name);
                out.push(c);
            }
        }
        push_ident(&mut out, &mut ident, name);
    }
    out
}

fn push_ident(out: &mut String, ident: &mut String, name: &str) {
    if ident.is_empty() {
        return;
    }
    if ident == name {
        out.push('_');
    } else {
        out.push_str(ident);
    }
    ident.clear();
}

/// Lines `start..=end` (1-based) of `source`, the same range
/// `search::read_lines_from_file` returns.
fn lines(source: &str, start: u32, end: u32) -> String {
    let start = (start as usize).saturating_sub(1);
    let end = end as usize;
    if end <= start {
        return String::new();
    }
    source
        .lines()
        .skip(start)
        .take(end - start)
        .collect::<Vec<_>>()
        .join("\n")
}

/// Where a graph file path lives on disk. In shared-graph mode the path is
/// namespaced (`org/repo/rel/path`) but the file is at `root/rel/path`.
fn source_path(backend: &dyn GraphBackend, root: &Path, file: &str) -> PathBuf {
    let rel = match backend.repo_filter() {
        Some(ns) => file.strip_prefix(&format!("{ns}/")).unwrap_or(file),
        None => file,
    };
    if Path::new(rel).is_absolute() {
        PathBuf::from(rel)
    } else {
        root.join(rel)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn body_text_ignores_whitespace_and_own_name() {
        let a = "def total(xs):\n    s = 0\n    for x in xs:\n        s += x\n    return s";
        let b = "def add_up(xs):\n  s = 0\n  for x in xs:  s += x\n  return s";
        assert_eq!(body_text("total", a), body_text("add_up", b));
    }

    #[test]
    fn body_text_only_masks_whole_words() {
        assert_eq!(
            body_text("run", "fn run() { run_all(); rerun(); run() }"),
            "fn _() { run_all(); rerun(); _() }"
        );
    }

    #[test]
    fn lines_matches_read_lines_from_file() {
        let src = "a\nb\nc\nd";
        assert_eq!(lines(src, 2, 3), "b\nc");
        assert_eq!(lines(src, 3, 10), "c\nd");
        assert_eq!(lines(src, 9, 10), "");
        assert_eq!(lines(src, 0, 0), "");
    }
}
