//! Read-only HTTP, MCP and Kafka graph overlay for an Infigraph group with source checkouts.
use anyhow::{Context, Result};

use super::Registry;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap as Map, BTreeSet as Set},
    fs,
    path::Path,
};
use tree_sitter::Node;

#[path = "http_python.rs"]
mod http_python;
#[path = "kafka.rs"]
mod kafka;
#[path = "kafka_js.rs"]
mod kafka_js;
#[path = "mcp_python.rs"]
mod mcp_python;
#[path = "mcp_server.rs"]
mod mcp_server;
#[path = "mcp_typescript.rs"]
mod mcp_typescript;

#[derive(Debug)]
struct ToolSite {
    endpoint: Option<String>,
    offset: usize,
    name: Option<String>,
    function: Option<String>,
    line: usize,
    provider: bool,
    callback: Option<String>,
}

fn text<'a>(src: &'a str, n: Node<'_>) -> &'a str {
    &src[n.byte_range()]
}

// Match only direct relative imports of indexed sources. TypeScript commonly
// names the emitted .js module in an import from a .ts source.
fn tool_module(root: &Path, files: &Set<String>, file: &str, spec: &str) -> Option<String> {
    if !spec.starts_with("./") && !spec.starts_with("../") {
        return None;
    }
    let base = Path::new(file).parent()?.join(spec);
    let extensions: &[&str] = match base.extension().and_then(|e| e.to_str()) {
        Some("js") | None => &["js", "ts", "tsx"],
        Some("ts") => &["ts"],
        Some("mjs") => &["mjs", "mts"],
        Some("cjs") => &["cjs", "cts"],
        _ => return None,
    };
    let path = only(extensions.iter().filter_map(|ext| {
        let path = root.join(base.with_extension(ext)).canonicalize().ok()?;
        let rel = path.strip_prefix(root).ok()?.to_str()?.replace('\\', "/");
        (files.contains(&rel) && !test_file(&rel)).then_some(path)
    }))?;
    fs::read_to_string(path).ok()
}

fn overlay_file(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|x| x.to_str()),
        Some("go" | "ts" | "tsx" | "py" | "js" | "jsx" | "mjs" | "cjs" | "mts" | "cts")
    )
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Config {
    helpers: Vec<String>,
    clients: Vec<String>,
    contracts: Vec<String>,
    // Optional adapters for scoped Gorilla routes and fetch-style clients.
    routers: Map<String, String>,
    builders: Map<String, String>,
    query_builders: Vec<String>,
}
#[derive(Serialize, Deserialize, Clone)]
struct Site {
    #[serde(skip)]
    brokers: Set<String>,
    #[serde(skip)]
    offset: usize,
    repo: String,
    key: String,
    symbol: Option<String>,
    file: String,
    line: usize,
}
#[derive(Default, Serialize)]
pub struct Graph {
    #[serde(skip)]
    servers: mcp_server::Index,
    routes: Vec<Site>,
    calls: Vec<Site>,
    contracts: Map<String, Map<String, String>>,
    issues: Set<String>,
    pub links: Vec<Link>,
    unused: Vec<Site>,
}
#[derive(Serialize, Deserialize)]
pub struct Link {
    caller: Site,
    handler: Site,
    operation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    server_identity: Option<String>,
}

fn test_file(path: &str) -> bool {
    path.split('/').any(|s| {
        matches!(s, "test" | "tests" | "__tests__" | "__mocks__" | "testdata")
            || s.ends_with("_test.go")
            || s.ends_with("_test.py")
            || (s.starts_with("test_") && s.ends_with(".py"))
            || s.contains(".test.")
            || s.contains(".spec.")
    })
}

