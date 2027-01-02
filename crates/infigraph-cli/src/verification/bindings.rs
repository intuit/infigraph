//! Resolve Python import bindings only among definitions already in the turn.
#[path = "indexed_imports.rs"]
mod indexed_imports;
use super::ast::Snippet;
pub(crate) use indexed_imports::empty_return;
pub(super) use indexed_imports::indexed_call;
use std::{fs, io::Read, path::Path};

// A dotted import alone does not identify which checkout provides a package.
fn editable_dependency(caller: &str, provider: &str) -> bool {
    let (root, target) = (Path::new(caller), Path::new(provider));
    if !root.is_absolute()
        || !target.is_absolute()
        || root.canonicalize().as_deref().ok() != Some(root)
        || target.canonicalize().as_deref().ok() != Some(target)
        || root.starts_with(target)
        || target.starts_with(root)
    {
        return false;
    }
    let path = root.join("requirements.txt");
    if !path
        .symlink_metadata()
        .is_ok_and(|m| m.is_file() && m.len() <= 65536)
    {
        return false;
    }
    let Ok(file) = fs::File::open(path) else {
        return false;
    };
    let mut text = String::new();
    if file.take(65537).read_to_string(&mut text).is_err()
        || text.len() > 65536
        || text.contains('\\')
    {
        return false;
    }
    text.lines().any(|line| {
        let fields = line.split_whitespace().collect::<Vec<_>>();
        matches!(fields.as_slice(), ["-e" | "--editable", path]
            if path.starts_with('.') && root.join(path).canonicalize().as_deref().ok() == Some(target))
    })
}

pub(super) fn resolve(
    caller: usize,
    name: &str,
    entries: &[Snippet<'_>],
    roots: &[&str],
) -> Option<usize> {
    if !roots.is_empty() && roots.len() != entries.len() {
        return None;
    }
    let root = |i: usize| roots.get(i).copied().unwrap_or("");
    let from = entries.get(caller)?;
    let mut binding = None;
    if from.path.ends_with(".py") {
        let body = from
            .tree
            .root_node()
            .named_child(0)?
            .child_by_field_name("body")?;
        let mut cursor = body.walk();
        for node in body.named_children(&mut cursor) {
            if !matches!(node.kind(), "import_from_statement" | "import_statement") {
                continue;
            }
            let words = from.source[node.byte_range()]
                .split_whitespace()
                .collect::<Vec<_>>();
            let (module, symbol, local) = match words.as_slice() {
                ["from", m, "import", s] => (*m, *s, *s),
                ["from", m, "import", s, "as", a] => (*m, *s, *a),
                ["import", m] => (*m, "", *m),
                ["import", m, "as", a] => (*m, "", *a),
                _ => return None,
            };
            if !module.split('.').chain([local, symbol]).all(|s| {
                s.chars()
                    .all(|c| c.is_alphanumeric() || c == '_' || c == '.')
            }) || module.split('.').any(str::is_empty)
            {
                return None;
            }
            let target = if symbol.is_empty() {
                let Some(t) = name.strip_prefix(local).and_then(|s| s.strip_prefix('.')) else {
                    continue;
                };
                t
            } else if local == name {
                symbol
            } else {
                continue;
            };
            if binding
                .replace((module.replace('.', "/"), target))
                .is_some()
            {
                return None;
            }
        }
    }
    let mut candidates = entries.iter().enumerate().filter(|(i, entry)| {
        if let Some((path, target)) = &binding {
            if entry.name != *target {
                return false;
            }
            let file = entry.path.strip_prefix("src/").unwrap_or(entry.path);
            file == format!("{path}.py") || file == format!("{path}/__init__.py")
        } else {
            if root(caller) == root(*i) && from.path == entry.path {
                entry.name == name
            } else {
                from.path.ends_with(".py")
                    && indexed_call(from, name, entry, root(caller), root(*i))
            }
        }
    });
    let (i, _) = candidates.next()?;
    if candidates.next().is_some()
        || (binding.is_some()
            && root(caller) != root(i)
            && !editable_dependency(root(caller), root(i)))
    {
        return None;
    }
    Some(i)
}

#[cfg(test)]
mod tests {
    use super::super::ast::snippets;
    use super::*;

    #[test]
    fn requires_exact_module_and_explicit_local_dependency() {
        let make = |id: &str, code: &str| {
            format!("## Memory Context: flow\n\n### Code (1 results)\n\n#### {id} (score: 1.000)\nKind: Function\n```\n{code}\n```")
        };
        let a = make(
            "main.py::load",
            "def load():\n    from pkg.util import take as pick\n    return pick()",
        );
        let b = make("src/pkg/util.py::take", "def take():\n    return 5");
        let other = b.replace("pkg/util.py", "wrong/util.py");
        let mut entries = snippets(&a);
        entries.extend(snippets(&other));
        assert_eq!(resolve(0, "pick", &entries, &[]), None);
        entries.extend(snippets(&b));
        assert_eq!(resolve(0, "pick", &entries, &[]), Some(2));
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let app = root.join("app");
        let vendor = root.join("vendor");
        fs::create_dir(&app).unwrap();
        fs::create_dir(&vendor).unwrap();
        let roots = [
            app.to_str().unwrap(),
            app.to_str().unwrap(),
            vendor.to_str().unwrap(),
        ];
        assert_eq!(resolve(0, "pick", &entries, &roots), None);
        fs::write(app.join("requirements.txt"), "-e ../vendor\n").unwrap();
        assert_eq!(resolve(0, "pick", &entries, &roots), Some(2));
        entries.extend(snippets(&b));
        assert_eq!(resolve(0, "pick", &entries, &[]), None);
    }

    #[test]
    fn indexed_import_needs_a_fresh_edge_and_matching_receipts() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let roots = [root.to_str().unwrap(); 2];
        let caller = "def run(x): return pick(x)";
        let callee = "def take(x): return x";
        let module = format!("from helper import take as pick\n{caller}\n");
        fs::write(root.join("main.py"), &module).unwrap();
        fs::write(root.join("helper.py"), callee).unwrap();
        let receipt = format!("## Memory Context: flow\n\n### Code (2 results)\n\n#### main.py::run (score: 1.000)\nKind: Function\n```\n{caller}\n```\n#### helper.py::take (score: 1.000)\nKind: Function\n```\n{callee}\n```");
        let entries = snippets(&receipt);
        assert_eq!(resolve(0, "pick", &entries, &roots), None);
        {
            let mut graph = infigraph_core::Infigraph::open(
                &root,
                infigraph_languages::bundled_registry().unwrap(),
            )
            .unwrap();
            graph.init().unwrap();
            graph.index().unwrap();
        }
        assert_eq!(resolve(0, "pick", &entries, &roots), Some(1));
        assert_eq!(resolve(0, "take", &entries, &roots), None);
        let stale = receipt.replace("return x", "return 9");
        assert_eq!(resolve(0, "pick", &snippets(&stale), &roots), None);
        fs::write(root.join("main.py"), format!("# changed\n{module}")).unwrap();
        assert_eq!(resolve(0, "pick", &entries, &roots), None);
    }
}
