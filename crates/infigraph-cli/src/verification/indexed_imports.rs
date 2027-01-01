//! Verify omitted module-level imports against the indexed version of the source.
use super::{editable_dependency, Snippet};
use infigraph_core::graph::{GraphQuery, GraphStore};
use std::{fs, io::Read, path::Path, sync::LazyLock};
use tree_sitter::{Node, Parser, Tree};

fn read(root: &Path, path: &str) -> Option<String> {
    let file = root.join(path);
    if !root.is_absolute()
        || !file.starts_with(root)
        || file.canonicalize().ok()? != file
        || !file.is_file()
        || file.metadata().ok()?.len() > 1_048_576
    {
        return None;
    }
    let mut text = String::new();
    fs::File::open(file)
        .ok()?
        .take(1_048_577)
        .read_to_string(&mut text)
        .ok()?;
    (text.len() <= 1_048_576).then_some(text)
}

fn parse(text: &str) -> Option<Tree> {
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_python::LANGUAGE.into())
        .ok()?;
    let tree = parser.parse(text, None)?;
    (!tree.root_node().has_error()).then_some(tree)
}

fn source(graph: &GraphStore, root: &Path, file: &str) -> Option<String> {
    static REG: LazyLock<Option<infigraph_core::lang::LanguageRegistry>> =
        LazyLock::new(|| infigraph_languages::bundled_registry().ok());
    if !file.ends_with(".py")
        || !file
            .chars()
            .all(|c| c.is_alphanumeric() || "_-/.".contains(c))
    {
        return None;
    }
    let text = read(root, file)?;
    let hash = REG
        .as_ref()?
        .for_file(file)?
        .content_fingerprint(text.as_bytes());
    let conn = graph.connection().ok()?;
    let mut rows = conn
        .query(&format!(
            "MATCH (m:Module) WHERE m.file = '{file}' RETURN m.content_hash"
        ))
        .ok()?;
    (rows.next()?.first()?.to_string() == hash).then_some(text)
}

fn receipt(graph: &GraphStore, root: &Path, entry: &Snippet<'_>) -> Option<String> {
    let text = source(graph, root, entry.path)?;
    let conn = graph.connection().ok()?;
    let rows = GraphQuery::new(&conn).symbols_in_file(entry.path).ok()?;
    let mut matches = rows.iter().filter(|r| r.name == entry.name);
    let row = matches.next()?;
    if matches.next().is_some() {
        return None;
    }
    let start = usize::try_from(row.start_line).ok()?.checked_sub(1)?;
    let count = usize::try_from(row.end_line).ok()?.checked_sub(start)?;
    let body = text
        .lines()
        .skip(start)
        .take(count)
        .collect::<Vec<_>>()
        .join("\n");
    (body.trim() == entry.source.trim()).then_some(text)
}

fn binding(text: &str, alias: &str) -> Option<(String, String)> {
    let tree = parse(text)?;
    let mut found = None;
    let local = alias.split('.').next()?;
    let mut cursor = tree.root_node().walk();
    for stmt in tree.root_node().named_children(&mut cursor) {
        let field = |n: Node| &text[n.byte_range()];
        if !matches!(stmt.kind(), "import_statement" | "import_from_statement") {
            // Reject conditional bindings and reassignment. Ignore strings
            // such as __all__ and names inside unrelated functions.
            let mut nodes = vec![stmt];
            while let Some(node) = nodes.pop() {
                match node.kind() {
                    "class_definition" | "function_definition" => {
                        nodes.push(node.child_by_field_name("name")?)
                    }
                    "identifier" if field(node) == local => return None,
                    "wildcard_import" => return None,
                    _ => nodes.extend(node.named_children(&mut node.walk())),
                }
            }
            continue;
        }
        let module = stmt.child_by_field_name("module_name").map(field);
        if field(stmt).contains('*') {
            return None;
        }
        let mut walk = stmt.walk();
        for item in stmt.children_by_field_name("name", &mut walk) {
            let imported = field(item.child_by_field_name("name").unwrap_or(item));
            let as_name = item
                .child_by_field_name("alias")
                .map(field)
                .unwrap_or(imported);
            let pair = if let Some(module) = module {
                if as_name != alias {
                    continue;
                }
                (module, imported)
            } else if let Some(symbol) = alias
                .strip_prefix(as_name)
                .and_then(|s| s.strip_prefix('.'))
            {
                (imported, symbol)
            } else {
                continue;
            };
            if found
                .replace((pair.0.to_owned(), pair.1.to_owned()))
                .is_some()
            {
                return None;
            }
        }
    }
    found
}

