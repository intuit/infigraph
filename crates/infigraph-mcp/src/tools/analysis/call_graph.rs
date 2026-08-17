use anyhow::{Context, Result};
use infigraph_core::graph::{filter_dead_code_candidates, GraphBackend};
use serde_json::Value;
use std::path::Path;

use super::super::helpers::{open_prism, save_analysis};

/// Names referenced anywhere in a `.xaml` file's markup — command bindings
/// (`Command="{x:Static ...}"`, `{Binding SomeCommand}`) and event-sink
/// method names dispatched by name, not a resolvable code-behind call site.
/// `find_uncalled_symbols` has no visibility into markup, so any symbol only
/// ever invoked this way looks permanently dead (a known, accepted blind
/// spot — see #17 in project history: real fix needs markup-binding
/// extraction, not attempted here). This is a best-effort text-containment
/// check, not real markup parsing: it errs toward marking things reachable
/// (fewer false "dead") rather than missing a real markup reference.
fn xaml_referenced_names(project_root: &str) -> std::collections::HashSet<String> {
    let mut names = std::collections::HashSet::new();
    let root = Path::new(project_root);
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                let name = entry.file_name().to_string_lossy().to_string();
                if !name.starts_with('.') && name != "bin" && name != "obj" {
                    stack.push(path);
                }
                continue;
            }
            if path.extension().and_then(|e| e.to_str()) != Some("xaml") {
                continue;
            }
            if let Ok(content) = std::fs::read_to_string(&path) {
                names.insert(content);
            }
        }
    }
    // Collapse into a single searchable blob check happens at call site;
    // this function returns per-file contents so callers can do substring
    // matches against symbol names without re-reading the filesystem.
    names
}

/// True when `name` appears in XAML markup as an actual *reference* — a
/// binding, a command, or an event-handler attribute value — rather than as an
/// incidental substring.
///
/// A plain `blob.contains(name)` is far too loose: short, generic names
/// (`Close`, `Add`, `Text`, `Name`, `Get`, `Id`) occur inside `xmlns` URIs,
/// element names, and attribute *names* in essentially every XAML file, so the
/// filter marked nearly every candidate reachable and silently suppressed most
/// legitimate dead-code findings on any WPF repo. Dead-code detection is
/// precisely where a silent false negative costs more than a false positive.
///
/// Still deliberately a text heuristic, not markup parsing (see
/// `xaml_referenced_names`): it requires the match to sit at a word boundary
/// *and* to look like a reference site. Errs toward "reachable" on genuine
/// binding syntax, but no longer on arbitrary substrings.
fn is_xaml_referenced(name: &str, xaml_blobs: &std::collections::HashSet<String>) -> bool {
    // Very short names carry no signal in a text search — a 1-2 char match is
    // noise in any real markup file. Treat them as unreferenced rather than
    // suppressing them project-wide.
    if name.len() < 3 {
        return false;
    }
    xaml_blobs
        .iter()
        .any(|blob| xaml_blob_references(blob, name))
}

/// Scan one XAML file's text for a word-boundary occurrence of `name` that is
/// positioned like a reference: inside a `{Binding ...}`/`{x:Static ...}`
/// expression, or as an attribute *value* (`Click="Name"`, `Command="Name"`).
/// An occurrence appearing as an attribute name or element tag is ignored.
fn xaml_blob_references(blob: &str, name: &str) -> bool {
    let bytes = blob.as_bytes();
    let is_ident = |b: u8| b.is_ascii_alphanumeric() || b == b'_';

    for (idx, _) in blob.match_indices(name) {
        // Word-boundary check — reject `Close` inside `CloseAllWindows`.
        let before_ok = idx == 0 || !is_ident(bytes[idx - 1]);
        let after_idx = idx + name.len();
        let after_ok = after_idx >= bytes.len() || !is_ident(bytes[after_idx]);
        if !before_ok || !after_ok {
            continue;
        }

        // Reference-shaped position check. Look back over the immediately
        // preceding characters (skipping markup-expression punctuation) for
        // either an opening `{` (binding/static expression) or a `="`/`='`
        // (attribute value).
        let head = &blob[..idx];
        let trimmed = head.trim_end_matches([' ', '\t', '\r', '\n']);
        let in_expression = {
            // Walk back to the nearest unclosed `{` on this line-ish window.
            let window_start = trimmed.len().saturating_sub(200);
            let window = &trimmed[window_start..];
            match (window.rfind('{'), window.rfind('}')) {
                (Some(open), Some(close)) => open > close,
                (Some(_), None) => true,
                _ => false,
            }
        };
        // Require the quote to be the *opening* one, i.e. immediately preceded
        // by `=`. Accepting a bare trailing quote also matched the character
        // that *closes* a previous attribute, so `Name` in `Title="Main"
        // Name="root"` counted as a reference to a `Name` symbol.
        let is_attr_value = trimmed.ends_with("=\"") || trimmed.ends_with("='");

        if in_expression || is_attr_value {
            return true;
        }
    }
    false
}

