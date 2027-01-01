use super::{text, ToolSite};
use tree_sitter::{Node, Parser};

fn literal(src: &str, n: Node<'_>) -> Option<String> {
    if n.kind() != "string" || n.named_child_count() != 3 {
        return None;
    }
    let content = n.named_child(1)?;
    let value = text(src, content);
    (content.kind() == "string_content" && !value.contains('\\')).then(|| value.to_owned())
}

type Bindings<'s, 't> = std::collections::HashMap<&'s str, Option<Node<'t>>>;

fn composed(
    src: &str,
    n: Node<'_>,
    bindings: &Bindings<'_, '_>,
    budget: &mut usize,
) -> Option<String> {
    *budget = budget.checked_sub(1)?;
    if n.has_error() {
        return None;
    }
    let mut resolve = |child| composed(src, child, bindings, budget);
    match n.kind() {
        "identifier" => {
            let assignment = bindings.get(text(src, n))?.as_ref()?;
            let stmt = assignment.parent()?;
            let block = stmt.parent()?;
            if stmt.kind() != "expression_statement"
                || !(block.kind() == "module" || block.parent()?.kind() == "function_definition")
            {
                return None;
            }
            if assignment.end_byte() > n.start_byte() || block.end_byte() < n.end_byte() {
                return None;
            }
            resolve(assignment.child_by_field_name("right")?)
        }
        "binary_operator" if n.child_by_field_name("operator")?.kind() == "+" => Some(
            resolve(n.child_by_field_name("left")?)?
                + resolve(n.child_by_field_name("right")?)?.as_str(),
        ),
        "parenthesized_expression" | "concatenated_string" | "string" => {
            let mut out = String::new();
            for child in n.named_children(&mut n.walk()) {
                match child.kind() {
                    "string_start" if text(src, child).contains(['b', 'B']) => return None,
                    "string_start" | "string_end" | "comment" => (),
                    "string_content" if !text(src, child).contains(['\\', '{', '}']) => {
                        out.push_str(text(src, child))
                    }
                    "interpolation" if child.child_count() == 3 => {
                        out.push_str(&resolve(child.child_by_field_name("expression")?)?)
                    }
                    _ => out.push_str(&resolve(child)?),
                }
            }
            Some(out)
        }
        _ => None,
    }
}

fn field<'t>(src: &str, args: Node<'t>, key: &str) -> Option<Node<'t>> {
    let mut cursor = args.walk();
    let mut fields = args.named_children(&mut cursor);
    fields.find_map(|n| {
        let matches = match n.kind() {
            "keyword_argument" => text(src, n.child_by_field_name("name")?) == key,
            "pair" => literal(src, n.child_by_field_name("key")?).as_deref() == Some(key),
            _ => false,
        };
        matches.then(|| n.child_by_field_name("value")).flatten()
    })
}