fn key(raw: &str) -> Option<String> {
    let (method, path) = raw.split_once(' ')?;
    let method = method.to_ascii_uppercase();
    if !matches!(
        method.as_str(),
        "GET" | "POST" | "PUT" | "DELETE" | "PATCH" | "HEAD" | "OPTIONS" | "CONNECT" | "TRACE"
    ) || !path.starts_with('/')
        || path.contains(char::is_whitespace)
    {
        return None;
    }
    let path = path.split('?').next()?.trim_end_matches('/');
    Some(format!(
        "{method} {}",
        if path.is_empty() { "/" } else { path }
    ))
}
fn shape(key: &str) -> String {
    key.split('/')
        .map(|s| {
            if s.starts_with(':') || (s.starts_with('{') && s.ends_with('}')) {
                "{}"
            } else {
                s
            }
        })
        .collect::<Vec<_>>()
        .join("/")
}
fn only<T>(mut it: impl Iterator<Item = T>) -> Option<T> {
    let v = it.next()?;
    it.next().is_none().then_some(v)
}
fn arg(n: Node, k: usize) -> Option<Node> {
    let a = n.child_by_field_name("arguments")?;
    let mut c = a.walk();
    let result = a
        .named_children(&mut c)
        .filter(|x| x.kind() != "comment")
        .nth(k);
    result
}
struct File<'a> {
    repo: &'a str,
    file: &'a str,
    src: &'a str,
    config: &'a Config,
    rows: &'a [Vec<String>],
}
// Resolve builder references after collecting definitions so file order does not matter.
#[derive(Default)]
struct Discovery {
    forwards: Vec<(String, String)>,
    prefixes: Map<String, (String, String)>,
}
impl Discovery {
    fn visit(&mut self, f: &File<'_>, n: Node) -> Option<()> {
        let field = |s| n.child_by_field_name(s).map(|x| f.text(x));
        if n.kind() == "assignment_statement" {
            let right = field("right")?;
            let (parent, tail) = right.split_once(".PathPrefix(")?;
            let segment = tail.strip_suffix(").Subrouter()")?;
            let (root, path) = if segment.starts_with('"') && segment.ends_with('"') {
                (parent, segment.trim_matches('"'))
            } else if segment.contains('.') && !segment.contains('(') {
                ("", "")
            } else {
                return None;
            };
            self.prefixes
                .insert(field("left")?.into(), (root.into(), path.into()));
        }
        if n.kind() == "method_definition" {
            let body = n.child_by_field_name("body")?;
            let ret = body.named_child(0)?;
            if ret.kind() != "return_statement" {
                return None;
            }
            let tpl = ret.named_child(0)?;
            if tpl.kind() != "template_string" {
                return None;
            }
            let mut parent = String::new();
            let mut suffix = String::new();
            let mut c = tpl.walk();
            for part in tpl.named_children(&mut c) {
                match part.kind() {
                    "string_fragment" => suffix.push_str(f.text(part)),
                    "template_substitution" => {
                        let expr = part.named_child(0)?;
                        match expr.kind() {
                            "call_expression" if suffix.is_empty() && parent.is_empty() => {
                                parent = f.text(expr.child_by_field_name("function")?).into()
                            }
                            "member_expression"
                                if suffix.is_empty()
                                    && f.text(expr).to_lowercase().contains("version") => {}
                            "identifier" if !suffix.is_empty() => suffix.push_str("{}"),
                            _ => return None,
                        }
                    }
                    _ => return None,
                }
            }
            if suffix.starts_with('/') {
                self.prefixes
                    .insert(format!("this.{}", field("name")?), (parent, suffix));
            }
        }
        if n.kind() == "call_expression" && f.file.ends_with(".go") {
            let target = field("function")?;
            let first = arg(n, 0)?;
            if first.kind() != "identifier" || arg(n, 1).is_none() {
                return None;
            }
            let mut enclosing = n.parent()?;
            while !matches!(
                enclosing.kind(),
                "func_literal" | "function_declaration" | "method_declaration"
            ) {
                enclosing = enclosing.parent()?;
            }
            let param = enclosing
                .child_by_field_name("parameters")?
                .named_child(0)?
                .child_by_field_name("name")?;
            if f.text(param) != f.text(first) {
                return None;
            }
            let name = if enclosing.kind() == "func_literal" {
                let declaration = enclosing.parent()?.parent()?;
                f.text(declaration.child_by_field_name("left")?)
            } else {
                f.text(enclosing.child_by_field_name("name")?)
            };
            self.forwards.push((name.into(), target.into()));
        }
        Some(())
    }
    fn finish(self, cfg: &mut Config) {
        loop {
            let size = cfg.helpers.len();
            for (name, target) in &self.forwards {
                if !cfg.helpers.contains(name)
                    && (target.ends_with(".Handle")
                        || target.ends_with(".HandleFunc")
                        || cfg.helpers.contains(target))
                {
                    cfg.helpers.push(name.clone());
                }
            }
            if size == cfg.helpers.len() {
                break;
            }
        }
        for name in self.prefixes.keys() {
            let mut path = String::new();
            let mut node = name;
            let mut seen = Set::new();
            while seen.insert(node) {
                let Some((parent, segment)) = self.prefixes.get(node) else {
                    break;
                };
                path = format!("{segment}{path}");
                if parent.is_empty() {
                    if name.starts_with("this.") {
                        cfg.builders.entry(name.clone()).or_insert(path);
                    } else {
                        cfg.routers.entry(format!("{name}.Handle")).or_insert(path);
                    }
                    break;
                }
                node = parent;
            }
        }
    }
}