pub fn tool_detect_dead_code(args: &Value) -> Result<String> {
    let prism = open_prism(args)?;
    let backend = prism.backend().context("not initialized")?;

    let rows = backend.find_uncalled_symbols()?;
    let entry_points = ["main", "__init__", "setUp", "tearDown"];
    let rows: Vec<_> = rows
        .into_iter()
        .filter(|row| !entry_points.contains(&row.name.as_str()))
        .collect();

    // Vendor-path suppression + interface/impl-split collapse (backend-agnostic).
    let filtered = filter_dead_code_candidates(backend, rows);

    // XAML markup reachability (filesystem-dependent, MCP-layer only).
    let path = args.get("path").and_then(|p| p.as_str()).unwrap_or(".");
    let xaml_blobs = xaml_referenced_names(path);
    let dead: Vec<_> = filtered
        .into_iter()
        .filter(|row| xaml_blobs.is_empty() || !is_xaml_referenced(&row.name, &xaml_blobs))
        .collect();

    if dead.is_empty() {
        return Ok("No dead code found.".to_string());
    }

    let mut out = format!("Potentially dead code ({} symbols):\n", dead.len());
    for row in &dead {
        out.push_str(&format!("  {} {} ({})\n", row.kind, row.name, row.file));
    }

    match save_analysis(path, "dead_code", &out) {
        Ok(receipt) => Ok(receipt),
        Err(_) => Ok(out),
    }
}

pub fn tool_trace_callers(args: &Value) -> Result<String> {
    let prism = open_prism(args)?;
    let symbol_id = args
        .get("symbol_id")
        .and_then(|s| s.as_str())
        .context("missing 'symbol_id'")?;
    // Default true (backward compatible); set false to exclude test callers.
    let include_tests = args
        .get("include_tests")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    // When true, aggregate callers across every sibling method on the same
    // class/interface instead of just symbol_id — see sibling_methods_of's
    // doc comment for why a single method's callers can badly undercount
    // the true blast radius of changing a multi-method interface.
    let expand_interface = args
        .get("expand_interface")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    let backend = prism.backend().context("not initialized")?;
    let siblings = backend.sibling_methods_of(symbol_id).unwrap_or_default();

    let mut ids_to_query = vec![symbol_id.to_string()];
    if expand_interface {
        ids_to_query.extend(siblings.iter().cloned());
    }

    let mut callers: Vec<String> = Vec::new();
    for id in &ids_to_query {
        callers.extend(backend.callers_of_filtered(id, include_tests)?);
    }
    callers.sort();
    callers.dedup();

    let suffix = if include_tests {
        String::new()
    } else {
        " (excluding tests)".to_string()
    };

    if callers.is_empty() {
        return Ok(format!("No callers found for '{}'{}", symbol_id, suffix));
    }

    let mut out = String::new();
    if expand_interface && !siblings.is_empty() {
        out.push_str(&format!(
            "Interface-wide: aggregated callers across {} sibling method(s) on the same class.\n\n",
            siblings.len()
        ));
    } else if !siblings.is_empty() {
        out.push_str(&format!(
            "Note: '{}' has {} sibling method(s) on the same class/interface whose \
             callers are NOT included below. If changing the interface (not just this \
             one method), re-run with expand_interface=true for the full blast radius.\n\n",
            symbol_id,
            siblings.len()
        ));
    }
    out.push_str(&callers.join("\n"));
    Ok(out)
}

