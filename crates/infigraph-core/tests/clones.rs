use infigraph_core::clones::find_clones;
use infigraph_core::embed::TrigramEmbedder;
use infigraph_core::graph::{GraphBackend, KuzuBackend};
use infigraph_core::model::{FileExtraction, Span, Symbol, SymbolKind};

const A: &str = r#"def total_price(items):
    total = 0
    for item in items:
        if item.quantity > 0:
            total += item.price * item.quantity
    return total


def parse_config(path):
    """Parse the config file."""
    with open(path) as fh:
        return json.load(fh)
"#;

// `sum_order` is `total_price` copied, renamed and reformatted.
// `parse_configs` has a near-identical name and the same docstring as
// `parse_config`, but does something else.
const B: &str = r#"def sum_order(items):
  total = 0
  for item in items:
    if item.quantity > 0: total += item.price * item.quantity
  return total


def parse_configs(path):
    """Parse the config file."""
    retries = 3
    while retries:
        resp = requests.get(path, timeout=5)
        if resp.ok:
            break
        retries -= 1
    return resp.status_code
"#;

fn sym(file: &str, name: &str, start: u32, end: u32) -> Symbol {
    Symbol {
        id: format!("{file}::{name}"),
        name: name.to_string(),
        kind: SymbolKind::Function,
        span: Span {
            file: file.to_string(),
            start_line: start,
            start_col: 0,
            end_line: end,
            end_col: 0,
        },
        signature_hash: format!("hash_{name}"),
        parent: None,
        language: "python".to_string(),
        visibility: Some("public".to_string()),
        docstring: None,
        complexity: 1,
        parameters: None,
        return_type: None,
    }
}

fn file(path: &str, symbols: Vec<Symbol>) -> FileExtraction {
    FileExtraction {
        file: path.to_string(),
        language: "python".to_string(),
        content_hash: path.to_string(),
        symbols,
        relations: vec![],
        statements: vec![],
    }
}

fn setup() -> (tempfile::TempDir, Box<dyn GraphBackend>) {
    let dir = tempfile::TempDir::new().expect("tmpdir");
    std::fs::create_dir_all(dir.path().join("src")).unwrap();
    std::fs::write(dir.path().join("src/a.py"), A).unwrap();
    std::fs::write(dir.path().join("src/b.py"), B).unwrap();

    let backend = KuzuBackend::open(&dir.path().join("graph")).expect("open");
    backend
        .upsert_files_bulk(
            &[
                file(
                    "src/a.py",
                    vec![
                        sym("src/a.py", "total_price", 1, 6),
                        sym("src/a.py", "parse_config", 9, 12),
                    ],
                ),
                file(
                    "src/b.py",
                    vec![
                        sym("src/b.py", "sum_order", 1, 5),
                        sym("src/b.py", "parse_configs", 8, 16),
                    ],
                ),
            ],
            true,
        )
        .expect("upsert");
    (dir, Box::new(backend))
}

fn names(p: &infigraph_core::clones::ClonePair) -> (String, String) {
    let mut n = [p.a.name.clone(), p.b.name.clone()];
    n.sort();
    (n[0].clone(), n[1].clone())
}

#[test]
fn renamed_copy_is_a_clone_and_lookalike_name_is_not() {
    let (dir, backend) = setup();
    let report = find_clones(
        backend.as_ref(),
        dir.path(),
        &["Function"],
        0.92,
        &TrigramEmbedder::default(),
    )
    .expect("find_clones");

    assert_eq!(report.checked, 4);
    assert_eq!(report.skipped, 0);
    let found: Vec<_> = report.pairs.iter().map(names).collect();
    assert_eq!(
        found,
        vec![("sum_order".to_string(), "total_price".to_string())],
        "pairs: {:?}",
        report
            .pairs
            .iter()
            .map(|p| (names(p), p.score))
            .collect::<Vec<_>>()
    );
}

#[test]
fn symbols_without_source_are_skipped() {
    let (dir, backend) = setup();
    std::fs::remove_file(dir.path().join("src/b.py")).unwrap();
    let report = find_clones(
        backend.as_ref(),
        dir.path(),
        &["Function"],
        0.92,
        &TrigramEmbedder::default(),
    )
    .expect("find_clones");

    assert_eq!(report.checked, 2);
    assert_eq!(report.skipped, 2);
    assert!(report.pairs.is_empty());
}
