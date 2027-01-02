//! Static transport identity. Never launch the command or read the user's environment.
use super::{arg, only, text, Map, Set, Site, ToolSite};
use std::{fs, path::Path};
use tree_sitter::Node;

#[path = "mcp_config.rs"]
mod mcp_config;
#[path = "mcp_endpoint.rs"]
mod mcp_endpoint;

#[derive(Clone)]
enum Identity {
    Local(Launch),
    Remote(&'static str, String),
    Defaults(String, String),
    DynamicStdio,
    Ambiguous,
}

#[derive(Default)]
pub(super) struct Index {
    clients: Map<(String, String), Map<usize, Identity>>,
    urls: Map<(String, String), Set<String>>,
    providers: Map<(String, String), Package>,
    hints: Map<(String, String), Set<String>>,
}

#[derive(Clone)]
struct Launch {
    command: String,
    source: &'static str,
    install: Option<(String, String)>,
}

struct Package {
    names: Set<String>,
    directory: String,
}

pub(super) const MANIFESTS: [&str; 2] = ["pyproject.toml", "package.json"];

fn read(root: &Path, path: &Path) -> Option<String> {
    let p = root.join(path).canonicalize().ok()?;
    if !p.starts_with(root) || !p.is_file() || p.metadata().ok()?.len() > 2_000_000 {
        return None;
    }
    fs::read_to_string(p).ok()
}

fn package(root: &Path, file: &str) -> Option<Package> {
    let python = file.ends_with(".py");
    let manifest = MANIFESTS[usize::from(!python)];
    for dir in Path::new(file).parent()?.ancestors() {
        let Some(data) = read(root, &dir.join(manifest)) else {
            continue;
        };
        let mut names = Set::new();
        if python {
            let m = data.parse::<toml::Value>().ok()?;
            let project = m.get("project")?;
            if let Some(name) = project.get("name").and_then(|v| v.as_str()) {
                names.insert(name.to_owned());
            }
            if let Some(scripts) = project.get("scripts").and_then(|v| v.as_table()) {
                names.extend(scripts.keys().cloned());
            }
        } else {
            let m = serde_json::from_str::<serde_json::Value>(&data).ok()?;
            if let Some(name) = m["name"].as_str() {
                names.insert(name.to_owned());
            }
            if let Some(bins) = m["bin"].as_object() {
                names.extend(bins.keys().cloned());
            }
        }
        return Some(Package {
            names,
            directory: dir.to_str()?.replace('\\', "/"),
        });
    }
    None
}

fn field<'a>(src: &str, args: Node<'a>, name: &str) -> Option<Node<'a>> {
    let mut c = args.walk();
    let result = only(args.named_children(&mut c).filter_map(|n| {
        if n.kind() == "shorthand_property_identifier" && text(src, n) == name {
            return Some(n);
        }
        let key = n
            .child_by_field_name("name")
            .or_else(|| n.child_by_field_name("key"))?;
        (text(src, key).trim_matches(['\'', '"']) == name)
            .then(|| n.child_by_field_name("value"))?
    }));
    result
}

fn literal<'a>(src: &'a str, n: Node) -> Option<&'a str> {
    let s = text(src, n);
    if n.kind() != "string" || s.len() < 2 || !s.starts_with(['\'', '"']) || s.contains('\\') {
        return None;
    }
    s.get(1..s.len() - 1)
}

fn scope(mut node: Node) -> usize {
    while let Some(parent) = node.parent() {
        if matches!(
            parent.kind(),
            "function_definition"
                | "function_declaration"
                | "method_definition"
                | "arrow_function"
                | "function_expression"
        ) {
            return parent.id();
        }
        node = parent;
    }
    node.id()
}

type Bindings<'s, 't> = Map<(usize, &'s str), Option<Node<'t>>>;

struct File<'s, 't> {
    src: &'s str,
    root: Node<'t>,
    bindings: Bindings<'s, 't>,
    calls: Vec<Node<'t>>,
}

fn method<'a>(src: &'a str, n: Node) -> Option<&'a str> {
    let callee = n
        .child_by_field_name("function")
        .or_else(|| n.child_by_field_name("constructor"))?;
    text(src, callee).rsplit('.').next()
}

fn receiver<'a>(src: &'a str, n: Node) -> Option<&'a str> {
    Some(text(
        src,
        n.child_by_field_name("function")?
            .child_by_field_name("object")?,
    ))
}