pub fn tool_trace_callees(args: &Value) -> Result<String> {
    let prism = open_prism(args)?;
    let symbol_id = args
        .get("symbol_id")
        .and_then(|s| s.as_str())
        .context("missing 'symbol_id'")?;
    // Default true (backward compatible); set false to exclude test callees.
    let include_tests = args
        .get("include_tests")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);

    let backend = prism.backend().context("not initialized")?;
    let callees = backend.callees_of_filtered(symbol_id, include_tests)?;
    if callees.is_empty() {
        let suffix = if include_tests {
            String::new()
        } else {
            " (excluding tests)".to_string()
        };
        return Ok(format!("No callees found for '{}'{}", symbol_id, suffix));
    }
    Ok(callees.join("\n"))
}

pub fn tool_transitive_impact(args: &Value) -> Result<String> {
    let prism = open_prism(args)?;
    let symbol_id = args
        .get("symbol_id")
        .and_then(|s| s.as_str())
        .context("missing 'symbol_id'")?;
    let depth = args.get("depth").and_then(|d| d.as_u64()).unwrap_or(5) as u32;
    // See tool_trace_callers for why this exists: a single method's
    // transitive impact can badly undercount the true blast radius of
    // changing a multi-method interface, since it misses every caller that
    // only goes through a sibling method.
    let expand_interface = args
        .get("expand_interface")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    let backend = prism.backend().context("not initialized")?;
    let siblings = backend.sibling_methods_of(symbol_id).unwrap_or_default();

    let mut ids_to_query = vec![symbol_id.to_string()];
    if expand_interface {
        ids_to_query.extend(siblings.iter().cloned());
    }

    let mut impacted = Vec::new();
    let mut seen_ids = std::collections::HashSet::new();
    for id in &ids_to_query {
        for row in backend.transitive_impact(id, depth)? {
            if seen_ids.insert(row.id.clone()) {
                impacted.push(row);
            }
        }
    }

    if impacted.is_empty() {
        return Ok(format!("No symbols affected by changes to '{}'", symbol_id));
    }

    let mut out = String::new();
    if expand_interface && !siblings.is_empty() {
        out.push_str(&format!(
            "Interface-wide: aggregated impact across {} sibling method(s) on the same class.\n\n",
            siblings.len()
        ));
    } else if !siblings.is_empty() {
        out.push_str(&format!(
            "Note: '{}' has {} sibling method(s) on the same class/interface whose \
             impact is NOT included below. If changing the interface (not just this \
             one method), re-run with expand_interface=true for the full blast radius.\n\n",
            symbol_id,
            siblings.len()
        ));
    }
    for row in &impacted {
        out.push_str(&format!("{} {} ({})\n", row.kind, row.name, row.file));
    }
    Ok(out)
}

pub fn tool_get_architecture(args: &Value) -> Result<String> {
    let prism = open_prism(args)?;
    let backend = prism.backend().context("not initialized")?;

    build_architecture_report(backend)
}

pub fn build_architecture_report(backend: &dyn GraphBackend) -> Result<String> {
    let stats = backend.get_architecture_stats()?;
    let mut out = String::new();

    out.push_str("=== Language Breakdown ===\n");
    if stats.languages.is_empty() {
        out.push_str("  (no modules indexed)\n");
    } else {
        for l in &stats.languages {
            out.push_str(&format!("  {:>20}: {} files\n", l.language, l.count));
        }
    }

    out.push_str("\n=== Symbols by Kind ===\n");
    if stats.kind_counts.is_empty() {
        out.push_str("  (no symbols indexed)\n");
    } else {
        for k in &stats.kind_counts {
            out.push_str(&format!("  {:>20}: {}\n", k.kind, k.count));
        }
    }

    out.push_str("\n=== Hotspot Files (most symbols) ===\n");
    if stats.hotspot_files.is_empty() {
        out.push_str("  (no symbols indexed)\n");
    } else {
        for (i, h) in stats.hotspot_files.iter().enumerate() {
            out.push_str(&format!(
                "  {:>2}. {:60} {} symbols\n",
                i + 1,
                h.file,
                h.count
            ));
        }
    }

    out.push_str("\n=== Hub Functions (most callers) ===\n");
    if stats.hub_functions.is_empty() {
        out.push_str("  (no call edges found)\n");
    } else {
        for (i, h) in stats.hub_functions.iter().enumerate() {
            out.push_str(&format!(
                "  {:>2}. {:30} {:40} {} callers\n",
                i + 1,
                h.name,
                h.file,
                h.calls
            ));
        }
    }

    out.push_str("\n=== Entry Points (call others, never called) ===\n");
    if stats.entry_points.is_empty() {
        out.push_str("  (none found)\n");
    } else {
        for row in &stats.entry_points {
            out.push_str(&format!("  {:>8} {:30} {}\n", row.kind, row.name, row.file));
        }
    }

    Ok(out)
}

