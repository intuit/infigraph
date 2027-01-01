//! DocBackend trait conformance tests.
//!
//! Every test runs against both backends:
//!   - Kùzu (DocStore) — always, via `test_*_kuzu`
//!   - Neo4j (Neo4jDocStore) — `#[ignore]`, via `test_*_neo4j`
//!
//! Run Kùzu tests:
//!   cargo test -p infigraph-docs --test doc_backend_conformance
//!
//! Run Neo4j tests (requires live Neo4j):
//!   NEO4J_URI=127.0.0.1:7687 NEO4J_USER=neo4j NEO4J_PASSWORD=infigraph \
//!     cargo test -p infigraph-docs --features remote --test doc_backend_conformance -- --ignored --test-threads=1

use infigraph_docs::backend::DocBackend;
use infigraph_docs::chunk::Chunk;
use infigraph_docs::extract::{DocFormat, ExtractedDoc};
use infigraph_docs::store::{DocStore, PipelineCoreRecord};

// ── Helpers ──────────────────────────────────────────────────────────────

fn make_doc(file: &str, title: &str, text: &str) -> ExtractedDoc {
    use sha2::{Digest, Sha256};
    let hash = format!("{:x}", Sha256::digest(text.as_bytes()));
    ExtractedDoc {
        file: file.to_string(),
        title: Some(title.to_string()),
        content_hash: hash,
        format: DocFormat::Markdown,
        text: text.to_string(),
        page_count: None,
    }
}

fn make_chunk(id: &str, doc_file: &str, index: usize, text: &str) -> Chunk {
    use sha2::{Digest, Sha256};
    let hash = format!("{:x}", Sha256::digest(text.as_bytes()));
    Chunk {
        id: id.to_string(),
        doc_file: doc_file.to_string(),
        content_hash: hash,
        index,
        heading: Some(format!("Section {index}")),
        text: text.to_string(),
        start_offset: 0,
        end_offset: text.len(),
        page: None,
    }
}

fn kuzu_backend() -> (tempfile::TempDir, DocStore) {
    let tmp = tempfile::tempdir().unwrap();
    let store = DocStore::open(&tmp.path().join("test.kuzu")).unwrap();
    (tmp, store)
}

#[cfg(feature = "remote")]
fn neo4j_backend() -> infigraph_docs::neo4j_store::Neo4jDocStore {
    let store =
        infigraph_docs::neo4j_store::Neo4jDocStore::connect_from_env().expect("Neo4j connection");
    store.init_schema().expect("init schema");
    store.clear_all().expect("clear test data");
    store
}

// ── Suite functions ─────────────────────────────────────────────────────

fn suite_upsert_and_get_hashes(backend: &dyn DocBackend) {
    let doc = make_doc("docs/readme.md", "README", "Hello world");
    let chunk = make_chunk("chunk::readme::0", "docs/readme.md", 0, "Hello world");
    backend.upsert_docs(&[&doc], &[&chunk]).unwrap();

    let hashes = backend.get_doc_hashes().unwrap();
    assert_eq!(hashes.len(), 1);
    assert!(
        hashes.contains_key("docs/readme.md"),
        "missing key: {:?}",
        hashes.keys().collect::<Vec<_>>()
    );
    assert_eq!(hashes["docs/readme.md"], doc.content_hash);
}

fn suite_upsert_overwrites(backend: &dyn DocBackend) {
    let doc_v1 = make_doc("docs/api.md", "API", "version 1");
    let chunk_v1 = make_chunk("chunk::api::0", "docs/api.md", 0, "version 1");
    backend.upsert_docs(&[&doc_v1], &[&chunk_v1]).unwrap();

    let doc_v2 = make_doc("docs/api.md", "API v2", "version 2");
    let chunk_v2 = make_chunk("chunk::api::0", "docs/api.md", 0, "version 2");
    backend.upsert_docs(&[&doc_v2], &[&chunk_v2]).unwrap();

    let hashes = backend.get_doc_hashes().unwrap();
    assert_eq!(hashes.len(), 1, "upsert should overwrite, not duplicate");
    assert_eq!(hashes["docs/api.md"], doc_v2.content_hash);
}

fn suite_delete_docs(backend: &dyn DocBackend) {
    let doc1 = make_doc("docs/a.md", "A", "aaa");
    let doc2 = make_doc("docs/b.md", "B", "bbb");
    let c1 = make_chunk("chunk::a::0", "docs/a.md", 0, "aaa");
    let c2 = make_chunk("chunk::b::0", "docs/b.md", 0, "bbb");
    backend.upsert_docs(&[&doc1, &doc2], &[&c1, &c2]).unwrap();

    backend.delete_docs_by_ids(&["docs/a.md"]).unwrap();

    let hashes = backend.get_doc_hashes().unwrap();
    assert_eq!(hashes.len(), 1);
    assert!(hashes.contains_key("docs/b.md"));
}