impl File<'_> {
    fn text(&self, n: Node) -> &str {
        &self.src[n.byte_range()]
    }
    fn literal(&self, n: Node) -> Option<&str> {
        let s = self.text(n);
        (matches!(
            n.kind(),
            "string" | "interpreted_string_literal" | "raw_string_literal" | "template_string"
        ) && s.len() >= 2
            && !s.contains("${"))
        .then(|| &s[1..s.len() - 1])
    }
    fn prop<'a>(&self, n: Node<'a>, name: &str) -> Option<Node<'a>> {
        let mut c = n.walk();
        for field in n.named_children(&mut c) {
            let k = field
                .child_by_field_name("key")
                .or_else(|| field.child_by_field_name("name"));
            if k.is_some_and(|k| self.literal(k).unwrap_or(self.text(k)) == name) {
                let v = field
                    .child_by_field_name("value")
                    .or_else(|| field.child_by_field_name("type"))?;
                return if v.kind() == "type_annotation" {
                    v.named_child(0)
                } else {
                    Some(v)
                };
            }
        }
        None
    }
    fn contract(&self, n: Node, g: &mut Graph) -> Option<()> {
        let k = n
            .child_by_field_name("key")
            .or_else(|| n.child_by_field_name("name"))?;
        let route = key(self.literal(k)?)?;
        let body = n
            .child_by_field_name("value")
            .or_else(|| n.child_by_field_name("type")?.named_child(0))?;
        let id = self.text(self.prop(body, "id")?).trim_matches(['\'', '"']);
        let ids = g.contracts.entry(route.clone()).or_default();
        if ids.insert(self.repo.into(), id.into()).is_some() || ids.values().any(|v| v != id) {
            g.issues.insert(format!("conflicting contract: {route}"));
        }
        if let Some(params) = self.prop(body, "params") {
            let declared: Set<_> = self
                .text(params)
                .trim_matches(['[', ']'])
                .split(',')
                .map(|s| s.trim().trim_matches(['\'', '"']))
                .filter(|s| !s.is_empty())
                .collect();
            let expected: Set<_> = route
                .split('/')
                .filter_map(|s| {
                    s.strip_prefix('{')
                        .and_then(|p| p.strip_suffix('}'))
                        .or_else(|| s.strip_prefix(':'))
                })
                .collect();
            if expected != declared {
                g.issues
                    .insert(format!("parameter drift: {} {route}", self.repo));
            }
        }
        Some(())
    }
    fn fetch(&self, n: Node) -> Option<String> {
        let method = self.literal(self.prop(arg(n, 1)?, "method")?)?;
        let url = arg(n, 0)?;
        if url.kind() == "call_expression" {
            let builder = self.text(url.child_by_field_name("function")?);
            return key(&format!("{method} {}", self.config.builders.get(builder)?));
        }
        let mut path = String::new();
        let mut c = url.walk();
        for part in url.named_children(&mut c) {
            match part.kind() {
                "string_fragment" => path.push_str(self.text(part)),
                "template_substitution" => {
                    let expr = part.named_child(0)?;
                    if path.is_empty()
                        && matches!(self.text(expr), "this.urlVersion" | "this.apiVersion")
                    {
                        continue;
                    }
                    // A leading API origin is separate from the route. Never
                    // discard an arbitrary first path segment or a computed URL.
                    if part.start_byte() == url.start_byte() + 1
                        && matches!(
                            self.text(expr).to_ascii_lowercase().as_str(),
                            "apiurl" | "api_url" | "baseurl" | "base_url"
                        )
                        && part.next_named_sibling().is_some_and(|p| {
                            p.kind() == "string_fragment"
                                && self.text(p).starts_with('/')
                                && !self.text(p).starts_with("//")
                        })
                    {
                        continue;
                    }
                    if let Some(fun) = expr.child_by_field_name("function") {
                        let f = self.text(fun);
                        if !self.config.query_builders.iter().any(|x| x == f)
                            && !f.to_lowercase().ends_with("querystring")
                        {
                            path.push_str(self.config.builders.get(f)?);
                        }
                    } else if expr.kind() == "identifier" {
                        path.push_str("{}")
                    } else {
                        return None;
                    }
                }
                _ => return None,
            }
        }
        key(&format!("{method} {path}"))
    }
    fn caller(&self, mut n: Node) -> Option<String> {
        while let Some(parent) = n.parent() {
            n = parent;
            if matches!(n.kind(), "variable_declarator" | "public_field_definition")
                && !n
                    .child_by_field_name("value")
                    .is_some_and(|v| matches!(v.kind(), "arrow_function" | "function_expression"))
            {
                continue;
            }
            if matches!(
                n.kind(),
                "method_definition"
                    | "method_declaration"
                    | "function_declaration"
                    | "public_field_definition"
                    | "variable_declarator"
            ) {
                let name = self.text(n.child_by_field_name("name")?);
                let mut matches = self.rows.iter().filter(|r| {
                    r[0] == self.file
                        && r[2] == name
                        && matches!(r[3].as_str(), "Function" | "Method" | "Variable")
                });
                let first = matches.next()?;
                return matches
                    .next()
                    .is_none()
                    .then(|| format!("{}:{}", self.repo, first[1]));
            }
        }
        None
    }
    fn call(&self, n: Node, g: &mut Graph) -> Option<()> {
        let fun = self.text(n.child_by_field_name("function")?);
        let go = self.file.ends_with(".go");
        let config = self.config;
        let first = arg(n, 0)?;
        let go_client = go && fun.ends_with(".Call") && !config.helpers.iter().any(|s| s == fun);
        let (route, symbol) = if go_client {
            (key(self.literal(first)?)?, self.caller(n))
        } else if go {
            let route = if config.helpers.iter().any(|s| s == fun) {
                key(self.literal(first)?)?
            } else {
                let prefix = config.routers.get(fun)?;
                let methods = n.parent()?.parent()?;
                if !self
                    .text(methods.child_by_field_name("function")?)
                    .ends_with(".Methods")
                {
                    return None;
                }
                let m = arg(methods, 0)?;
                let method = self
                    .literal(m)
                    .or_else(|| self.text(m).strip_prefix("http.Method"))?;
                key(&format!("{method} {prefix}{}", self.literal(first)?))?
            };
            let mut handler = arg(n, 1)?;
            while handler.kind() == "call_expression" {
                // Local-router endpoints are unavailable to remote clients.
                if self
                    .text(handler.child_by_field_name("function")?)
                    .ends_with(".APILocal")
                {
                    return None;
                }
                handler = arg(handler, 0)?;
            }
            let name = self.text(handler).rsplit('.').next()?;
            let candidates = self.rows.iter().filter(|r| {
                r[2] == name
                    && r[0].ends_with(".go")
                    && !test_file(&r[0])
                    && (handler.kind() != "identifier"
                        || Path::new(&r[0]).parent() == Path::new(self.file).parent())
                    && matches!(r[3].as_str(), "Method" | "Function")
            });
            (
                route,
                only(candidates).map(|r| format!("{}:{}", self.repo, r[1])),
            )
        } else {
            let method = fun.rsplit('.').next()?;
            if !config.clients.iter().any(|s| s == fun)
                && !matches!(
                    method,
                    "call" | "doFetch" | "fetch" | "request" | "invoke" | "send"
                )
                && !self
                    .literal(first)
                    .is_some_and(|k| g.contracts.contains_key(k))
            {
                return None;
            }
            let route = self
                .literal(first)
                .and_then(key)
                .or_else(|| self.fetch(n))?;
            (route, self.caller(n))
        };
        let site = Site {
            brokers: Set::new(),
            repo: self.repo.into(),
            key: route,
            symbol,
            file: self.file.into(),
            line: n.start_position().row + 1,
            offset: 0,
        };
        if site.symbol.is_none() {
            g.issues.insert(format!(
                "unresolved symbol: {}:{}:{}",
                self.repo, self.file, site.line
            ));
        }
        if go && !go_client {
            g.routes.push(site)
        } else {
            g.calls.push(site)
        }
        Some(())
    }
    fn parse(&self) -> Result<tree_sitter::Tree> {
        let mut parser = tree_sitter::Parser::new();
        let lang = if self.file.ends_with(".go") {
            tree_sitter_go::LANGUAGE
        } else if self.file.ends_with(".tsx") || self.file.ends_with(".jsx") {
            tree_sitter_typescript::LANGUAGE_TSX
        } else {
            tree_sitter_typescript::LANGUAGE_TYPESCRIPT
        };
        parser.set_language(&lang.into())?;
        parser.parse(self.src, None).context("parse failed")
    }
    fn scan(&self, tree: &tree_sitter::Tree, g: &mut Graph) -> Result<()> {
        let contract = self.config.contracts.iter().any(|x| x == self.file);
        let mut stack = vec![tree.root_node()];
        while let Some(n) = stack.pop() {
            if contract || matches!(n.kind(), "property_signature" | "pair") {
                self.contract(n, g);
            } else if n.kind() == "call_expression" {
                self.call(n, g);
            }
            let mut c = n.walk();
            stack.extend(n.named_children(&mut c));
        }
        Ok(())
    }
}
impl Graph {
    fn operation(&self, repo: &str, key: &str) -> Option<&str> {
        self.contracts.get(key)?.get(repo).map(String::as_str)
    }
    fn record_tools(&mut self, repo: &str, file: &str, rows: &[Vec<String>], tools: Vec<ToolSite>) {
        for tool in tools {
            let Some(name) = tool.name.filter(|s| !s.trim().is_empty()) else {
                self.issues
                    .insert(format!("dynamic MCP tool: {repo}:{file}:{}", tool.line));
                continue;
            };
            let symbol = tool
                .callback
                .iter()
                .chain(&tool.function)
                .find_map(|function| {
                    let (target, name) = if tool.provider && file.ends_with(".py") {
                        function.split_once("::").unwrap_or((file, function))
                    } else {
                        (file, function.as_str())
                    };
                    let qualified =
                        (!tool.provider && file.ends_with(".py") && name.contains("::"))
                            .then(|| format!("{file}::{name}"));
                    let ids: Set<_> = rows
                        .iter()
                        .filter(|r| {
                            r[0] == target
                                && qualified.as_ref().map_or(r[2] == name, |id| {
                                    r[1] == *id || r[1].ends_with(&format!("/{id}"))
                                })
                                && matches!(r[3].as_str(), "Function" | "Method" | "Variable")
                        })
                        .map(|r| &r[1])
                        .collect();
                    only(ids.into_iter()).map(|id| format!("{repo}:{id}"))
                });
            if symbol.is_none() {
                self.issues.insert(format!(
                    "unresolved MCP symbol: {repo}:{file}:{} {name}",
                    tool.line
                ));
            }
            let site = Site {
                brokers: Set::new(),
                repo: repo.into(),
                file: file.into(),
                line: tool.line,
                offset: tool.offset,
                key: format!("MCP {name}"),
                symbol,
            };
            if tool.provider {
                self.routes.push(site);
            } else {
                self.calls.push(site);
            }
        }
    }