fn requires(dep: &str, package: &str) -> bool {
    !dep.contains([';', '@'])
        && dep
            .trim()
            .split(['<', '>', '=', '!', '~', '[', ' '])
            .next()
            .is_some_and(|n| n.eq_ignore_ascii_case(package))
}

// Only follow literal lists passed to setup(install_requires=...), never execute setup.py.
fn setup_requires(text: &str, package: &str) -> Option<bool> {
    let tree = parse(text)?;
    let mut values = std::collections::HashMap::new();
    let mut cursor = tree.root_node().walk();
    let field = |n: Node| &text[n.byte_range()];
    for stmt in tree.root_node().named_children(&mut cursor) {
        if stmt.kind() != "expression_statement" {
            continue;
        }
        let expr = stmt.named_child(0)?;
        if expr.kind() == "assignment" {
            values.insert(
                field(expr.child_by_field_name("left")?),
                expr.child_by_field_name("right")?,
            );
        } else if expr.kind() == "call" && field(expr.child_by_field_name("function")?) == "setup" {
            let args = expr.child_by_field_name("arguments")?;
            let mut walk = args.walk();
            let kw = args
                .named_children(&mut walk)
                .find(|k| k.child_by_field_name("name").map(field) == Some("install_requires"))?;
            let mut list = kw.child_by_field_name("value")?;
            if list.kind() == "identifier" {
                list = *values.get(field(list))?;
            }
            if list.kind() != "list" {
                return None;
            }
            let mut items = list.walk();
            let ok = list.named_children(&mut items).any(|n| {
                n.kind() == "string"
                    && n.named_child_count() == 3
                    && n.named_child(1).is_some_and(|s| {
                        s.kind() == "string_content" && requires(field(s), package)
                    })
            });
            return Some(ok);
        }
    }
    None
}

fn declared(root: &Path, provider: &Path, package: &str) -> Option<bool> {
    let project = |dir| {
        read(dir, "pyproject.toml")?
            .parse::<toml::Value>()
            .ok()?
            .get("project")
            .cloned()
    };
    if !project(provider)?
        .get("name")?
        .as_str()?
        .eq_ignore_ascii_case(package)
    {
        return None;
    }
    if let Some(p) = project(root) {
        return Some(
            p.get("dependencies")?
                .as_array()?
                .iter()
                .filter_map(|v| v.as_str())
                .any(|dep| requires(dep, package)),
        );
    }
    setup_requires(&read(root, "setup.py")?, package)
}

// Accept the local name only as the receiver of a call. Other uses can
// bind it locally, including parameters and assignments after the call.
fn unshadowed(tree: &Tree, source: &str, alias: &str) -> bool {
    let local = alias.split('.').next().unwrap_or_default();
    let mut nodes = vec![tree.root_node()];
    while let Some(mut node) = nodes.pop() {
        if node.kind() == "identifier" && &source[node.byte_range()] == local {
            while let Some(parent) = node.parent().filter(|p| {
                p.kind() == "attribute" && p.child_by_field_name("object") == Some(node)
            }) {
                node = parent;
            }
            if !node.parent().is_some_and(|p| {
                p.kind() == "call" && p.child_by_field_name("function") == Some(node)
            }) {
                return false;
            }
        } else {
            nodes.extend(node.named_children(&mut node.walk()));
        }
    }
    true
}

pub(in super::super) fn indexed_call(
    from: &Snippet<'_>,
    name: &str,
    target: &Snippet<'_>,
    root: &str,
    provider: &str,
) -> bool {
    unshadowed(&from.tree, from.source, name) && check(from, name, target, root, provider).is_some()
}