fn suite_chunks_roundtrip(backend: &dyn DocBackend) {
    let doc = make_doc("docs/guide.md", "Guide", "full text");
    let c0 = make_chunk("chunk::guide::0", "docs/guide.md", 0, "part one");
    let c1 = make_chunk("chunk::guide::1", "docs/guide.md", 1, "part two");
    backend.upsert_docs(&[&doc], &[&c0, &c1]).unwrap();

    let all_chunks = backend.get_all_chunks().unwrap();
    assert!(
        all_chunks.len() >= 2,
        "expected >=2 chunks, got {}",
        all_chunks.len()
    );

    let chunk_ids = backend.get_chunk_ids().unwrap();
    assert!(chunk_ids.contains("chunk::guide::0"));
    assert!(chunk_ids.contains("chunk::guide::1"));

    let details = backend
        .get_chunk_details(&["chunk::guide::0", "chunk::guide::1"])
        .unwrap();
    assert_eq!(details.len(), 2);
    let texts: Vec<&str> = details.iter().map(|d| d.text.as_str()).collect();
    assert!(
        texts.contains(&"part one"),
        "missing 'part one': {:?}",
        texts
    );
    assert!(
        texts.contains(&"part two"),
        "missing 'part two': {:?}",
        texts
    );
}

fn suite_stats(backend: &dyn DocBackend) {
    let stats_empty = backend.stats().unwrap();
    assert_eq!(stats_empty.document_count, 0);
    assert_eq!(stats_empty.chunk_count, 0);

    let doc = make_doc("docs/s.md", "Stats", "content");
    let c = make_chunk("chunk::s::0", "docs/s.md", 0, "content");
    backend.upsert_docs(&[&doc], &[&c]).unwrap();

    let stats = backend.stats().unwrap();
    assert_eq!(stats.document_count, 1);
    assert_eq!(stats.chunk_count, 1);
}

fn suite_source_management(backend: &dyn DocBackend) {
    backend
        .upsert_source(
            "src::wiki",
            "confluence",
            "https://wiki.example.com",
            "TEAM",
        )
        .unwrap();

    let doc = make_doc("confluence://TEAM/page1", "Page 1", "wiki content");
    let c = make_chunk(
        "chunk::page1::0",
        "confluence://TEAM/page1",
        0,
        "wiki content",
    );
    backend.upsert_docs(&[&doc], &[&c]).unwrap();

    backend
        .link_doc_to_source("confluence://TEAM/page1", "src::wiki")
        .unwrap();

    let docs = backend.get_docs_by_source("src::wiki").unwrap();
    assert_eq!(docs.len(), 1, "expected 1 doc linked to source");
    assert_eq!(docs[0], "confluence://TEAM/page1");
}

fn suite_links(backend: &dyn DocBackend) {
    let doc1 = make_doc("docs/from.md", "From", "from content");
    let doc2 = make_doc("docs/to.md", "To", "to content");
    let c1 = make_chunk("chunk::from::0", "docs/from.md", 0, "from");
    let c2 = make_chunk("chunk::to::0", "docs/to.md", 0, "to");
    backend.upsert_docs(&[&doc1, &doc2], &[&c1, &c2]).unwrap();

    backend
        .create_link(
            "docs/from.md",
            "docs/to.md",
            "https://example.com",
            "reference",
        )
        .unwrap();

    backend.delete_links_from("docs/from.md").unwrap();
    // idempotent
    backend.delete_links_from("docs/from.md").unwrap();
}

fn suite_ensure_document_node(backend: &dyn DocBackend) {
    backend.ensure_document_node("docs/orphan.md").unwrap();
    // idempotent
    backend.ensure_document_node("docs/orphan.md").unwrap();
}

// ── Pipeline CRUD suite ─────────────────────────────────────────────────

fn w2_pipeline() -> PipelineCoreRecord {
    PipelineCoreRecord {
        id: "pipeline::w2".into(),
        name: "W2 Metrics".into(),
        doc_id: "doc::w2".into(),
        plugin_id: "intuit".into(),
        inputs: vec!["tax_src.raw_w2_data".into(), "ref_data.employer_dim".into()],
        outputs: vec!["tax_dm.fact_w2_metric".into()],
    }
}