    fn connect(&mut self) {
        let mut used = Set::new();
        for call in &self.calls {
            if call.key.starts_with("KAFKA ") {
                // Kafka is a fan-out relation. Each compatible subscription is a distinct target.
                let before = self.links.len();
                for (index, route) in self.routes.iter().enumerate() {
                    if route.key != call.key
                        || route.repo == call.repo
                        || route.symbol.is_none()
                        || call.symbol.is_none()
                        || (!call.brokers.is_empty()
                            && !route.brokers.is_empty()
                            && call.brokers.is_disjoint(&route.brokers))
                    {
                        continue;
                    }
                    self.links.push(Link {
                        caller: call.clone(),
                        handler: route.clone(),
                        operation: None,
                        server_identity: None,
                    });
                    used.insert(index);
                }
                if self.links.len() == before {
                    self.issues.insert(format!(
                        "no matched Kafka subscription: {}:{}:{} {}",
                        call.repo, call.file, call.line, call.key
                    ));
                }
                continue;
            }
            let mcp = call.key.starts_with("MCP ");
            let op = self.operation(&call.repo, &call.key);
            let mut best = 0;
            let mut matches = vec![];
            for (index, route) in self.routes.iter().enumerate() {
                // A same-repo registration also makes a remote tool name ambiguous.
                if mcp {
                    if route.key == call.key {
                        matches.push(index);
                    }
                    continue;
                }
                if route.repo == call.repo
                    || route.key.split_whitespace().next() != call.key.split_whitespace().next()
                {
                    continue;
                }
                let other = self.operation(&route.repo, &route.key);
                if matches!((op,other),(Some(a),Some(b)) if a!=b) {
                    continue;
                }
                let score = if route.key == call.key {
                    3
                } else if op.is_some() && op == other {
                    2
                } else if shape(&route.key) == shape(&call.key) {
                    1
                } else {
                    continue;
                };
                if score > best {
                    matches.clear();
                    best = score;
                }
                if score == best {
                    matches.push(index)
                }
            }
            let had_provider = mcp && !matches.is_empty();
            let server_identity = if had_provider {
                self.servers.select(call, &self.routes, &mut matches)
            } else {
                None
            };
            if matches.len() != 1 {
                self.issues.insert(format!(
                    "{}: {} {}",
                    if matches.is_empty() && had_provider {
                        "unresolved MCP transport"
                    } else if matches.is_empty() {
                        "missing route"
                    } else {
                        "ambiguous route"
                    },
                    call.repo,
                    call.key
                ));
                continue;
            }
            let index = matches[0];
            let route = &self.routes[index];
            if route.repo == call.repo || route.symbol.is_none() || call.symbol.is_none() {
                continue;
            }
            let operation = op
                .or_else(|| self.operation(&route.repo, &route.key))
                .map(String::from);
            if call.key != route.key && !call.key.contains("{}") {
                self.issues
                    .insert(format!("path drift: {} -> {}", call.key, route.key));
            }
            self.links.push(Link {
                caller: call.clone(),
                handler: route.clone(),
                operation,
                server_identity,
            });
            used.insert(index);
        }
        for (i, route) in self.routes.iter().enumerate() {
            if !used.contains(&i) {
                self.unused.push(route.clone());
            }
        }
        for k in self.contracts.keys() {
            if !self.routes.iter().any(|r| r.key == *k) {
                self.issues
                    .insert(format!("contract without implementation: {k}"));
            }
        }
    }
}
pub fn analyze(registry: &Registry, name: &str) -> Result<Graph> {
    analyze_with(registry, name, None)
}