fn first(args: Node<'_>) -> Option<Node<'_>> {
    let mut cursor = args.walk();
    let mut children = args.named_children(&mut cursor);
    children
        .find(|n| n.kind() != "comment")
        .filter(|n| n.kind() != "keyword_argument")
}

fn client_field(src: &str, owner: &str, call: Node<'_>, bindings: &Bindings<'_, '_>) -> Option<()> {
    let assignment = bindings.get(owner)?.as_ref()?;
    let init = assignment.parent()?.parent()?.parent()?;
    if init.kind() != "function_definition"
        || text(src, init.child_by_field_name("name")?) != "__init__"
    {
        return None;
    }
    let class = init.parent()?.parent()?;
    let constructor = assignment
        .child_by_field_name("right")?
        .child_by_field_name("function")?;
    (class.kind() == "class_definition"
        && class.byte_range().contains(&call.start_byte())
        && text(src, constructor)
            .rsplit('.')
            .next()?
            .eq_ignore_ascii_case("MCPClient"))
    .then_some(())
}

// Require a visible wrapper that forwards its first argument as the RPC tool name.
fn forwarded_name<'a>(src: &'a str, def: Node<'_>, call: Node<'_>, sdk: bool) -> Option<&'a str> {
    let scope = def.parent()?;
    if def.kind() != "function_definition"
        || (scope.kind() != "module"
            && (!scope.byte_range().contains(&call.start_byte())
                || call.start_byte() < def.end_byte()))
    {
        return None;
    }
    let param = first(def.child_by_field_name("parameters")?)?;
    if !matches!(param.kind(), "identifier" | "typed_parameter") {
        return None;
    }
    let name = text(
        src,
        if param.kind() == "typed_parameter" {
            param.named_child(0)?
        } else {
            param
        },
    );
    let body = def.child_by_field_name("body")?;
    for stmt in body.named_children(&mut body.walk()) {
        let Some(assignment) = stmt.named_child(0).filter(|n| n.kind() == "assignment") else {
            continue;
        };
        if text(src, assignment.child_by_field_name("left")?) == name {
            return None;
        }
        let data = assignment.child_by_field_name("right")?;
        if sdk && data.kind() == "await" {
            let inner = data.named_child(0)?;
            if text(src, inner.child_by_field_name("function")?) == "session.call_tool"
                && text(src, first(inner.child_by_field_name("arguments")?)?) == name
            {
                return Some(name);
            }
        }
        if data.kind() != "dictionary"
            || field(src, data, "method")
                .and_then(|n| literal(src, n))
                .as_deref()
                != Some("tools/call")
        {
            continue;
        }
        let forwarded = field(src, field(src, data, "params")?, "name")?;
        return (forwarded.kind() == "identifier" && text(src, forwarded) == name).then_some(name);
    }
    None
}

fn mcp_client_method(src: &str, mut call: Node<'_>) -> bool {
    while let Some(parent) = call.parent() {
        call = parent;
        if parent.kind() == "class_definition" {
            return parent
                .child_by_field_name("superclasses")
                .is_some_and(|bases| {
                    bases.named_children(&mut bases.walk()).any(|base| {
                        matches!(
                            text(src, base)
                                .rsplit('.')
                                .next()
                                .unwrap_or_default()
                                .to_ascii_lowercase()
                                .as_str(),
                            "mcpclient" | "mcphttpclient"
                        )
                    })
                });
        }
    }
    false
}

fn imported_handler(src: &str, file: &str, n: Node<'_>) -> Option<ToolSite> {
    let registration = n.child_by_field_name("function")?;
    let method = registration.child_by_field_name("function")?;
    if !matches!(text(src, method), "mcp.tool" | "server.tool") {
        return None;
    }
    let handler = first(n.child_by_field_name("arguments")?)?;
    if handler.kind() != "identifier" {
        return None;
    }
    let name = text(src, handler);
    let root = n.parent()?.parent()?;
    if root.kind() != "module" {
        return None;
    }
    let mut function = None;
    for stmt in root
        .named_children(&mut root.walk())
        .take_while(|s| s.end_byte() <= n.start_byte())
    {
        if stmt.kind() != "import_from_statement" {
            continue;
        }
        let module = stmt.child_by_field_name("module_name")?;
        if !stmt
            .children_by_field_name("name", &mut stmt.walk())
            .any(|item| text(src, item) == name)
        {
            continue;
        }
        if function.is_some() {
            return None;
        }
        let path = text(src, module);
        let mut dir = std::path::Path::new(file).parent()?;
        let stem = path.trim_start_matches('.');
        for _ in 1..(path.len() - stem.len()) {
            dir = dir.parent()?;
        }
        let file = dir.join(stem.replace('.', "/")).with_extension("py");
        function = Some(format!("{}::{name}", file.to_str()?.replace('\\', "/")));
    }
    let options = registration.child_by_field_name("arguments")?;
    let tool = match field(src, options, "name").or_else(|| first(options)) {
        Some(arg) => literal(src, arg)?,
        None => name.to_owned(),
    };
    Some(ToolSite {
        offset: n.start_byte(),
        endpoint: None,
        name: Some(tool),
        function: Some(function?),
        line: n.start_position().row + 1,
        callback: None,
        provider: true,
    })
}