fn marketing_pipeline() -> PipelineCoreRecord {
    PipelineCoreRecord {
        id: "pipeline::marketing".into(),
        name: "Marketing Attributes".into(),
        doc_id: "doc::marketing".into(),
        plugin_id: "intuit".into(),
        inputs: vec!["tax_dm.fact_w2_metric".into(), "commerce_profile".into()],
        outputs: vec!["tax_rpt.rpt_marketing_attributes".into()],
    }
}

fn deceased_pipeline() -> PipelineCoreRecord {
    PipelineCoreRecord {
        id: "pipeline::deceased".into(),
        name: "Deceased Taxpayer Filter".into(),
        doc_id: "doc::deceased".into(),
        plugin_id: "intuit".into(),
        inputs: vec!["tax_rpt.rpt_marketing_attributes".into()],
        outputs: vec!["tax_rpt.rpt_deceased_filter".into()],
    }
}

fn suite_pipeline_upsert_get(backend: &dyn DocBackend) {
    let w2 = w2_pipeline();
    backend.upsert_pipeline_core(&w2).unwrap();

    let fetched = backend.get_pipeline_core("pipeline::w2").unwrap().unwrap();
    assert_eq!(fetched.name, "W2 Metrics");
    assert_eq!(fetched.plugin_id, "intuit");
    assert_eq!(
        fetched.inputs,
        vec!["tax_src.raw_w2_data", "ref_data.employer_dim"]
    );
    assert_eq!(fetched.outputs, vec!["tax_dm.fact_w2_metric"]);
}

fn suite_pipeline_get_missing(backend: &dyn DocBackend) {
    assert!(backend
        .get_pipeline_core("pipeline::nonexistent")
        .unwrap()
        .is_none());
}

fn suite_pipeline_upsert_overwrites(backend: &dyn DocBackend) {
    let w2 = w2_pipeline();
    backend.upsert_pipeline_core(&w2).unwrap();

    let updated = PipelineCoreRecord {
        name: "W2 Metrics v2".into(),
        ..w2
    };
    backend.upsert_pipeline_core(&updated).unwrap();

    let fetched = backend.get_pipeline_core("pipeline::w2").unwrap().unwrap();
    assert_eq!(fetched.name, "W2 Metrics v2");

    let all = backend.get_all_pipeline_cores(None).unwrap();
    assert_eq!(all.len(), 1);
}

fn suite_pipeline_get_all_and_filter(backend: &dyn DocBackend) {
    backend.upsert_pipeline_core(&w2_pipeline()).unwrap();

    let dbt = PipelineCoreRecord {
        id: "pipeline::dbt_model".into(),
        name: "dbt staging".into(),
        doc_id: "doc::dbt".into(),
        plugin_id: "dbt".into(),
        inputs: vec!["raw.events".into()],
        outputs: vec!["stg.events".into()],
    };
    backend.upsert_pipeline_core(&dbt).unwrap();

    let all = backend.get_all_pipeline_cores(None).unwrap();
    assert_eq!(all.len(), 2);

    let intuit_only = backend.get_all_pipeline_cores(Some("intuit")).unwrap();
    assert_eq!(intuit_only.len(), 1);
    assert_eq!(intuit_only[0].name, "W2 Metrics");

    let dbt_only = backend.get_all_pipeline_cores(Some("dbt")).unwrap();
    assert_eq!(dbt_only.len(), 1);
    assert_eq!(dbt_only[0].name, "dbt staging");
}

fn suite_pipeline_count(backend: &dyn DocBackend) {
    assert_eq!(backend.pipeline_core_count().unwrap(), 0);
    backend.upsert_pipeline_core(&w2_pipeline()).unwrap();
    assert_eq!(backend.pipeline_core_count().unwrap(), 1);
    backend.upsert_pipeline_core(&marketing_pipeline()).unwrap();
    assert_eq!(backend.pipeline_core_count().unwrap(), 2);
}

fn suite_pipeline_dependencies(backend: &dyn DocBackend) {
    backend.upsert_pipeline_core(&w2_pipeline()).unwrap();
    backend.upsert_pipeline_core(&marketing_pipeline()).unwrap();
    backend.upsert_pipeline_core(&deceased_pipeline()).unwrap();

    let count = backend.link_pipeline_dependencies().unwrap();
    assert_eq!(count, 2, "expected 2 dependency edges");

    let deps = backend.get_pipeline_deps().unwrap();
    assert_eq!(deps.len(), 2);

    let dep_pairs: Vec<(String, String)> = deps
        .iter()
        .map(|(f, t, _)| (f.clone(), t.clone()))
        .collect();
    assert!(dep_pairs.contains(&("Marketing Attributes".into(), "W2 Metrics".into())));
    assert!(dep_pairs.contains(&(
        "Deceased Taxpayer Filter".into(),
        "Marketing Attributes".into()
    )));
}