type Active<'a> = (&'a Path, &'a dyn crate::graph::GraphBackend);

fn open_graph(path: &Path) -> Result<crate::Infigraph> {
    let mut db = crate::Infigraph::open(path, crate::lang::LanguageRegistry::new())?;
    db.init_read_only()?;
    Ok(db)
}

fn neo4j() -> bool {
    std::env::var("INFIGRAPH_BACKEND").as_deref() == Ok("neo4j")
}

fn scoped_rows(
    symbols: Vec<(String, String, String, String)>,
    namespace: &str,
) -> Vec<Vec<String>> {
    let prefix = format!("{namespace}/");
    symbols
        .into_iter()
        .filter_map(|(name, id, file, kind)| {
            let relative = file.strip_prefix(&prefix)?;
            if !id.starts_with(&prefix) {
                return None;
            }
            Some(vec![relative.to_owned(), id, name, kind])
        })
        .collect()
}

fn analyze_with(registry: &Registry, name: &str, active: Option<Active<'_>>) -> Result<Graph> {
    let group = registry.groups.get(name).context("unknown group")?;
    let mut g = Graph::default();
    let query="MATCH (s:Symbol) WHERE s.kind IN ['Function','Method','Variable','Class','Interface','Type','Route'] RETURN s.file,s.id,s.name,s.kind";
    for repo in &group.repos {
        let root = registry
            .repos
            .get(repo)
            .context("unknown group member")?
            .path
            .canonicalize()?;
        let rows = if neo4j() {
            // raw_query is unscoped. Always open a separate, repo-filtered reader.
            let ns = super::qualified_group_name(&group.org, repo);
            #[allow(unused_mut)]
            let mut reader = open_graph(&root)?;
            #[cfg(feature = "neo4j")]
            reader.set_repo_filter(&ns);
            let db = reader.backend().context("missing graph")?;
            scoped_rows(db.get_all_symbols()?, &ns)
        } else {
            match active {
                Some((path, db)) if path == root => db.raw_query(query)?,
                _ => open_graph(&root)?
                    .backend()
                    .context("missing graph")?
                    .raw_query(query)?,
            }
        };
        let config_file = root.join(".infigraph-api.json");
        let mut config: Config = if config_file.exists() {
            serde_json::from_slice(&fs::read(config_file)?)?
        } else {
            Config::default()
        };
        let mut discovery = Discovery::default();
        let mut sources = Vec::new();
        let files: Set<_> = rows
            .iter()
            .map(|r| r[0].clone())
            .chain(config.contracts.iter().cloned())
            .collect();
        for file in &files {
            if test_file(file) || !overlay_file(Path::new(file)) {
                continue;
            }
            let Ok(path) = root.join(file).canonicalize() else {
                continue;
            };
            if !path.starts_with(&root) || !path.is_file() {
                continue;
            }
            let src = fs::read_to_string(path)?;
            if file.ends_with(".py") {
                http_python::scan(&mut g, repo, file, &src, &rows);
                kafka::scan(&mut g, repo, file, &src, &rows);
                let tools = mcp_python::extract(&src, file);
                g.servers.collect(&root, repo, file, &src, &tools);
                g.record_tools(repo, file, &rows, tools);
                continue;
            }
            if !file.ends_with(".go") && src.contains("kafkajs") {
                kafka_js::scan(
                    &File {
                        repo,
                        file,
                        src: &src,
                        config: &config,
                        rows: &rows,
                    },
                    &mut g,
                )?;
            }
            if !file.ends_with(".go") && (src.contains("tool") || src.contains("Tool")) {
                let tools = mcp_typescript::extract_with_imports(&src, file, |spec| {
                    tool_module(&root, &files, file, spec)
                });
                g.servers.collect(&root, repo, file, &src, &tools);
                g.record_tools(repo, file, &rows, tools);
            }
            if !matches!(
                file.rsplit('.').next().unwrap_or_default(),
                "go" | "ts" | "tsx"
            ) {
                continue;
            }
            let keyed = src.contains(" /");
            let go = file.ends_with(".go");
            if !go && !keyed && !src.contains("method") && !src.contains('`') {
                continue;
            }
            let f = File {
                repo,
                file,
                src: &src,
                config: &config,
                rows: &rows,
            };
            let tree = f.parse()?;
            let mut stack = vec![tree.root_node()];
            while let Some(n) = stack.pop() {
                discovery.visit(&f, n);
                let mut c = n.walk();
                stack.extend(n.named_children(&mut c));
            }
            // Retain only possible registration, contract or request sites for the second pass.
            if keyed || (go && src.contains(".Handle")) || (!go && src.contains("method")) {
                sources.push((file, src, tree));
            }
        }
        discovery.finish(&mut config);
        for (file, src, tree) in sources {
            let f = File {
                repo,
                file,
                src: &src,
                config: &config,
                rows: &rows,
            };
            f.scan(&tree, &mut g)?;
        }
    }
    g.connect();
    Ok(g)
}
impl Graph {
    pub fn filtered(&self, callers: Option<&str>, callees: Option<&str>) -> Vec<&Link> {
        self.links
            .iter()
            .filter(|l| {
                callers.is_some_and(|s| l.handler.symbol.as_deref() == Some(s))
                    || callees.is_some_and(|s| l.caller.symbol.as_deref() == Some(s))
            })
            .collect()
    }
}
// The derived view belongs to a registry and a precise membership, never to a checkout.
fn cache(registry: &Registry, name: &str) -> Result<std::path::PathBuf> {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    hash.update(name);
    for repo in &registry.groups.get(name).context("unknown group")?.repos {
        hash.update([0]);
        hash.update(repo);
        hash.update([0]);
        hash.update(
            registry
                .repos
                .get(repo)
                .context("unknown member")?
                .path
                .as_os_str()
                .as_encoded_bytes(),
        );
    }
    Ok(super::registry_path()?.with_file_name(format!("http-{:x}.json", hash.finalize())))
}

