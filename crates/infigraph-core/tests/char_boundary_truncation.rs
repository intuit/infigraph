//! Text that is cut to a fixed length must not panic when a multi-byte
//! character straddles the cut.

use std::collections::HashMap;

use infigraph_core::review::llm::{build_review_prompt, EnrichedReport, EnrichedSymbol};
use infigraph_core::review::{PrScope, PrType, ReviewContext, ReviewReport};
use infigraph_core::vuln::{format_table, VulnEntry, VulnReport};

#[test]
fn vuln_table_cuts_long_summary_at_char_boundary() {
    // 2-byte chars: byte 57 falls inside one.
    let summary = "é".repeat(40);
    let report = VulnReport {
        total_deps: 1,
        vulnerable_deps: 1,
        findings: vec![VulnEntry {
            dep_name: "dep".into(),
            dep_version: "1.0.0".into(),
            ecosystem: "npm".into(),
            vuln_id: "GHSA-0000".into(),
            summary,
            severity: "HIGH".into(),
            fixed_version: None,
            url: String::new(),
        }],
    };
    let table = format_table(&report);
    assert!(table.contains(&format!("{}...", "é".repeat(28))), "{table}");
}

#[test]
fn review_prompt_cuts_long_source_at_char_boundary() {
    // "a" then 2-byte chars: byte 2000 falls inside one.
    let source = format!("a{}", "é".repeat(1500));
    let enriched = EnrichedReport {
        base_report: ReviewReport {
            base_ref: "main".into(),
            context: ReviewContext {
                pr_type: PrType::Mixed,
                scope: PrScope::Standalone,
                inferred_intent: String::new(),
                changed_file_count: 1,
                changed_symbol_count: 1,
            },
            changed_symbols: vec![],
            blast_radius: vec![],
            affected_tests: vec![],
            api_surface_changes: vec![],
            security_findings: vec![],
            complexity_hotspots: vec![],
            dead_code: vec![],
            code_clones: vec![],
            consistency_issues: vec![],
        },
        enriched_symbols: vec![EnrichedSymbol {
            name: "f".into(),
            kind: "Function".into(),
            file: "src/f.py".into(),
            change_kind: "modified".into(),
            source: Some(source),
            callers: vec!["src/g.py::g".into()],
            callees: vec![],
            similar_symbols: vec![],
            complexity: None,
        }],
        file_diffs: HashMap::new(),
    };
    let prompt = build_review_prompt(&enriched, None);
    assert!(prompt.contains(&format!("a{}\n```", "é".repeat(999))));
}