fn check(
    from: &Snippet<'_>,
    name: &str,
    target: &Snippet<'_>,
    root: &str,
    provider: &str,
) -> Option<()> {
    let (a, b) = (Path::new(root), Path::new(provider));
    let open = |dir: &Path| {
        let path = dir.join(".infigraph/graph");
        if !dir.is_absolute() || path.canonicalize().ok()? != path {
            return None;
        }
        GraphStore::open_read_only(&path).ok()
    };
    let graph = open(a)?;
    let text = receipt(&graph, a, from)?;
    let (module, symbol) = binding(&text, name)?;
    let normalized = |file: &str| file.strip_prefix("src/").unwrap_or(file).to_owned();
    let mut path = module.replace('.', "/");
    let other;
    let dest = if a == b {
        let conn = graph.connection().ok()?;
        if !GraphQuery::new(&conn)
            .get_file_deps(from.path)
            .ok()?
            .imports
            .iter()
            .any(|file| file == target.path)
        {
            return None;
        }
        if let Some(relative) = module.strip_prefix('.') {
            if module.starts_with("..") {
                return None;
            }
            path = Path::new(&normalized(from.path))
                .parent()?
                .join(relative.replace('.', "/"))
                .to_str()?
                .to_owned();
        }
        &graph
    } else {
        let package = module.split('.').next()?;
        if package.is_empty()
            || a.starts_with(b)
            || b.starts_with(a)
            || ["", "src/"].iter().any(|p| {
                a.join(format!("{p}{package}")).exists()
                    || a.join(format!("{p}{package}.py")).exists()
            })
            || !(editable_dependency(root, provider) || declared(a, b, package) == Some(true))
        {
            return None;
        }
        other = open(b)?;
        &other
    };
    let file = normalized(target.path);
    if file == format!("{path}.py") || file == format!("{path}/__init__.py") {
        if symbol != target.name {
            return None;
        }
    } else {
        let prefix = if target.path.starts_with("src/") {
            "src/"
        } else {
            ""
        };
        let init = format!("{prefix}{path}/__init__.py");
        let (sub, real) = binding(&source(dest, b, &init)?, &symbol)?;
        if real != target.name
            || file != format!("{path}/{}.py", sub.strip_prefix('.')?.replace('.', "/"))
        {
            return None;
        }
    }
    receipt(dest, b, target)?;
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_shadowed_callees() {
        let ok = |src: &str| unshadowed(&parse(src).unwrap(), src, "lib.f");
        assert!(ok("def run(x): return lib.f(x)"));
        assert!(!ok("def run(lib): return lib.f(1)"));
        assert!(!ok("def run(x): lib = x; return lib.f(1)"));
        assert!(!ok("def run(): import other as lib; return lib.f(1)"));
    }

    #[test]
    fn resolves_only_unambiguous_static_imports() {
        assert_eq!(
            binding("from .url import Url, parse\n__all__ = ['parse']", "parse"),
            Some((".url".into(), "parse".into()))
        );
        assert_eq!(
            binding("import lib.util", "lib.util.send"),
            Some(("lib.util".into(), "send".into()))
        );
        assert_eq!(binding("from a import f\nfrom b import f", "f"), None);
        assert_eq!(binding("from a import f\nif debug: f = g", "f"), None);
        assert_eq!(
            setup_requires("req=['pkg>=1']\nsetup(install_requires=req)", "pkg"),
            Some(true)
        );
        assert_eq!(
            setup_requires("setup(install_requires=['pkg2'])", "pkg"),
            Some(false)
        );
    }
}

// A direct empty-string guard can prove an early return before a named call.
fn empty_call<'a>(f: Node<'_>, src: &'a str) -> Option<&'a str> {
    let text = |n: Node| &src[n.byte_range()];
    let params = f.child_by_field_name("parameters")?;
    let arg = params.named_child(1)?;
    if params.named_child_count() != 2
        || text(params.named_child(0)?) != "self"
        || arg.kind() != "identifier"
        || text(f).contains("yield")
        || !text(f).starts_with("def ")
    {
        return None;
    }
    let arg = text(arg);
    let body = f.child_by_field_name("body")?;
    let mut walk = body.walk();
    let mut stmts = body
        .named_children(&mut walk)
        .filter(|n| n.kind() != "comment");
    let mut first = stmts.next()?;
    if first.kind() == "expression_statement"
        && first.named_child(0)?.kind() == "string"
        && text(first).starts_with(['"', '\''])
    {
        first = stmts.next()?;
    }
    if first.kind() == "if_statement"
        && text(first.child_by_field_name("condition")?) == format!("not isinstance({arg}, str)")
        && first.child_by_field_name("alternative").is_none()
    {
        first = stmts.next()?;
    }
    if first.kind() != "if_statement"
        || text(first.child_by_field_name("condition")?) != format!("not {arg}")
        || !matches!(
            text(first.child_by_field_name("consequence")?),
            "return \"\"" | "return ''"
        )
    {
        return None;
    }
    let stmt = stmts.next()?;
    let mut expr = stmt.named_child(0)?;
    if expr.kind() == "assignment" {
        expr = expr.child_by_field_name("right")?;
    }
    if expr.kind() != "call" || text(expr.child_by_field_name("arguments")?) != format!("({arg})") {
        return None;
    }
    let target = text(expr.child_by_field_name("function")?);
    (target.starts_with("self.")
        && target
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '_' | '.')))
    .then_some(text(expr))
}