fn transport(name: &str) -> bool {
    matches!(
        name,
        "StreamableHttpTransport"
            | "SSETransport"
            | "StdioTransport"
            | "StdioServerParameters"
            | "StdioClientTransport"
            | "StreamableHTTPClientTransport"
            | "SSEClientTransport"
            | "streamablehttp_client"
            | "streamable_http_client"
            | "sse_client"
    )
}

impl<'s, 't> File<'s, 't> {
    fn parse(src: &'s str, root: Node<'t>) -> Self {
        let mut f = Self {
            src,
            root,
            bindings: Map::new(),
            calls: vec![],
        };
        let mut nodes = vec![root];
        while let Some(n) = nodes.pop() {
            match n.kind() {
                "assignment" | "assignment_expression" | "variable_declarator" => {
                    if let Some(id) = n
                        .child_by_field_name("left")
                        .or_else(|| n.child_by_field_name("name"))
                    {
                        let value = n
                            .child_by_field_name("right")
                            .or_else(|| n.child_by_field_name("value"));
                        f.bindings
                            .entry((scope(n), text(src, id)))
                            .and_modify(|v| *v = None)
                            .or_insert(value);
                    }
                }
                "call" | "new_expression" | "call_expression" => f.calls.push(n),
                _ => (),
            }
            let mut c = n.walk();
            nodes.extend(n.named_children(&mut c));
        }
        f
    }