pub fn tool_detect_clusters(args: &Value) -> Result<String> {
    let prism = open_prism(args)?;
    let backend = prism.backend().context("not initialized")?;

    let stats = infigraph_core::cluster::detect_clusters(backend)?;
    Ok(format!("{}", stats))
}

#[cfg(test)]
mod tests {
    use super::is_xaml_referenced;
    use std::collections::HashSet;

    fn blobs(xs: &[&str]) -> HashSet<String> {
        xs.iter().map(|s| s.to_string()).collect()
    }

    /// A realistic XAML preamble. Under the old `blob.contains(name)` check,
    /// every generic name below matched something in here — namespace URIs,
    /// element names, or attribute names — so nearly all dead-code candidates
    /// were suppressed on any WPF repo.
    const PREAMBLE: &str = r#"<Window
        xmlns="http://schemas.microsoft.com/winfx/2006/xaml/presentation"
        xmlns:x="http://schemas.microsoft.com/winfx/2006/xaml"
        xmlns:local="clr-namespace:MyApp.Views"
        Title="Main" Name="root">
        <Grid><TextBlock Text="hello" /></Grid>
    </Window>"#;

    #[test]
    fn generic_names_are_not_matched_by_incidental_substrings() {
        let b = blobs(&[PREAMBLE]);
        // "Text" appears as an attribute name, "Name" as an attribute name,
        // "Grid"/"Window" as element names, "schemas" inside a URI.
        for name in ["Text", "Name", "Grid", "Window", "Title", "presentation"] {
            assert!(
                !is_xaml_referenced(name, &b),
                "{name} should not count as a markup reference"
            );
        }
    }

    #[test]
    fn binding_and_command_expressions_count_as_references() {
        let b = blobs(&[r#"<Button Command="{Binding SaveCommand}" />"#]);
        assert!(is_xaml_referenced("SaveCommand", &b));

        let b = blobs(&[r#"<Button Command="{x:Static local:Cmds.DoThing}" />"#]);
        assert!(is_xaml_referenced("DoThing", &b));
    }

    #[test]
    fn event_handler_attribute_values_count_as_references() {
        let b = blobs(&[r#"<Button Click="OnSaveClicked" Loaded="HandleLoaded" />"#]);
        assert!(is_xaml_referenced("OnSaveClicked", &b));
        assert!(is_xaml_referenced("HandleLoaded", &b));
    }

    #[test]
    fn word_boundary_is_required() {
        // `CloseAllWindows` must not make a distinct `Close` method look alive.
        let b = blobs(&[r#"<Button Click="CloseAllWindows" />"#]);
        assert!(!is_xaml_referenced("Close", &b));
        assert!(is_xaml_referenced("CloseAllWindows", &b));
    }

    #[test]
    fn very_short_names_carry_no_signal() {
        let b = blobs(&[r#"<Button Click="Go" Command="{Binding X}" />"#]);
        assert!(!is_xaml_referenced("Go", &b));
        assert!(!is_xaml_referenced("X", &b));
    }

    #[test]
    fn real_reference_still_found_amid_a_full_document() {
        let doc = format!(
            r#"{PREAMBLE}
            <Button Click="ExecuteCrashManagedBackground" />"#
        );
        let b = blobs(&[doc.as_str()]);
        assert!(is_xaml_referenced("ExecuteCrashManagedBackground", &b));
        // ...while the incidental names in the same document stay unmatched.
        assert!(!is_xaml_referenced("Text", &b));
    }
}
