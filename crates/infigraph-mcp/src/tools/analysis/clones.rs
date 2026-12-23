use anyhow::{Context, Result};
use serde_json::Value;

use infigraph_core::embed;

use super::super::helpers::open_prism;

pub fn tool_detect_clones(args: &Value) -> Result<String> {
    let prism = open_prism(args)?;
    let threshold = args
        .get("threshold")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.92) as f32;
    let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(20) as usize;
    let store_edges = args
        .get("store_edges")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let kinds_str = args
        .get("kinds")
        .and_then(|v| v.as_str())
        .unwrap_or("Function,Method");
    let kinds: Vec<&str> = kinds_str.split(',').map(str::trim).collect();

    let backend = prism.backend().context("not initialized")?;

    let embedder = embed::best_embedder();
    let report =
        infigraph_core::clones::find_clones(backend, prism.root(), &kinds, threshold, &*embedder)?;

    if report.checked < 2 {
        if report.skipped > 0 {
            return Ok(format!(
                "Not enough symbols to compare: source for {} symbols could not be read from {}.",
                report.skipped,
                prism.root().display()
            ));
        }
        return Ok("Not enough symbols to compare. Run index_project first.".to_string());
    }

    let mut pairs = report.pairs;
    pairs.truncate(limit);

    if pairs.is_empty() {
        return Ok(format!(
            "No clones found above threshold {:.2} across {} symbols ({}).",
            threshold, report.checked, kinds_str
        ));
    }

    if store_edges {
        for p in &pairs {
            let _ = backend.upsert_similar_edge(&p.a.id, &p.b.id, p.score);
        }
    }

    let mut out = format!(
        "Clone detection: {} pairs found (threshold={:.2}, symbols={}, kinds={})\n\n",
        pairs.len(),
        threshold,
        report.checked,
        kinds_str
    );

    for p in &pairs {
        out.push_str(&format!(
            "{:.3}  {} ({}) <-> {} ({})\n       {} vs {}\n",
            p.score, p.a.name, p.a.id, p.b.name, p.b.id, p.a.file, p.b.file
        ));
    }

    Ok(out)
}

pub fn tool_refactor(args: &Value) -> Result<String> {
    let prism = open_prism(args)?;
    let backend = prism.backend().context("not initialized")?;

    let target = args.get("target").and_then(|v| v.as_str());
    let focus_str = args.get("focus").and_then(|v| v.as_str()).unwrap_or("all");
    let focus = infigraph_core::refactor::Focus::parse(focus_str);
    let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(10) as usize;

    let path = args.get("path").and_then(|p| p.as_str()).unwrap_or(".");
    let emb_path = std::path::PathBuf::from(path)
        .join(".infigraph")
        .join("embeddings.bin");
    let emb_ref = if emb_path.exists() {
        Some(emb_path.as_path())
    } else {
        None
    };

    let recs = infigraph_core::refactor::analyze(backend, emb_ref, target, focus, limit)?;
    Ok(infigraph_core::refactor::format_recommendations(
        &recs, target,
    ))
}