    fn value(&self, mut n: Node<'t>) -> Option<Node<'t>> {
        for _ in 0..8 {
            if !matches!(
                n.kind(),
                "identifier" | "shorthand_property_identifier" | "member_expression" | "attribute"
            ) {
                return Some(n);
            }
            let name = text(self.src, n);
            if name.starts_with("process.env.") {
                return Some(n);
            }
            n = self
                .bindings
                .get(&(scope(n), name))
                .or_else(|| self.bindings.get(&(self.root.id(), name)))
                .copied()
                .flatten()
                .filter(|v| v.end_byte() <= n.start_byte())?;
        }
        None
    }

    // Match the actual session to its read/write pair, including nested async-with blocks.
    fn session(&self, call: Node<'t>, client: &str) -> Option<Node<'t>> {
        let mut parent = call;
        let mut streams = None;
        while let Some(p) = parent.parent() {
            parent = p;
            if p.kind() != "with_statement" {
                continue;
            }
            let clause = p.named_child(0)?;
            for i in (0..clause.named_child_count()).rev() {
                let Some(pattern) = clause.named_child(i as u32)?.child_by_field_name("value")
                else {
                    continue;
                };
                let Some(alias) = pattern.child_by_field_name("alias") else {
                    continue;
                };
                let candidate = pattern.named_child(0)?;
                if let Some((read, write)) = streams {
                    let target = alias.named_child(0)?;
                    let first = target.named_child(0).unwrap_or(target);
                    if text(self.src, first) == read
                        && target
                            .named_child(1)
                            .is_some_and(|v| text(self.src, v) == write)
                    {
                        return if method(self.src, candidate) == Some("stdio_client") {
                            self.value(arg(candidate, 0)?)
                        } else {
                            self.value(candidate)
                        };
                    }
                } else if text(self.src, alias) == client {
                    if method(self.src, candidate) != Some("ClientSession") {
                        return self.value(candidate);
                    }
                    streams = Some((
                        text(self.src, arg(candidate, 0)?),
                        text(self.src, arg(candidate, 1)?),
                    ));
                }
            }
        }
        None
    }

    fn endpoint(&self, n: Node<'t>) -> Option<String> {
        let mut v = self.value(n)?;
        if method(self.src, v) == Some("URL") {
            if arg(v, 1).is_some() {
                return None;
            }
            v = self.value(arg(v, 0)?)?;
        }
        if v.kind() == "binary_expression"
            && matches!(
                text(self.src, v.child_by_field_name("operator")?),
                "??" | "||"
            )
        {
            v = self.value(v.child_by_field_name("right")?)?;
        }
        if v.kind() == "call"
            && matches!(
                text(self.src, v.child_by_field_name("function")?),
                "os.getenv" | "os.environ.get"
            )
        {
            v = self.value(arg(v, 1)?)?;
        }
        mcp_endpoint::normalize(literal(self.src, v)?)
    }

    fn fallback(&self, call: Node<'t>) -> Option<Identity> {
        let src = self.src;
        let kind = method(src, call)?;
        if matches!(kind, "callTool" | "call_tool") {
            let mut urls = Set::new();
            for n in self
                .calls
                .iter()
                .filter(|&&n| method(src, n) == Some("fetch"))
            {
                if let Some(url) = arg(*n, 0).and_then(|a| self.endpoint(a)) {
                    urls.insert(url);
                }
            }
            if src.contains("tools/call") && urls.len() == 1 {
                return Some(Identity::Remote("HTTP wrapper", urls.pop_first()?));
            }
        }
        if kind != "call_tool" {
            return None;
        }
        if receiver(src, call).is_none() && src.contains("tools/call") {
            let node = self
                .bindings
                .get(&(self.root.id(), "DEFAULT_URL"))?
                .as_ref()?;
            if src.contains("or DEFAULT_URL") && src.contains(r#"get("url")"#) {
                return Some(Identity::Remote("HTTP default", self.endpoint(*node)?));
            }
        }
        // A constructor default belongs only to methods of that same class.
        let mut owner = call;
        while owner.kind() != "class_definition" {
            owner = owner.parent()?;
        }
        let body = owner.child_by_field_name("body")?;
        let mut c = body.walk();
        let init = body.named_children(&mut c).find(|n| {
            n.child_by_field_name("name")
                .is_some_and(|v| text(src, v) == "__init__")
        })?;
        let params = init.child_by_field_name("parameters")?;
        let mut c = params.walk();
        let url = only(params.named_children(&mut c).filter_map(|p| {
            let name = text(src, p.child_by_field_name("name")?);
            if !matches!(name, "url" | "base_url") {
                return None;
            }
            let class = text(src, owner);
            if !(class.contains(&format!("Client(self.{name}"))
                || class.contains("McpHttpClient") && class.contains("super().__init__"))
            {
                return None;
            }
            self.endpoint(p.child_by_field_name("value")?)
        }))?;
        Some(Identity::Remote("HTTP default", url))
    }

    // A client passed into a helper may be built by either branch of an if.
    // Keep both identities so selection requires the same provider for both.
    fn injected_client(&self, call: Node<'t>, client: &str, docs: &str) -> Option<Identity> {
        let src = self.src;
        let mut def = call.parent()?;
        while def.kind() != "function_definition" {
            def = def.parent()?
        }
        if def.parent()? != self.root
            || text(src, def.child_by_field_name("parameters")?.named_child(0)?) != client
        {
            return None;
        }
        let name = text(src, def.child_by_field_name("name")?);
        let invoke = only(
            self.calls
                .iter()
                .copied()
                .filter(|&c| method(src, c) == Some(name)),
        )?;
        let id = arg(invoke, 0)?;
        if id.kind() != "identifier" || receiver(src, invoke).is_some() {
            return None;
        }
        let mut caller = invoke.parent()?;
        while caller.kind() != "function_definition" {
            caller = caller.parent()?
        }
        let mut nodes = vec![caller.child_by_field_name("body")?];
        let mut selected = None;
        let mut choices = Vec::new();
        while let Some(n) = nodes.pop() {
            if n.kind() == "function_definition" {
                continue;
            }
            if n.kind() == "assignment"
                && text(src, n.child_by_field_name("left")?) == text(src, id)
            {
                let mut branch = n.parent()?.parent()?.parent()?;
                if branch.kind() == "else_clause" {
                    branch = branch.parent()?
                }
                if n.end_byte() > invoke.start_byte()
                    || branch.kind() != "if_statement"
                    || selected.is_some_and(|v| v != branch)
                {
                    return None;
                }
                selected = Some(branch);
                let factory = n.child_by_field_name("right")?;
                let f = method(src, factory)?;
                if receiver(src, factory).is_some() || arg(factory, 0).is_some() {
                    return None;
                }
                let function = only(self.root.named_children(&mut self.root.walk()).filter(|v| {
                    v.kind() == "function_definition"
                        && v.child_by_field_name("name")
                            .is_some_and(|k| text(src, k) == f)
                }))?;
                let body = function.child_by_field_name("body")?;
                let ret = body.named_child(body.named_child_count().checked_sub(1)? as u32)?;
                let constructor = ret.named_child(0)?;
                if ret.kind() != "return_statement" || method(src, constructor) != Some("Client") {
                    return None;
                }
                choices.push(self.identify(constructor, docs)?);
            }
            nodes.extend(n.named_children(&mut n.walk()));
        }
        match choices.as_slice() {
            [Identity::Local(l), Identity::Remote(_, url)]
            | [Identity::Remote(_, url), Identity::Local(l)] => {
                Some(Identity::Defaults(l.command.clone(), url.clone()))
            }
            _ => None,
        }
    }

    // Follow a context-manager wrapper's local parameters and provider-specific
    // HTTP branch. A different endpoint must not inherit the stdio match.
    fn wrapped_session(&self, session: Node<'t>, docs: &str) -> Option<Identity> {
        let src = self.src;
        let provider = literal(src, arg(session, 1)?)?;
        let local = self.value(arg(session, 0)?)?;
        if method(src, local) != Some("StdioServerParameters") {
            return None;
        }
        let Identity::Local(launch) = self.identify(local, docs)? else {
            return None;
        };
        let name = method(src, session)?;
        let def = only(
            self.root
                .named_children(&mut self.root.walk())
                .filter_map(|n| {
                    let f = n.child_by_field_name("definition")?;
                    (text(src, f.child_by_field_name("name")?) == name
                        && text(src, n).contains("@asynccontextmanager"))
                    .then_some(f)
                }),
        )?;
        let params = def.child_by_field_name("parameters")?;
        let key = text(src, params.named_child(1)?);
        let calls = |what: &'static str| {
            self.calls
                .iter()
                .copied()
                .filter(move |&c| scope(c) == def.id() && method(src, c) == Some(what))
        };
        let first = text(src, params.named_child(0)?);
        if !calls("Client").any(|c| arg(c, 0).is_some_and(|v| text(src, v) == first)) {
            return None;
        }
        let http = only(calls("streamable_http_client"))?;
        let var = text(src, arg(http, 0)?);
        let body = def.child_by_field_name("body")?;
        let branch = only(body.named_children(&mut body.walk()).filter_map(|n| {
            let cond = n.child_by_field_name("condition")?;
            (cond.kind() == "comparison_operator"
                && cond.child_count() == 3
                && cond.child(1)?.kind() == "=="
                && text(src, cond.named_child(0)?) == key
                && literal(src, cond.named_child(1)?)? == provider)
                .then(|| n.child_by_field_name("consequence"))?
        }))?;
        let url = only(branch.named_children(&mut branch.walk()).filter_map(|s| {
            let a = s.named_child(0)?;
            (text(src, a.child_by_field_name("left")?) == var)
                .then(|| self.endpoint(a.child_by_field_name("right")?))?
        }))?;
        Some(Identity::Defaults(launch.command, url))
    }

    fn resolve(&self, call: Node<'t>, docs: &str) -> Option<Identity> {
        let kind = method(self.src, call)?;
        if matches!(kind, "fetch" | "post") {
            return self
                .endpoint(arg(call, 0)?)
                .map(|url| Identity::Remote("HTTP", url));
        }
        let client = receiver(self.src, call)?;
        let target = if kind == "call_tool" {
            match self.session(call, client) {
                Some(session) => {
                    return self
                        .identify(session, docs)
                        .or_else(|| self.wrapped_session(session, docs))
                }
                None => return self.injected_client(call, client, docs),
            }
        } else {
            let connect = only(self.calls.iter().copied().filter(|&n| {
                n.end_byte() <= call.start_byte()
                    && scope(n) == scope(call)
                    && method(self.src, n) == Some("connect")
                    && receiver(self.src, n) == Some(client)
            }))?;
            self.value(arg(connect, 0)?)
        }?;
        self.identify(target, docs)
    }

    fn identify(&self, n: Node<'t>, docs: &str) -> Option<Identity> {
        if n.has_error() {
            return None;
        }
        let n = if method(self.src, n) == Some("Client") {
            let v = self.value(arg(n, 0)?)?;
            if let Some(url) = self.endpoint(v) {
                return Some(Identity::Remote("HTTP", url));
            }
            v
        } else {
            n
        };
        let name = method(self.src, n)?;
        if matches!(
            name,
            "StdioTransport" | "StdioClientTransport" | "StdioServerParameters"
        ) {
            let args = if name != "StdioClientTransport" {
                n.child_by_field_name("arguments")?
            } else {
                arg(n, 0)?
            };
            return self.launch(args, docs).map(Identity::Local);
        }
        let kind = match name {
            "SSETransport" | "SSEClientTransport" | "sse_client" => "SSE",
            "StreamableHTTPClientTransport"
            | "streamablehttp_client"
            | "streamable_http_client"
            | "StreamableHttpTransport" => "HTTP",
            _ => return None,
        };
        let args = n.child_by_field_name("arguments")?;
        let url = field(self.src, args, "url").or_else(|| arg(n, 0))?;
        Some(Identity::Remote(kind, self.endpoint(url)?))
    }

    fn launch(&self, args: Node<'t>, docs: &str) -> Option<Launch> {
        let src = self.src;
        let value = |name: &str| self.value(field(src, args, name)?);
        let mut cmd = value("command")?;
        let mut source = "command";
        let mut documented = None;
        if cmd.kind() == "call"
            && matches!(
                text(src, cmd.child_by_field_name("function")?),
                "os.getenv" | "os.environ.get"
            )
            && arg(cmd, 1).is_some()
        {
            source = "default";
            cmd = arg(cmd, 1)?;
        }
        if cmd.kind() == "call"
            && text(src, cmd.child_by_field_name("function")?) == "os.path.expanduser"
        {
            cmd = arg(cmd, 0)?;
        }
        let program = if let Some(s) = literal(src, cmd) {
            s.to_owned()
        } else {
            let var = if let Some(v) = text(src, cmd).strip_prefix("process.env.") {
                v
            } else if matches!(
                text(src, cmd.child_by_field_name("function")?),
                "os.getenv" | "os.environ.get"
            ) {
                literal(src, arg(cmd, 0)?)?
            } else {
                return None;
            };
            let argv = value("args")?;
            let args_key = format!("{var}_ARGS");
            if !text(src, argv)
                .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                .any(|word| word == args_key)
            {
                return None;
            }
            let (program, params) = only(docs.split("```toml").skip(1).filter_map(|chunk| {
                let table = chunk.split_once("```")?.0.parse::<toml::Value>().ok()?;
                let (program, params) = only(
                    table
                        .get("mcp_servers")?
                        .as_table()?
                        .values()
                        .filter_map(|v| {
                            let env = v.get("env")?;
                            Some((
                                env.get(var)?.as_str()?.to_owned(),
                                env.get(&args_key)?.as_str()?.to_owned(),
                            ))
                        }),
                )?;
                Some((program, serde_json::from_str::<Vec<String>>(&params).ok()?))
            }))?;
            source = "documented env";
            documented = Some(params);
            program
        };
        let exe = program.rsplit(['/', '\\']).next()?.trim_end_matches(".exe");
        let command = match exe {
            "uvx" | "npx" => {
                let params = if let Some(v) = documented {
                    v
                } else {
                    let list = value("args")?;
                    if !matches!(list.kind(), "list" | "array") {
                        return None;
                    }
                    let mut c = list.walk();
                    let values = list
                        .named_children(&mut c)
                        .map(|n| literal(src, n).map(str::to_owned))
                        .collect::<Option<Vec<_>>>()?;
                    values
                };
                let package = params.iter().find(|p| {
                    !matches!(p.as_str(), "-y" | "--yes" | "--offline" | "--no-install")
                })?;
                if package.starts_with('-') {
                    return None;
                }
                match package.rsplit_once('@') {
                    Some((name, _)) if !name.is_empty() => name.to_owned(),
                    _ => package.clone(),
                }
            }
            "" | "node" | "python" | "python3" | "uv" | "npm" | "sh" | "bash" => return None,
            s => s.to_owned(),
        };
        // A VCS install can select a subproject even when two distributions export the same executable.
        let mut installs = docs
            .lines()
            .filter(|l| l.contains("pip install"))
            .filter_map(|l| {
                let url = l.split_once("git+https://")?.1;
                let (project, path) = url.split_once(".git#subdirectory=")?;
                let slug = project.rsplit('/').next()?;
                let dir = path.split(['"', '\'', '`', ' ']).next()?;
                (slug.replace('_', "-") == command.replace('_', "-"))
                    .then(|| (slug.to_owned(), dir.to_owned()))
            });
        let install = installs.next();
        if installs.next().is_some() {
            return None;
        }
        Some(Launch {
            command,
            source,
            install,
        })
    }
}

fn parse(src: &str, python: bool) -> Option<tree_sitter::Tree> {
    let mut parser = tree_sitter::Parser::new();
    parser
        .set_language(
            &(if python {
                tree_sitter_python::LANGUAGE
            } else {
                tree_sitter_typescript::LANGUAGE_TYPESCRIPT
            })
            .into(),
        )
        .ok()?;
    parser.parse(src, None)
}

#[cfg(test)]
fn launch(src: &str, python: bool, docs: &str) -> Option<Launch> {
    let tree = parse(src, python)?;
    let f = File::parse(src, tree.root_node());
    let n = only(
        f.calls
            .iter()
            .copied()
            .filter(|n| method(src, *n).is_some_and(transport)),
    )?;
    match f.identify(n, docs)? {
        Identity::Local(l) => Some(l),
        _ => None,
    }
}

// Some generated wrappers take a client argument and publish the original
// tool and endpoint together. Accept only adjacent, top-level metadata.
fn generated_source(file: &File<'_, '_>, tool: &str) -> Option<Identity> {
    let mut cursor = file.root.walk();
    let mut previous = false;
    let mut result = None;
    for n in file.root.named_children(&mut cursor) {
        if n.kind() != "comment" {
            if !matches!(n.kind(), "import_statement" | "expression_statement") {
                break;
            }
            previous = false;
            continue;
        }
        let line = text(file.src, n).trim_start_matches('/').trim();
        if previous {
            if let Some(url) = line.strip_prefix("Source:") {
                if result.is_some() {
                    return None;
                }
                result = Some(Identity::Remote(
                    "generated HTTP source",
                    mcp_endpoint::normalize(url)?,
                ));
            }
        }
        previous = line
            .split_once("MCP tool:")
            .is_some_and(|(label, name)| label.contains("generated") && name.trim() == tool);
    }
    result
}

// For a runtime command, explicit adapter and launcher names can corroborate
// a unique tool. They never disambiguate two registrations.
fn stdio_hints(src: &str) -> Set<String> {
    let mut hints = Set::new();
    for line in src.lines() {
        let lower = line.to_ascii_lowercase();
        let words: Vec<_> = lower
            .split(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '-' | '_' | '@' | '/'))
            .filter(|w| !w.is_empty())
            .collect();
        for pair in words.windows(2) {
            match pair {
                ["uvx" | "npx", pkg] => {
                    hints.insert(pkg.to_string());
                }
                [name, "mcp"] | ["mcp", name] if name.len() > 2 => {
                    hints.insert(format!("{name}-mcp"));
                }
                _ => (),
            }
        }
    }
    hints
}