fn suite_pipeline_dependencies_idempotent(backend: &dyn DocBackend) {
    backend.upsert_pipeline_core(&w2_pipeline()).unwrap();
    backend.upsert_pipeline_core(&marketing_pipeline()).unwrap();

    backend.link_pipeline_dependencies().unwrap();
    let count = backend.link_pipeline_dependencies().unwrap();
    assert_eq!(count, 1, "re-linking should produce same count");
}

fn suite_impact_analysis(backend: &dyn DocBackend) {
    backend.upsert_pipeline_core(&w2_pipeline()).unwrap();
    backend.upsert_pipeline_core(&marketing_pipeline()).unwrap();
    backend.upsert_pipeline_core(&deceased_pipeline()).unwrap();
    backend.link_pipeline_dependencies().unwrap();

    let direct = backend.impact_analysis("tax_src.raw_w2_data", 1).unwrap();
    assert_eq!(direct.len(), 1);
    assert_eq!(direct[0].pipeline_name, "W2 Metrics");
    assert_eq!(direct[0].impact_type, "direct");

    let trans = backend.impact_analysis("tax_dm.fact_w2_metric", 3).unwrap();
    assert!(
        trans.len() >= 2,
        "expected >=2 impacted, got {}",
        trans.len()
    );
    let names: Vec<&str> = trans.iter().map(|r| r.pipeline_name.as_str()).collect();
    assert!(names.contains(&"Marketing Attributes"));
    assert!(names.contains(&"Deceased Taxpayer Filter"));

    let empty = backend.impact_analysis("nonexistent.table", 3).unwrap();
    assert!(empty.is_empty());
}

fn suite_plugin_table(backend: &dyn DocBackend) {
    let columns = vec![
        ("scheduler_type".to_string(), "STRING".to_string()),
        ("compliance".to_string(), "STRING".to_string()),
    ];
    backend.ensure_plugin_table("intuit", &columns).unwrap();

    let mut props = serde_json::Map::new();
    props.insert(
        "scheduler_type".into(),
        serde_json::Value::String("BPP".into()),
    );
    props.insert(
        "compliance".into(),
        serde_json::Value::String("IRS 7216".into()),
    );

    backend
        .upsert_plugin_properties("pipeline::w2", "intuit", &props, &columns)
        .unwrap();

    let rows = backend
        .query_plugin_table("intuit", "compliance", "7216")
        .unwrap();
    assert!(
        !rows.is_empty(),
        "expected compliance query to return results"
    );

    let no_match = backend
        .query_plugin_table("intuit", "compliance", "SOX")
        .unwrap();
    assert!(no_match.is_empty(), "SOX should not match IRS 7216");
}

fn suite_link_pipeline_to_doc(backend: &dyn DocBackend) {
    backend.upsert_pipeline_core(&w2_pipeline()).unwrap();
    backend.ensure_document_node("doc::w2").unwrap();
    backend
        .link_pipeline_core_to_doc("pipeline::w2", "doc::w2")
        .unwrap();
}

// ── Kùzu tests (always run) ─────────────────────────────────────────────

#[test]
fn test_upsert_and_get_hashes_kuzu() {
    let (_tmp, store) = kuzu_backend();
    suite_upsert_and_get_hashes(&store);
}

#[test]
fn test_upsert_overwrites_kuzu() {
    let (_tmp, store) = kuzu_backend();
    suite_upsert_overwrites(&store);
}

#[test]
fn test_delete_docs_kuzu() {
    let (_tmp, store) = kuzu_backend();
    suite_delete_docs(&store);
}

#[test]
fn test_chunks_roundtrip_kuzu() {
    let (_tmp, store) = kuzu_backend();
    suite_chunks_roundtrip(&store);
}

#[test]
fn test_stats_kuzu() {
    let (_tmp, store) = kuzu_backend();
    suite_stats(&store);
}

#[test]
fn test_source_management_kuzu() {
    let (_tmp, store) = kuzu_backend();
    suite_source_management(&store);
}

#[test]
fn test_links_kuzu() {
    let (_tmp, store) = kuzu_backend();
    suite_links(&store);
}

#[test]
fn test_ensure_document_node_kuzu() {
    let (_tmp, store) = kuzu_backend();
    suite_ensure_document_node(&store);
}

#[test]
fn test_pipeline_upsert_get_kuzu() {
    let (_tmp, store) = kuzu_backend();
    suite_pipeline_upsert_get(&store);
}

#[test]
fn test_pipeline_get_missing_kuzu() {
    let (_tmp, store) = kuzu_backend();
    suite_pipeline_get_missing(&store);
}