pub(crate) fn empty_return(
    q: &str,
    answer: &str,
    evidence: &[&str],
    roots: &[&str],
) -> Option<String> {
    if answer.contains([';', '\n'])
        || !q.contains("empty string")
        || !q.starts_with("Does ")
        || !q.contains("return")
        || evidence.len() != roots.len()
        || !answer.contains("empty string")
        || !answer.contains("by calling")
    {
        return None;
    }
    let first = answer.split(". ").next()?;
    if [
        " not ",
        " never ",
        " unless ",
        " non-empty ",
        " might ",
        " would ",
    ]
    .iter()
    .any(|w| first.contains(w))
    {
        return None;
    }
    let mut candidates = evidence
        .iter()
        .zip(roots)
        .flat_map(|(e, r)| {
            super::super::ast::snippets(e)
                .into_iter()
                .map(move |s| (s, *r))
        })
        .filter(|(s, _)| s.path.ends_with(".py") && q.contains(&format!(".{} ", s.name)));
    let (entry, dir) = candidates.next()?;
    if candidates.next().is_some() {
        return None;
    }
    let root = Path::new(dir);
    let path = root.join(".infigraph/graph");
    if !root.is_absolute() || path.canonicalize().ok()? != path {
        return None;
    }
    let source = receipt(&GraphStore::open_read_only(&path).ok()?, root, &entry)?;
    let tree = parse(&source)?;
    let mut cursor = tree.root_node().walk();
    for class in tree
        .root_node()
        .named_children(&mut cursor)
        .filter(|c| c.kind() == "class_definition")
    {
        let owner = &source[class.child_by_field_name("name")?.byte_range()];
        let method = format!("{owner}.{}", entry.name);
        if !q.split_whitespace().any(|w| w.trim_matches('`') == method) || !first.contains(&method)
        {
            continue;
        }
        let body = class.child_by_field_name("body")?;
        let mut walk = body.walk();
        for f in body
            .named_children(&mut walk)
            .filter(|n| n.kind() == "function_definition")
        {
            if source[f.byte_range()].trim() != entry.source.trim() {
                continue;
            }
            let call = empty_call(f, &source)?;
            let callee = call.split_once('(')?.0.rsplit('.').next()?;
            if !first.contains("empty string")
                || first.contains(" and ")
                || answer.split(". ").skip(1).any(|s| {
                    let s = s.replace('`', "");
                    s.contains(" and ")
                        || !(s.starts_with("Since ")
                            && s.contains("empty")
                            && s.contains(&format!("{callee} returns "))
                            || s.starts_with("The method then returns an empty string")
                            || s.starts_with("Missing evidence:")
                                && s.contains(callee)
                                && s.contains("empty string"))
                })
            {
                return None;
            }
            if first
                .trim_end_matches('.')
                .replace('`', "")
                .ends_with(&format!("by calling {call}"))
            {
                return Some(format!(
                    "For an empty string, `{method}` returns `\"\"` before calling `{call}`."
                ));
            }
        }
    }
    None
}

#[cfg(test)]
#[test]
fn empty_string_guard_requires_immediate_pure_path() {
    let check = |s: &str| {
        parse(s)
            .and_then(|tree| empty_call(tree.root_node().named_child(0)?, s))
            .is_some()
    };
    let src = "def read(self, s):\n    if not s:\n        return ''\n    doc = self.load(s)";
    assert!(check(src));
    for altered in [
        src.replace("not s", "not other"),
        src.replace("if not", "self.log(s)\n    if not"),
        src.replace("return ''", "return 'default'"),
        src.replace("self, s", "self, s, x"),
        src.replace("doc =", "yield 1\n    doc ="),
    ] {
        assert!(!check(&altered));
    }
}