fn field_default<'a>(src: &str, params: Node<'a>, key: &str) -> Option<Node<'a>> {
    for p in params.named_children(&mut params.walk()) {
        if p.child_by_field_name("name")
            .is_some_and(|n| text(src, n) == key)
        {
            return p.child_by_field_name("value");
        }
    }
    None
}

fn site(
    src: &str,
    n: Node<'_>,
    sdk: bool,
    wire: bool,
    bindings: &Bindings<'_, '_>,
) -> Option<ToolSite> {
    let tool_name = |expr| composed(src, expr, bindings, &mut 64);
    let decorator = n.kind() == "decorator";
    let expr = if decorator { n.named_child(0)? } else { n };
    let args = expr.child_by_field_name("arguments");
    let target = expr.child_by_field_name("function").unwrap_or(expr);
    let (method, owner) =
        if (wire || sdk) && target.kind() == "identifier" && text(src, target) == "call_tool" {
            ("call_tool", "")
        } else {
            (
                text(src, target.child_by_field_name("attribute")?),
                text(src, target.child_by_field_name("object")?),
            )
        };
    let name_of = |f: Node<'_>| {
        f.child_by_field_name("name")
            .map(|id| text(src, id).to_owned())
    };
    let mut line = n.start_position().row + 1;
    if decorator {
        if method != "tool" || !(sdk || owner.contains("mcp") || owner == "server") {
            return None;
        }
        let def = n.parent()?.child_by_field_name("definition")?;
        if def.kind() != "function_definition" {
            return None;
        }
        let function = name_of(def);
        let name = match args.and_then(|a| field(src, a, "name").or_else(|| first(a))) {
            Some(v) => tool_name(v),
            None => function.clone(),
        };
        // A nested decorated function may only have its factory in the symbol index.
        let factory = n
            .parent()?
            .parent()?
            .parent()
            .filter(|owner| owner.kind() == "function_definition")
            .and_then(name_of);
        let (callback, function) = if factory.is_some() {
            (function, factory)
        } else {
            (None, function)
        };
        return Some(ToolSite {
            offset: n.start_byte(),
            endpoint: None,
            name,
            function,
            line,
            callback,
            provider: true,
        });
    }
    let args = args?;
    let mut endpoint = None;

    let name = match method {
        "_post" if wire && owner == "self" => {
            let payload = first(args)?;
            let mut block = n.parent()?;
            while block.kind() != "block" {
                block = block.parent()?;
            }
            let assignment =
                super::only(block.named_children(&mut block.walk()).filter_map(|stmt| {
                    let a = stmt.named_child(0)?;
                    (a.kind() == "assignment"
                        && text(src, a.child_by_field_name("left")?) == text(src, payload))
                    .then_some(a)
                }))?;
            let data = assignment.child_by_field_name("right")?;
            if data.end_byte() > n.start_byte()
                || data.kind() != "dictionary"
                || literal(src, field(src, data, "method")?)? != "tools/call"
                || literal(src, field(src, data, "jsonrpc")?)? != "2.0"
            {
                return None;
            }
            let function = assignment.parent()?.parent()?.parent()?;
            if function.kind() != "function_definition"
                || !function.byte_range().contains(&n.start_byte())
            {
                return None;
            }
            let body = function.parent()?;
            let member = |name: &str| {
                super::only(
                    body.named_children(&mut body.walk())
                        .filter(|f| name_of(*f).as_deref() == Some(name)),
                )
            };
            let post = member("_post")?;
            let post_src = text(src, post);
            if !post_src.contains("json.dumps(")
                || !post_src.contains("self.endpoint")
                || !post_src.contains("Request(")
            {
                return None;
            }
            let init = member("__init__")?;
            if !text(src, init).contains("self.endpoint = endpoint") {
                return None;
            }
            let params = init.child_by_field_name("parameters")?;
            let default = field_default(src, params, "endpoint")?;
            endpoint = Some(tool_name(default)?);
            let tool = field(src, field(src, data, "params")?, "name")?;
            line = tool.start_position().row + 1;
            tool_name(tool)
        }
        "call_tool" if owner.is_empty() => {
            let param = forwarded_name(src, *bindings.get("call_tool")?.as_ref()?, n, sdk)?;
            tool_name(field(src, args, param).or_else(|| first(args))?)
        }
        "add_tool" if sdk || owner.contains("mcp") => {
            let f = first(args).or_else(|| field(src, args, "fn"))?;
            if f.kind() != "identifier" {
                return None;
            }
            let function = Some(text(src, f).to_owned());
            let name = match field(src, args, "name") {
                Some(v) => tool_name(v),
                None => function.clone(),
            };
            return Some(ToolSite {
                offset: n.start_byte(),
                endpoint: None,
                name,
                function,
                line,
                callback: None,
                provider: true,
            });
        }
        "call_tool"
            if sdk
                || owner.contains("mcp")
                || (owner == "self" && mcp_client_method(src, n))
                || (wire
                    && owner.starts_with("self.")
                    && client_field(src, owner, n, bindings).is_some())
                || matches!(
                    owner.rsplit('.').next(),
                    Some("session" | "client" | "tool_client")
                ) =>
        {
            tool_name(
                field(src, args, "name")
                    .or_else(|| field(src, args, "tool_name"))
                    .or_else(|| first(args))?,
            )
        }
        "post" | "send" | "send_json" if wire => {
            let data = field(src, args, "json").or_else(|| first(args))?;
            if literal(src, field(src, data, "method")?)?.as_str() != "tools/call" {
                return None;
            }
            tool_name(field(src, field(src, data, "params")?, "name")?)
        }
        _ => return None,
    };
    let mut parent = n;
    while let Some(p) = parent.parent() {
        parent = p;
        if p.kind() == "function_definition" {
            break;
        }
    }
    Some(ToolSite {
        offset: n.start_byte(),
        endpoint,
        name,
        function: name_of(parent).map(|name| {
            let class = parent
                .parent()
                .and_then(|p| p.parent())
                .filter(|p| p.kind() == "class_definition");
            match class.and_then(name_of) {
                Some(owner) => format!("{owner}::{name}"),
                None => name,
            }
        }),
        line,
        callback: None,
        provider: false,
    })
}