#[test]
fn test_pipeline_upsert_overwrites_kuzu() {
    let (_tmp, store) = kuzu_backend();
    suite_pipeline_upsert_overwrites(&store);
}

#[test]
fn test_pipeline_get_all_and_filter_kuzu() {
    let (_tmp, store) = kuzu_backend();
    suite_pipeline_get_all_and_filter(&store);
}

#[test]
fn test_pipeline_count_kuzu() {
    let (_tmp, store) = kuzu_backend();
    suite_pipeline_count(&store);
}

#[test]
fn test_pipeline_dependencies_kuzu() {
    let (_tmp, store) = kuzu_backend();
    suite_pipeline_dependencies(&store);
}

#[test]
fn test_pipeline_dependencies_idempotent_kuzu() {
    let (_tmp, store) = kuzu_backend();
    suite_pipeline_dependencies_idempotent(&store);
}

#[test]
fn test_impact_analysis_kuzu() {
    let (_tmp, store) = kuzu_backend();
    suite_impact_analysis(&store);
}

#[test]
fn test_plugin_table_kuzu() {
    let (_tmp, store) = kuzu_backend();
    suite_plugin_table(&store);
}

#[test]
fn test_link_pipeline_to_doc_kuzu() {
    let (_tmp, store) = kuzu_backend();
    suite_link_pipeline_to_doc(&store);
}

// ── Neo4j tests (#[ignore], require live instance) ──────────────────────

#[cfg(feature = "remote")]
mod neo4j {
    use super::*;

    #[test]
    #[ignore]
    fn test_upsert_and_get_hashes_neo4j() {
        let store = neo4j_backend();
        suite_upsert_and_get_hashes(&store);
    }

    #[test]
    #[ignore]
    fn test_upsert_overwrites_neo4j() {
        let store = neo4j_backend();
        suite_upsert_overwrites(&store);
    }

    #[test]
    #[ignore]
    fn test_delete_docs_neo4j() {
        let store = neo4j_backend();
        suite_delete_docs(&store);
    }

    #[test]
    #[ignore]
    fn test_chunks_roundtrip_neo4j() {
        let store = neo4j_backend();
        suite_chunks_roundtrip(&store);
    }

    #[test]
    #[ignore]
    fn test_stats_neo4j() {
        let store = neo4j_backend();
        suite_stats(&store);
    }

    #[test]
    #[ignore]
    fn test_source_management_neo4j() {
        let store = neo4j_backend();
        suite_source_management(&store);
    }

    #[test]
    #[ignore]
    fn test_links_neo4j() {
        let store = neo4j_backend();
        suite_links(&store);
    }

    #[test]
    #[ignore]
    fn test_ensure_document_node_neo4j() {
        let store = neo4j_backend();
        suite_ensure_document_node(&store);
    }

    #[test]
    #[ignore]
    fn test_pipeline_upsert_get_neo4j() {
        let store = neo4j_backend();
        suite_pipeline_upsert_get(&store);
    }

    #[test]
    #[ignore]
    fn test_pipeline_get_missing_neo4j() {
        let store = neo4j_backend();
        suite_pipeline_get_missing(&store);
    }

    #[test]
    #[ignore]
    fn test_pipeline_upsert_overwrites_neo4j() {
        let store = neo4j_backend();
        suite_pipeline_upsert_overwrites(&store);
    }

    #[test]
    #[ignore]
    fn test_pipeline_get_all_and_filter_neo4j() {
        let store = neo4j_backend();
        suite_pipeline_get_all_and_filter(&store);
    }

    #[test]
    #[ignore]
    fn test_pipeline_count_neo4j() {
        let store = neo4j_backend();
        suite_pipeline_count(&store);
    }

    #[test]
    #[ignore]
    fn test_pipeline_dependencies_neo4j() {
        let store = neo4j_backend();
        suite_pipeline_dependencies(&store);
    }

    #[test]
    #[ignore]
    fn test_pipeline_dependencies_idempotent_neo4j() {
        let store = neo4j_backend();
        suite_pipeline_dependencies_idempotent(&store);
    }

    #[test]
    #[ignore]
    fn test_impact_analysis_neo4j() {
        let store = neo4j_backend();
        suite_impact_analysis(&store);
    }

    #[test]
    #[ignore]
    fn test_plugin_table_neo4j() {
        let store = neo4j_backend();
        suite_plugin_table(&store);
    }

    #[test]
    #[ignore]
    fn test_link_pipeline_to_doc_neo4j() {
        let store = neo4j_backend();
        suite_link_pipeline_to_doc(&store);
    }
}