impl Index {
    pub(super) fn collect(
        &mut self,
        root: &Path,
        repo: &str,
        file: &str,
        src: &str,
        tools: &[ToolSite],
    ) {
        if tools.is_empty() {
            return;
        }
        let key = (repo.to_owned(), file.to_owned());
        if tools.iter().any(|t| t.provider) {
            self.urls
                .insert(key.clone(), mcp_endpoint::endpoints(root, file, src));
            if let Some(p) = package(root, file) {
                self.providers.insert(key.clone(), p);
            }
        }
        if !tools.iter().any(|t| !t.provider) {
            return;
        }
        let Some(tree) = parse(src, file.ends_with(".py")) else {
            return;
        };
        let f = File::parse(src, tree.root_node());
        let docs = read(root, Path::new("README.md")).unwrap_or_default();
        let transports: Vec<_> = f
            .calls
            .iter()
            .copied()
            .filter(|n| method(src, *n).is_some_and(transport))
            .collect();
        let config = std::cell::OnceCell::new();
        let mut resolved = Map::new();
        for tool in tools.iter().filter(|t| !t.provider) {
            let call = f.calls.iter().find(|n| n.start_byte() == tool.offset);
            let identity = tool
                .endpoint
                .as_deref()
                .and_then(mcp_endpoint::normalize)
                .map(|url| Identity::Remote("HTTP", url))
                .or_else(|| call.and_then(|&n| f.resolve(n, &docs)))
                .or_else(|| {
                    config
                        .get_or_init(|| mcp_config::resolve(root, file, &f, &transports))
                        .clone()
                })
                .or_else(|| match transports.as_slice() {
                    [one] => Some(f.identify(*one, &docs).unwrap_or_else(|| {
                        if matches!(
                            method(src, *one),
                            Some(
                                "StdioServerParameters" | "StdioTransport" | "StdioClientTransport"
                            )
                        ) {
                            if let Some(command) = mcp_config::project_launcher(root, src) {
                                return Identity::Local(Launch {
                                    command,
                                    source: "project stdio default",
                                    install: None,
                                });
                            }
                            self.hints
                                .entry(key.clone())
                                .or_insert_with(|| stdio_hints(src));
                            Identity::DynamicStdio
                        } else {
                            Identity::Ambiguous
                        }
                    })),
                    [_, _, ..] => Some(Identity::Ambiguous),
                    [] => call
                        .and_then(|&n| f.fallback(n))
                        .or_else(|| generated_source(&f, tool.name.as_deref()?)),
                });
            if let Some(i) = identity {
                resolved.insert(tool.offset, i);
            }
        }
        if !resolved.is_empty() {
            self.clients.insert(key, resolved);
        }
    }
    pub(super) fn select(
        &self,
        call: &Site,
        routes: &[Site],
        matches: &mut Vec<usize>,
    ) -> Option<String> {
        let identity = self
            .clients
            .get(&(call.repo.clone(), call.file.clone()))?
            .get(&call.offset)?;
        if matches.iter().any(|&i| routes[i].repo == call.repo) {
            return None;
        }
        let client = match identity {
            Identity::Remote(kind, url) => {
                matches.retain(|&i| {
                    let r = &routes[i];
                    self.urls
                        .get(&(r.repo.clone(), r.file.clone()))
                        .is_some_and(|urls| urls.contains(url))
                });
                return Some(format!("{kind} {}", url.split('/').nth(2)?));
            }
            Identity::Defaults(command, url) => {
                matches.retain(|&i| {
                    let r = &routes[i];
                    let key = (r.repo.clone(), r.file.clone());
                    self.providers
                        .get(&key)
                        .is_some_and(|p| p.names.contains(command))
                        && self.urls.get(&key).is_some_and(|urls| urls.contains(url))
                });
                return Some(format!("stdio + HTTP defaults {}", url.split('/').nth(2)?));
            }
            Identity::DynamicStdio => {
                if let [i] = matches.as_slice() {
                    let r = &routes[*i];
                    if let Some(pkg) = self.providers.get(&(r.repo.clone(), r.file.clone())) {
                        let hints = &self.hints[&(call.repo.clone(), call.file.clone())];
                        if hints.contains(&r.repo.to_ascii_lowercase())
                            || !pkg.names.is_disjoint(hints)
                        {
                            return Some("unique tool + stdio adapter hint".into());
                        }
                    }
                }
                matches.clear();
                return None;
            }
            Identity::Ambiguous => {
                matches.clear();
                return None;
            }
            Identity::Local(client) => client,
        };
        matches.retain(|&i| {
            let r = &routes[i];
            self.providers
                .get(&(r.repo.clone(), r.file.clone()))
                .is_some_and(|p| {
                    p.names.contains(&client.command)
                        && client
                            .install
                            .as_ref()
                            .is_none_or(|(repo, dir)| repo == &r.repo && dir == &p.directory)
                })
        });
        let via = if client.install.is_some() {
            "documented VCS install"
        } else {
            client.source
        };
        Some(format!("{via} {}", client.command))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_static_launchers_without_running_commands() {
        let ts = r#"new StdioClientTransport({command:"npx",args:["-y","@org/search@1.0"]})"#;
        assert_eq!(launch(ts, false, "").unwrap().command, "@org/search");
        let py = r#"SERVER=os.environ.get("SERVER",os.path.expanduser("~/bin/find"))
def run():
    return StdioServerParameters(command=SERVER,args=[])"#;
        assert_eq!(launch(py, true, "").unwrap().command, "find");
        assert!(launch(&format!("{ts};{ts}"), false, "").is_none());
        assert!(launch("StdioServerParameters(command=choose())", true, "").is_none());
    }

    #[test]
    fn runtime_defaults_must_be_bound_to_the_transport() {
        let py = r#"def run():
    command=os.getenv("UPSTREAM")
    args=json.loads(os.getenv("UPSTREAM_ARGS") or "[]")
    return StdioServerParameters(command=command,args=args)
def unrelated():
    args={}"#;
        let docs = r#"```toml
[mcp_servers.example.env]
UPSTREAM="/bin/uvx"
UPSTREAM_ARGS='["--offline","example-tools"]'
```"#;
        assert_eq!(launch(py, true, docs).unwrap().command, "example-tools");
        let ts = r#"async function bridge() {
            const command=process.env.UPSTREAM;
            const args=JSON.parse(process.env.UPSTREAM_ARGS || '[]');
            return new StdioClientTransport({command,args});
        }"#;
        assert_eq!(launch(ts, false, docs).unwrap().command, "example-tools");
        assert!(launch(py, true, "example-tools").is_none());
        assert!(launch(py, true, &docs.repeat(2)).is_none());
        assert!(launch(&py.replace("UPSTREAM_ARGS", "OTHER_ARGS"), true, docs).is_none());
    }

    #[test]
    fn package_identity_requires_a_unique_registration() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path().canonicalize().unwrap();
        let mut graph = super::super::Graph::default();
        let rows = vec![vec![
            "tools.ts".into(),
            "tools.ts::run".into(),
            "run".into(),
            "Function".into(),
        ]];
        for (repo, bin) in [
            ("client", ""),
            ("a", "find"),
            ("b", "other"),
            ("duplicate", "find"),
        ] {
            fs::write(
                root.join("package.json"),
                format!(r#"{{"bin":{{"{bin}":"index.js"}}}}"#),
            )
            .unwrap();
            let tools = vec![ToolSite {
                endpoint: None,
                name: Some("query".into()),
                function: Some("run".into()),
                line: 1,
                offset: 0,
                callback: None,
                provider: repo != "client",
            }];
            graph.servers.collect(
                &root,
                repo,
                "tools.ts",
                r#"new StdioClientTransport({command:"find"})"#,
                &tools,
            );
            graph.record_tools(repo, "tools.ts", &rows, tools);
            if repo == "b" {
                graph.connect();
                assert_eq!(graph.links.len(), 1);
                assert_eq!(graph.links[0].handler.repo, "a");
                graph.links.clear();
            }
        }
        graph.connect();
        assert!(graph.links.is_empty());
    }
    #[test]
    fn dynamic_stdio_needs_a_named_adapter_or_launcher() {
        assert!(stdio_hints("command=cli").is_empty());
        assert!(stdio_hints("MCP Search adapter").contains("search-mcp"));
        assert!(stdio_hints("Run via uvx search-tools").contains("search-tools"));
    }

    #[test]
    fn generated_source_requires_matching_tool_metadata() {
        let s="// Auto-generated wrapper for MCP tool: search\n// Source: https://server.example/mcp\nexport const wrapper=1;";
        let tree = parse(s, false).unwrap();
        let file = File::parse(s, tree.root_node());
        assert!(generated_source(&file, "search").is_some());
        assert!(generated_source(&file, "unknown").is_none());
    }

    #[test]
    fn same_line_different_clients_never_share_an_endpoint() {
        let src = r#"async function f(){
          const t=new StreamableHTTPClientTransport(new URL("https://example.org/a?key=private"));
          await x.connect(t);
          await y.connect(new SSEClientTransport(new URL("https://example.org/b")));
          await x.callTool({name:'list'}); await y.callTool({name:'list'});
          await z.callTool({name:'list'});
        }"#;
        let tree = parse(src, false).unwrap();
        let file = File::parse(src, tree.root_node());
        let mut calls = file
            .calls
            .iter()
            .copied()
            .filter(|&n| method(src, n) == Some("callTool"))
            .collect::<Vec<_>>();
        calls.sort_by_key(|n| n.start_byte());
        assert_eq!(calls.len(), 3);
        for (n, expected) in calls[..2]
            .iter()
            .zip(["https://example.org/a", "https://example.org/b"])
        {
            let Some(Identity::Remote(_, url)) = file.resolve(*n, "") else {
                panic!("unresolved transport")
            };
            assert_eq!(url, expected);
        }
        assert!(file.resolve(calls[2], "").is_none());
    }

    #[test]
    fn injected_client_needs_both_transport_branches() {
        let src = r#"def local():
    return Client(StdioTransport(command="alpha"))
def web():
    return Client(StreamableHttpTransport(url="https://example.org/mcp"))
async def run(mode):
    if mode:
        c=local()
    else:
        c=web()
    await query(c)
async def query(client):
    await client.call_tool("lookup")
"#;
        let check = |src: &str| {
            let tree = parse(src, true).unwrap();
            let f = File::parse(src, tree.root_node());
            let c = f
                .calls
                .iter()
                .find(|&&c| method(src, c) == Some("call_tool"))
                .unwrap();
            f.resolve(*c, "")
        };
        assert!(
            matches!(check(src),Some(Identity::Defaults(c,u)) if c=="alpha" && u=="https://example.org/mcp")
        );
        assert!(check(&src.replace("c=local()", "c=runtime()")).is_none());
    }
    #[test]
    fn nested_python_sessions_follow_their_stream_pair() {
        let src = r#"async def f():
    async with streamablehttp_client("https://a.test/mcp") as (ra,wa,_):
        async with ClientSession(ra,wa) as a:
            async with sse_client("https://b.test/sse") as (rb,wb):
                async with ClientSession(rb,wb) as b:
                    await a.call_tool("same")
                    await b.call_tool("same")
"#;
        let tree = parse(src, true).unwrap();
        let file = File::parse(src, tree.root_node());
        for (client, expected) in [("a", "https://a.test/mcp"), ("b", "https://b.test/sse")] {
            let call = file
                .calls
                .iter()
                .find(|&&n| receiver(src, n) == Some(client))
                .unwrap();
            let Some(Identity::Remote(_, url)) = file.resolve(*call, "") else {
                panic!("missing session")
            };
            assert_eq!(url, expected);
        }
    }
}