pub(super) fn extract(src: &str, file: &str) -> Vec<ToolSite> {
    if ![".tool", "call_tool", "add_tool", "tools/call"]
        .iter()
        .any(|s| src.contains(s))
    {
        return vec![];
    }
    let sdk = src.lines().any(|l| {
        l.trim_start().starts_with("from mcp")
            || l.trim_start().starts_with("from fastmcp")
            || l.trim_start().starts_with("import mcp")
            || l.trim_start().starts_with("import fastmcp")
    });
    let wire = src.contains("tools/call");
    let mut parser = Parser::new();
    if parser
        .set_language(&tree_sitter_python::LANGUAGE.into())
        .is_err()
    {
        return vec![];
    }
    let Some(tree) = parser.parse(src, None) else {
        return vec![];
    };
    let mut stack = vec![tree.root_node()];
    let mut sites = Vec::new();
    let mut bindings = Bindings::new();
    while let Some(n) = stack.pop() {
        if n.kind() == "identifier"
            || (wire
                && n.kind() == "attribute"
                && n.parent()
                    .is_some_and(|p| p.child_by_field_name("left") == Some(n)))
        {
            let Some(p) = n.parent() else { continue };
            // Unknown binding contexts (parameters, imports, loop targets, etc.)
            // and repeated assignments invalidate the name throughout this file.
            match p.kind() {
                "argument_list"
                | "interpolation"
                | "binary_operator"
                | "keyword_argument"
                | "parenthesized_expression"
                | "pair" => (),
                "typed_default_parameter" | "default_parameter"
                    if p.child_by_field_name("value") == Some(n) => {}
                "assignment" if p.child_by_field_name("right") == Some(n) => (),
                "call"
                    if text(src, n) == "call_tool"
                        && p.child_by_field_name("function") == Some(n) => {}
                "attribute"
                    if p.child_by_field_name("attribute") == Some(n)
                        && text(src, n) == "call_tool" => {}
                "function_definition" if text(src, n) == "call_tool" => {
                    bindings
                        .entry("call_tool")
                        .and_modify(|v| *v = None)
                        .or_insert(Some(p));
                }
                "assignment" => {
                    bindings
                        .entry(text(src, n))
                        .and_modify(|v| *v = None)
                        .or_insert(Some(p));
                }
                _ => {
                    bindings.insert(text(src, n), None);
                }
            }
        }
        if n.kind() == "decorator"
            || (n.kind() == "call" && n.parent().is_none_or(|p| p.kind() != "decorator"))
        {
            sites.push(n);
        }
        let mut cursor = n.walk();
        stack.extend(n.named_children(&mut cursor));
    }
    sites
        .into_iter()
        .rev()
        .filter_map(|n| {
            site(src, n, sdk, wire, &bindings).or_else(|| imported_handler(src, file, n))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn assigned_wire_payload_requires_dispatch() {
        let src = r#"URL="https://example.org/mcp"
class Api:
    def __init__(self, endpoint:str=URL):
        self.endpoint = endpoint
    def ask(self):
        payload={"jsonrpc":"2.0","method":"tools/call",
                 "params":{"name":"lookup"}}
        return self._post(payload)
    def _post(self,payload):
        return urllib.request.Request(self.endpoint,data=json.dumps(payload))
"#;
        let sites = extract(src, "x.py");
        assert_eq!(sites.len(), 1);
        assert_eq!(sites[0].function.as_deref(), Some("Api::ask"));
        assert_eq!(sites[0].line, 7);
        assert_eq!(
            sites[0].endpoint.as_deref(),
            Some("https://example.org/mcp")
        );
        assert!(extract(&src.replace("self._post(payload)", "payload"), "x.py").is_empty());
    }
    #[test]
    fn matches_static_names_and_abstains_on_expressions() {
        let src = r#"@mcp.tool(name="remote")
async def impl(): pass
@mcp.tool()
def default_name(): pass
@server.call_tool()
def dispatch(): pass
async def invoke():
    await session.call_tool(name="remote")
    await client.call_tool(f"{tool}")
    await http.post(url,json={"method":"tools/call","params":{"name":"wire"}})
    unrelated.call_tool("ignore")
# mcp.call_tool("ignore")
mcp.add_tool(impl, name='alias')
"#;
        let sites = extract(src, "demo.py");
        let actual: Vec<_> = sites
            .iter()
            .map(|s| (s.name.as_deref(), s.function.as_deref(), s.line, s.provider))
            .collect();
        assert_eq!(
            actual,
            [
                (Some("remote"), Some("impl"), 1, true),
                (Some("default_name"), Some("default_name"), 3, true),
                (Some("remote"), Some("invoke"), 8, false),
                (None, Some("invoke"), 9, false),
                (Some("wire"), Some("invoke"), 10, false),
                (Some("alias"), Some("impl"), 13, true),
            ]
        );
    }
    #[test]
    fn resolves_only_unambiguous_string_composition() {
        let src = r#"PREFIX = "get_"
TOOL = PREFIX + "item"
@mcp.tool(name=f"{PREFIX}item")
def impl(): pass
def invoke(runtime):
    suffix = "item"
    client.call_tool(TOOL)
    client.call_tool(f"{PREFIX}{suffix}")
    client.call_tool("get_" "item")
    http.post(url, json={"method":"tools/call","params":{"name":(PREFIX + suffix)}})
    client.call_tool(f"{PREFIX}{runtime}")
    client.call_tool(f"{PREFIX!r}item")
    client.call_tool(f"{PREFIX=}item")
    client.call_tool(f"{suffix:>6}")
    other = "read"
    other += "_item"
    client.call_tool(other)
    repeated = "first"
    repeated = "second"
    client.call_tool(repeated)
    client.call_tool(later)
    later = "too_late"
def wrong_scope():
    client.call_tool(suffix)
    if flag:
        selected = "tool"
    client.call_tool(selected)
SHADOW = "tool"
def shadowed(SHADOW):
    client.call_tool(SHADOW)
"#;
        let sites = extract(src, "demo.py");
        let names: Vec<_> = sites.iter().map(|s| s.name.as_deref()).collect();
        assert_eq!(&names[..5], &[Some("get_item"); 5]);
        assert_eq!(&names[5..], &[None; 10]);
    }

    #[test]
    fn bare_wrapper_requires_a_unique_forwarded_rpc_parameter() {
        let src = r#"def call_tool(tool_name, arguments):
    payload = {"method":"tools/call","params":{"name":tool_name,"arguments":arguments}}
    return request_json(url, payload)
def run():
    call_tool("search", {})
    call_tool(tool_name="lookup", arguments={})
"#;
        let sites = extract(src, "client.py");
        assert_eq!(
            sites.iter().map(|s| s.name.as_deref()).collect::<Vec<_>>(),
            [Some("search"), Some("lookup")]
        );
        assert_eq!(sites[0].offset, src.find("call_tool(\"search").unwrap());
        assert_eq!(sites[0].function.as_deref(), Some("run"));
        for invalid in [
            src.replace("name\":tool_name", "name\":arguments"),
            src.replace("run()", "run(call_tool)"),
            src.replace("tools/call", "tools/list"),
            src.repeat(2),
        ] {
            assert!(extract(&invalid, "client.py").is_empty());
        }
    }

    #[test]
    fn registered_import_requires_explicit_handler() {
        let src = r#"from tools.operations import add
from .tools.calendar import today
mcp.tool()(add)
mcp.tool(name="current")(today)
mcp.tool()(unknown)
other.tool()(add)
"#;
        let tools = extract(src, "server/server.py");
        assert_eq!(tools.len(), 2);
        assert_eq!(
            tools[0].function.as_deref(),
            Some("server/tools/operations.py::add")
        );
        assert_eq!(
            tools[1].function.as_deref(),
            Some("server/tools/calendar.py::today")
        );
        assert_eq!(tools[1].name.as_deref(), Some("current"));
    }

    #[test]
    fn nested_tool_forwarder_is_lexically_scoped() {
        let src = r#"from mcp import ClientSession
async def run_demo():
    async def call_tool(tool_name:str,arguments:dict):
        result=await session.call_tool(tool_name,arguments)
        return result
    await call_tool("inside",{})
async def other():
    await call_tool("outside",{})
"#;
        let sites = extract(src, "client.py");
        let names: Vec<_> = sites.iter().filter_map(|s| s.name.as_deref()).collect();
        assert_eq!(names, ["inside"]);
    }
    #[test]
    fn direct_inherited_call_requires_an_mcp_client_base() {
        let src = r#"class Books(McpHttpClient):
    def resolve(self): return self.call_tool("lookup", {})
class Other(HttpClient):
    def fetch(self): return self.call_tool("ignore", {})
"#;
        let sites = extract(src, "client.py");
        assert_eq!(sites.len(), 1);
        assert_eq!(sites[0].name.as_deref(), Some("lookup"));
        assert_eq!(sites[0].function.as_deref(), Some("Books::resolve"));
    }

    #[test]
    fn detects_client_fields_only_in_the_owning_class() {
        let src = r#"class MCPClient:
    def call_tool(self, name):
        payload = {"method": "tools/call", "params": {"name": name}}
class App:
    def __init__(self):
        self.remote = MCPClient()
        self.other = Unrelated()
    def search(self):
        self.remote.call_tool("lookup")
        self.other.call_tool("ignore")
class Other:
    def search(self):
        self.remote.call_tool("ignore")
"#;
        let sites = extract(src, "app.py");
        assert_eq!(sites.len(), 1);
        assert_eq!(sites[0].name.as_deref(), Some("lookup"));
    }
}