// Keep the existing JSON list readable by group tools. The stamp binds the source
// manifest to that exact list so a partial write is always a cache miss.
fn snapshot(registry: &Registry, name: &str, active: Option<Active<'_>>) -> Result<Vec<Link>> {
    use sha2::{Digest, Sha256};
    // Remote graphs can change independently of checkout mtimes and local caches.
    if neo4j() {
        return Ok(analyze_with(registry, name, active)?.links);
    }
    let path = cache(registry, name)?;
    let stamp = path.with_extension("stamp");
    let mut h = Sha256::new();
    h.update(b"http-mcp-kafka-snapshot-v12");
    for repo in &registry.groups[name].repos {
        let root = registry.repos[repo].path.canonicalize()?;
        // Opening Kuzu for ordinary queries changes the DB mtime. Use indexed
        // source hashes plus live file metadata so those reads don't invalidate the cache.
        let hashes = match active {
            Some((path, db)) if path == root => db.get_file_hashes()?,
            _ => open_graph(&root)?
                .backend()
                .context("missing graph")?
                .get_file_hashes()?,
        };
        let mut paths = Map::from([(root.join(".infigraph-api.json"), String::new())]);

        paths.insert(root.join(".mcp.json"), String::new());
        let mut directories = Set::new();
        for (file, hash) in hashes {
            let p = Path::new(&file);
            if overlay_file(p)
                && !test_file(&file)
                && p.components()
                    .all(|c| matches!(c, std::path::Component::Normal(_)))
            {
                if let Some(dir) = p.parent() {
                    for d in dir.ancestors() {
                        if !directories.insert(d.to_owned()) {
                            break;
                        }
                    }
                }
                paths.insert(root.join(p), hash);
            }
        }
        for dir in directories {
            for name in mcp_server::MANIFESTS
                .into_iter()
                .chain(["README.md", "server.json"])
            {
                paths.insert(root.join(&dir).join(name), String::new());
            }
        }
        for (p, hash) in paths {
            h.update(hash);
            h.update(p.as_os_str().as_encoded_bytes());
            match fs::metadata(p) {
                Ok(m) => {
                    h.update(m.len().to_le_bytes());
                    h.update(
                        m.modified()?
                            .duration_since(std::time::UNIX_EPOCH)?
                            .as_nanos()
                            .to_le_bytes(),
                    );
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => h.update([0]),
                Err(e) => return Err(e.into()),
            }
        }
    }
    let digest = |bytes: &[u8]| format!("{:x}", h.clone().chain_update(bytes).finalize());
    if active.is_some() {
        if let (Ok(data), Ok(saved)) = (fs::read(&path), fs::read_to_string(&stamp)) {
            if digest(&data) == saved {
                return Ok(serde_json::from_slice(&data)?);
            }
        }
    }
    let links = analyze_with(registry, name, active)?.links;
    let bytes = serde_json::to_vec(&links)?;
    let dir = path.parent().context("registry location")?;
    fs::create_dir_all(dir)?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    std::io::Write::write_all(&mut tmp, &bytes)?;
    tmp.persist(path)?;
    fs::write(stamp, digest(&bytes))?;
    Ok(links)
}

/// Preserve the tool-only view for callers outside the group reporting commands.
pub fn mcp_dependencies(
    registry: &Registry,
    name: &str,
) -> Result<Vec<super::cross_service::CrossServiceDep>> {
    Ok(messaging_dependencies(registry, name)?
        .into_iter()
        .filter(|dep| dep.target_method == "MCP")
        .collect())
}

/// Report method-level MCP and Kafka links separately from configuration-only dependencies.
pub fn messaging_dependencies(
    registry: &Registry,
    name: &str,
) -> Result<Vec<super::cross_service::CrossServiceDep>> {
    let mut deps = Vec::new();
    append_inferred_dependencies(registry, name, &mut deps)?;
    deps.retain(|d| matches!(d.target_method.as_str(), "MCP" | "KAFKA"));
    Ok(deps)
}

/// Add inferred links to both CLI and MCP summaries. Skip HTTP calls already
/// reported from a service contract at the same source symbol and endpoint.
pub fn append_inferred_dependencies(
    registry: &Registry,
    name: &str,
    deps: &mut Vec<super::cross_service::CrossServiceDep>,
) -> Result<()> {
    if registry.groups.get(name).is_none_or(|g| g.repos.len() < 2) {
        return Ok(());
    }
    merge_links(deps, snapshot(registry, name, None)?);
    Ok(())
}

fn merge_links(deps: &mut Vec<super::cross_service::CrossServiceDep>, links: Vec<Link>) {
    let existing: Set<_> = deps
        .iter()
        .map(|d| {
            (
                format!("{}:{}", d.caller_service, d.caller_symbol),
                d.target_service.clone(),
                format!("{} {}", d.target_method, d.target_path),
            )
        })
        .collect();
    deps.extend(links.into_iter().filter_map(|l| {
        let (kind, tool) = l.caller.key.split_once(' ')?;
        let caller_symbol = l.caller.symbol?;
        if !matches!(kind, "MCP" | "KAFKA")
            && existing.contains(&(
                caller_symbol.clone(),
                l.handler.repo.clone(),
                l.caller.key.clone(),
            ))
        {
            return None;
        }
        Some(super::cross_service::CrossServiceDep {
            caller_service: l.caller.repo,
            caller_file: format!("{}:{}", l.caller.file, l.caller.line),
            caller_symbol,
            target_service: l.handler.repo,
            target_method: kind.into(),
            target_path: format!("{tool} ({}:{})", l.handler.symbol?, l.handler.line),
            url_found: l.caller.key,
        })
    }));
}

/// Refresh inferred cross-repository links after indexing all group members.
pub fn refresh(registry: &Registry, name: &str) -> usize {
    if registry.groups.get(name).is_none_or(|g| g.repos.len() < 2) {
        return 0;
    }
    snapshot(registry, name, None)
        .map(|v| v.len())
        .unwrap_or_else(|e| {
            eprintln!("Group API discovery failed for {name}: {e}");
            0
        })
}

pub fn neighbors(
    root: &Path,
    ids: &[String],
    outgoing: bool,
    depth: u32,
    backend: &dyn crate::graph::GraphBackend,
) -> Result<(Set<String>, usize)> {
    let mut result = Set::new();
    let mut checked = 0;
    if depth == 0 {
        return Ok((result, checked));
    }
    let registry = Registry::load()?;
    let root = root.canonicalize()?;

    for (name, group) in &registry.groups {
        let Some(repo) = group.repos.iter().find(|r| {
            registry
                .repos
                .get(*r)
                .is_some_and(|e| e.path.canonicalize().ok().as_ref() == Some(&root))
        }) else {
            continue;
        };
        if group.repos.len() < 2 {
            continue;
        }
        let links = snapshot(&registry, name, Some((&root, backend)))
            .context("group API coverage unavailable")?;
        checked += 1;
        let mut edges = Map::<String, Vec<(&Site, &Link)>>::new();
        for l in &links {
            let (here, there) = if outgoing {
                (&l.caller, &l.handler)
            } else {
                (&l.handler, &l.caller)
            };
            if let Some(id) = &here.symbol {
                edges.entry(id.clone()).or_default().push((there, l));
            }
        }
        if edges.is_empty() {
            continue;
        }
        let via = if links
            .iter()
            .any(|l| l.handler.key.starts_with("MCP ") || l.handler.key.starts_with("KAFKA "))
        {
            "group API"
        } else {
            "HTTP"
        };
        let prefix = |member: &str| format!("{}/", super::qualified_group_name(&group.org, member));
        let mut frontier: Set<_> = ids
            .iter()
            .map(|id| {
                let id = if neo4j() && !id.starts_with(&prefix(repo)) {
                    format!("{}{id}", prefix(repo))
                } else {
                    id.clone()
                };
                (repo.clone(), id)
            })
            .collect();
        let mut seen = frontier.clone();
        let mut opened = Map::new();
        for step in 0..depth {
            let mut next = Set::new();
            for (member, id) in frontier {
                if let Some(sites) = edges.get(&format!("{member}:{id}")) {
                    for (there, l) in sites {
                        let Some(remote) = &there.symbol else {
                            continue;
                        };
                        let Some(symbol) = remote.strip_prefix(&format!("{}:", there.repo)) else {
                            continue;
                        };
                        let key = (there.repo.clone(), symbol.to_owned());
                        // Two different tools can share a registration function and a caller.
                        if !seen.insert(key.clone()) && !next.contains(&key) {
                            continue;
                        }
                        let route = if l.caller.key == l.handler.key {
                            l.handler.key.clone()
                        } else {
                            format!("{} -> {}", l.caller.key, l.handler.key)
                        };
                        let hint = if l.handler.key.starts_with("KAFKA ") {
                            "inferred async"
                        } else if l.handler.key.starts_with("MCP ") {
                            "inferred"
                        } else if shape(&l.caller.key) != shape(&l.handler.key) {
                            "contract drift"
                        } else {
                            "inferred HTTP"
                        };
                        let via_server = l
                            .server_identity
                            .as_ref()
                            .map(|s| format!(", via {s}"))
                            .unwrap_or_default();
                        result.insert(format!(
                            "{remote} [{hint} {route}{via_server}, {}:{}]",
                            there.file, there.line
                        ));
                        next.insert(key);
                    }
                }
                // Local impact in the starting project is already emitted by MCP.
                if outgoing
                    || (member == *repo
                        && (step + 1 == depth || !links.iter().any(|l| l.handler.repo == member)))
                {
                    continue;
                }
                let db = if member == *repo {
                    backend
                } else {
                    if !opened.contains_key(&member) {
                        let entry = registry.repos.get(&member).context("unknown API caller")?;
                        opened.insert(member.clone(), open_graph(&entry.path)?);
                    }
                    opened[&member].backend().context("missing caller graph")?
                };
                for caller in db.callers_of_filtered(&id, false)? {
                    if test_file(&caller) || (neo4j() && !caller.starts_with(&prefix(&member))) {
                        continue;
                    }
                    let key = (member.clone(), caller.clone());
                    if seen.insert(key.clone()) {
                        if member != *repo {
                            result.insert(format!("{member}:{caller} [via {via}]"));
                        }
                        next.insert(key);
                    }
                }
            }
            if next.is_empty() {
                break;
            }
            frontier = next;
        }
    }
    Ok((result, checked))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn scoped_tools_keep_remote_ids_and_reject_other_namespaces() {
        let rows = scoped_rows(
            ["org/api", "org/other", "org/api2"]
                .into_iter()
                .map(|ns| {
                    (
                        "search".into(),
                        format!("{ns}/lib.ts::search"),
                        format!("{ns}/lib.ts"),
                        "Function".into(),
                    )
                })
                .collect(),
            "org/api",
        );
        assert_eq!(
            rows,
            vec![vec![
                "lib.ts",
                "org/api/lib.ts::search",
                "search",
                "Function"
            ]]
        );
    }

    #[test]
    fn gateway_calls_and_public_handlers_use_their_own_package() {
        let config = Config {
            routers: Map::from([("router.Handle".into(), String::new())]),
            ..Config::default()
        };
        let rows = ["api/service.go", "other/service.go"].map(|file| {
            vec![
                file.into(),
                format!("{file}::serve"),
                "serve".into(),
                "Function".into(),
            ]
        });
        let f = File {
            repo: "gateway",
            file: "api/service.go",
            config: &config,
            rows: &rows,
            src: r#"package api
func serve() { client.Call("GET /downstream") }
func register() {
    router.Handle("/public", api.Session(serve)).Methods("GET")
    router.Handle("/public", api.APILocal(serve)).Methods("GET")
}"#,
        };
        let mut graph = Graph::default();
        f.scan(&f.parse().unwrap(), &mut graph).unwrap();
        assert_eq!(graph.routes.len(), 1);
        assert_eq!(graph.calls.len(), 1);
        assert_eq!(
            graph.routes[0].symbol.as_deref(),
            Some("gateway:api/service.go::serve")
        );
        assert_eq!(graph.routes[0].symbol, graph.calls[0].symbol);
        assert_eq!(graph.calls[0].key, "GET /downstream");
    }
    #[test]
    fn resolves_direct_builders_and_versioned_templates() {
        let mut config = Config::default();
        config
            .builders
            .insert("this.route".into(), "/teams/{}".into());
        let f = File {
            repo: "mobile",
            file: "rest.ts",
            config: &config,
            rows: &[],
            src: r#"
            this.doFetch(this.route(id), {method:"GET"});
            this.doFetch(`${this.urlVersion}/config/client?format=old`,{method:"get"});
            this.doFetch(this.unknown(id), {method:"GET"});
        "#,
        };
        let mut graph = Graph::default();
        f.scan(&f.parse().unwrap(), &mut graph).unwrap();
        let keys: Set<_> = graph.calls.iter().map(|s| s.key.as_str()).collect();
        assert_eq!(keys, Set::from(["GET /teams/{}", "GET /config/client"]));
    }
    #[test]
    fn result_variable_is_not_the_caller() {
        let cfg = Config {
            clients: vec!["client.call".into()],
            ..Config::default()
        };
        let data = ["loadMatch", "match"].map(|s| {
            vec![
                "app.ts".into(),
                format!("app.ts::{s}"),
                s.into(),
                "Function".into(),
            ]
        });
        let mut g = Graph::default();
        let f = File {
            repo: "mobile",
            file: "app.ts",
            src: r#"async function loadMatch(){ const match = await client.call("GET /v1/matches/{match_id}", {params:{match_id:id}}); return match; }"#,
            config: &cfg,
            rows: &data,
        };
        f.scan(&f.parse().unwrap(), &mut g).unwrap();
        assert_eq!(
            g.calls[0].symbol.as_deref(),
            Some("mobile:app.ts::loadMatch")
        );
    }
    #[test]
    fn mcp_names_are_exact_and_must_be_unique_across_the_group() {
        let mut g = Graph::default();
        g.calls.push(site("app", "MCP lookup"));
        g.routes.push(site("server", "MCP Lookup"));
        g.connect();
        assert!(g.links.is_empty());
        g.routes.push(site("server", "MCP lookup"));
        g.connect();
        assert_eq!(g.links.len(), 1);
        g.links.clear();
        g.routes.push(site("app", "MCP lookup"));
        g.connect();
        assert!(g.links.is_empty());
        assert!(g.issues.contains("ambiguous route: app MCP lookup"));
    }

    fn site(repo: &str, path: &str) -> Site {
        Site {
            brokers: Set::new(),
            repo: repo.into(),
            key: path.into(),
            symbol: Some(format!("{repo}:handler")),
            file: String::new(),
            line: 1,
            offset: 0,
        }
    }
    #[test]
    fn do_not_guess_when_ambiguous_or_wrong_method() {
        let mut g = Graph::default();
        g.routes.push(site("a", "GET /items/{id}"));
        g.routes.push(site("b", "GET /items/:sku"));
        g.calls.push(site("c", "GET /items/{name}"));
        g.calls.push(site("c", "POST /items/{id}"));
        g.connect();
        assert_eq!(g.issues.len(), 2);
        assert!(g.links.is_empty());
    }
    #[test]
    fn conflicting_contract_ids_block_link() {
        let mut g = Graph::default();
        let k = "GET /orders";
        g.contracts.insert(
            k.into(),
            Map::from([("a".into(), "one".into()), ("b".into(), "two".into())]),
        );
        g.routes.push(site("a", k));
        g.calls.push(site("b", k));
        g.connect();
        assert!(g.links.is_empty());
    }
}
