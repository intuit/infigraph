//! Unprefixed Flask endpoints, including handlers inside application factories.
use super::{arg, key, only, text, Graph, Map, Set, Site};
use tree_sitter::{Node, Parser};

fn scope(mut n: Node) -> usize {
    while let Some(p) = n.parent() {
        if matches!(p.kind(), "function_definition" | "class_definition") {
            return p.id();
        }
        n = p;
    }
    0
}

pub(super) fn scan(g: &mut Graph, repo: &str, file: &str, src: &str, rows: &[Vec<String>]) {
    if !src.contains("flask") || !src.contains('@') {
        return;
    }
    let mut parser = Parser::new();
    if parser
        .set_language(&tree_sitter_python::LANGUAGE.into())
        .is_err()
    {
        return;
    }
    let Some(tree) = parser.parse(src, None) else {
        return;
    };
    let mut stack = vec![tree.root_node()];
    let mut imports = Set::new();
    let mut bindings = Map::<_, Vec<_>>::new();
    let mut registrations = Vec::new();
    let mut decorators = Vec::new();
    let mut functions = Map::new();
    let field = |n: Node, name| n.child_by_field_name(name).map(|v| text(src, v));
    while let Some(n) = stack.pop() {
        let mut c = n.walk();
        stack.extend(n.named_children(&mut c));
        match n.kind() {
            "import_from_statement"
                if scope(n) == 0 && field(n, "module_name") == Some("flask") =>
            {
                for name in n.children_by_field_name("name", &mut c) {
                    imports.insert(text(src, name));
                }
            }
            "assignment" => {
                if let (Some(lhs), Some(rhs)) = (field(n, "left"), n.child_by_field_name("right")) {
                    bindings.entry((scope(n), lhs)).or_default().push(rhs);
                }
            }
            "call" if field(n, "function").is_some_and(|v| v.ends_with(".register_blueprint")) => {
                if let Some(bp) = arg(n, 0).filter(|_| arg(n, 1).is_none()) {
                    registrations.push((scope(n), text(src, bp), field(n, "function").unwrap()));
                }
            }
            "function_definition" => *functions.entry(field(n, "name")).or_insert(0) += 1,
            "decorator" => decorators.push(n),
            _ => {}
        }
    }
    // Do not infer runtime prefixes or resolve aliases and shadowed bindings.
    let constructor = |id, name| {
        let call = only(bindings.get(&(id, name))?.iter().copied())?;
        let f = field(call, "function")?;
        (imports.contains(f) && !text(src, call).contains("url_prefix")).then_some(f)
    };
    for d in decorators {
        let Some(call) = d.named_child(0).filter(|c| c.kind() == "call") else {
            continue;
        };
        let Some((obj, verb)) = field(call, "function").and_then(|s| s.split_once('.')) else {
            continue;
        };
        let id = scope(d);
        match constructor(id, obj) {
            Some("Flask") => {}
            Some("Blueprint")
                if registrations.iter().any(|&(s, b, f)| {
                    id == s
                        && b == obj
                        && constructor(s, f.split('.').next().unwrap_or("")) == Some("Flask")
                }) => {}
            _ => continue,
        }
        let Some(path) =
            arg(call, 0).filter(|v| v.kind() == "string" && v.named_child_count() == 3)
        else {
            continue;
        };
        let Some(value) = path.named_child(1).filter(|v| v.kind() == "string_content") else {
            continue;
        };
        let path = text(src, value);
        if path.contains(['\\', '<', '>', '?', '#']) || arg(call, 1).is_some() {
            continue;
        }
        let Some(route) = key(&format!("{verb} {path}")) else {
            continue;
        };
        let Some(f) = d
            .parent()
            .and_then(|p| p.child_by_field_name("definition"))
            .filter(|f| f.kind() == "function_definition")
        else {
            continue;
        };
        let Some(name) = field(f, "name") else {
            continue;
        };
        if functions.get(&Some(name)) != Some(&1) {
            continue;
        }
        let Some(row) = only(
            rows.iter()
                .filter(|r| r[0] == file && r[2] == name && r[3] == "Function"),
        ) else {
            continue;
        };
        g.routes.push(Site {
            brokers: Set::new(),
            repo: repo.into(),
            key: route,
            symbol: Some(format!("{repo}:{}", row[1])),
            file: file.into(),
            line: d.start_position().row + 1,
            offset: d.start_byte(),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Config, File};
    use super::*;

    const SERVER: &str = r#"from flask import Blueprint, Flask
def factory():
    bp = Blueprint("api", __name__)
    @bp.post("/items")
    @auth
    def save():
        pass
    app = Flask(__name__)
    app.register_blueprint(bp)
    return app
"#;
    const CLIENT: &str = r#"export const send = async (apiUrl: string) => {
        await fetch(`${apiUrl}/items`, {method: "POST"});
    };"#;

    fn graph(server: &str, client: &str) -> Graph {
        let mut g = Graph::default();
        let py = ["api.py", "api.py::save", "save", "Function"]
            .map(String::from)
            .to_vec();
        scan(&mut g, "backend", "api.py", server, &[py]);
        let js = ["app.ts", "app.ts::send", "send", "Variable"]
            .map(String::from)
            .to_vec();
        let f = File {
            repo: "mobile",
            file: "app.ts",
            src: client,
            config: &Config::default(),
            rows: &[js],
        };
        f.scan(&f.parse().unwrap(), &mut g).unwrap();
        g.connect();
        g
    }

    #[test]
    fn links_factory_handler_and_fetch_origin() {
        let g = graph(SERVER, CLIENT);
        assert_eq!(g.links.len(), 1);
        assert_eq!(
            g.links[0].handler.symbol.as_deref(),
            Some("backend:api.py::save")
        );
        assert_eq!(
            g.links[0].caller.symbol.as_deref(),
            Some("mobile:app.ts::send")
        );
        assert_eq!(g.links[0].caller.key, "POST /items");
    }

    #[test]
    fn reports_inferred_http_once_alongside_existing_contracts() {
        let mut deps = Vec::new();
        super::super::merge_links(&mut deps, graph(SERVER, CLIENT).links);
        assert_eq!(deps.len(), 1);
        assert_eq!(deps[0].target_path, "/items (backend:api.py::save:4)");
        assert_eq!(deps[0].target_method, "POST");
        deps[0].caller_symbol = "app.ts::send".into();
        deps[0].target_path = "/items".into();
        super::super::merge_links(&mut deps, graph(SERVER, CLIENT).links);
        assert_eq!(deps.len(), 1);
    }

    #[test]
    fn skips_unknown_origins_and_conflicting_routes() {
        for client in [
            CLIENT.replace("apiUrl", "tenant"),
            CLIENT.replace("/items", "/other"),
            CLIENT.replace("POST", "GET"),
            CLIENT.replace("/items", "//items"),
        ] {
            assert!(graph(SERVER, &client).links.is_empty());
        }
        for server in [
            SERVER.replace("flask", "unrelated"),
            SERVER.replace(
                "register_blueprint(bp)",
                "register_blueprint(bp, url_prefix='/v1')",
            ),
            SERVER.replace(
                "Blueprint(\"api\", __name__)",
                "Blueprint('api', __name__, url_prefix='/v2')",
            ),
            SERVER.replace("@bp.post", "@foreign.post"),
            SERVER.replace("\"/items\"", "route"),
            SERVER.replace("def save", "def other"),
            format!("{SERVER}\ndef save(): pass"),
        ] {
            assert!(graph(&server, CLIENT).links.is_empty(), "{server}");
        }
    }
}
