use super::{arg, Config, File, ToolSite};
use tree_sitter::Node;

fn enclosing(f: &File<'_>, mut n: Node<'_>) -> Option<String> {
    while let Some(p) = n.parent() {
        n = p;
        match n.kind() {
            "function_declaration" | "method_definition" => {}
            "variable_declarator" | "public_field_definition"
                if n.child_by_field_name("value").is_some_and(|v| {
                    matches!(v.kind(), "arrow_function" | "function_expression")
                }) => {}
            _ => continue,
        }
        return Some(f.text(n.child_by_field_name("name")?).to_owned());
    }
    None
}

// Resolve the nearest lexical const, never a mutable binding or a shadowed outer name.
fn tool_name(
    f: &File<'_>,
    n: Node<'_>,
    resolve: &dyn Fn(&str) -> Option<String>,
) -> Option<String> {
    static_string(f, n, resolve, &mut 32)
}

fn static_string(
    f: &File<'_>,
    n: Node<'_>,
    resolve: &dyn Fn(&str) -> Option<String>,
    remaining: &mut u8,
) -> Option<String> {
    // Bound total work even for chains like b = a + a, c = b + b.
    *remaining = remaining.checked_sub(1)?;
    if n.has_error() {
        return None;
    }
    if let Some(s) = f.literal(n) {
        return Some(s.to_owned());
    }
    let mut part = |child| static_string(f, child, resolve, remaining);
    match n.kind() {
        "as_expression" | "parenthesized_expression" => return part(n.named_child(0)?),
        "binary_expression" if n.child_by_field_name("operator")?.kind() == "+" => {
            let left = part(n.child_by_field_name("left")?)?;
            return Some(left + part(n.child_by_field_name("right")?)?.as_str());
        }
        "template_string" => {
            let mut out = String::new();
            let mut cursor = n.walk();
            for item in n.named_children(&mut cursor) {
                match item.kind() {
                    "string_fragment" => out.push_str(f.text(item)),
                    "template_substitution" if item.named_child_count() == 1 => {
                        out.push_str(&part(item.named_child(0)?)?);
                    }
                    _ => return None,
                }
            }
            return Some(out);
        }
        "identifier" | "shorthand_property_identifier" => {}
        _ => return None,
    }
    let name = f.text(n);
    let mentions = |binding: Node<'_>| {
        f.text(binding)
            .split(|c: char| !c.is_alphanumeric() && !matches!(c, '_' | '$'))
            .any(|s| s == name)
    };
    let mut imported = None;
    let mut scope = n;
    while let Some(parent) = scope.parent() {
        let loop_binding = match parent.kind() {
            "for_in_statement" => parent.child_by_field_name("left"),
            "for_statement" => parent.child_by_field_name("initializer"),
            _ => None,
        };
        if loop_binding.is_some_and(mentions)
            || parent
                .child_by_field_name("parameters")
                .is_some_and(mentions)
            || parent
                .child_by_field_name("parameter")
                .is_some_and(mentions)
        {
            return None;
        }
        if matches!(parent.kind(), "statement_block" | "program") {
            let mut c = parent.walk();
            for mut decl in parent.named_children(&mut c) {
                if decl.kind() == "import_statement" {
                    let mut stack = vec![decl];
                    while let Some(node) = stack.pop() {
                        if node.kind() == "import_specifier" {
                            let orig = node.child_by_field_name("name")?;
                            if f.text(node.child_by_field_name("alias").unwrap_or(orig)) == name {
                                if imported.is_some() {
                                    return None;
                                }
                                imported = Some((
                                    f.literal(decl.child_by_field_name("source")?)?,
                                    f.text(orig),
                                ));
                            }
                        }
                        let mut walk = node.walk();
                        stack.extend(node.named_children(&mut walk));
                    }
                    continue;
                }
                if decl.kind() == "export_statement" {
                    let Some(inner) = decl.child_by_field_name("declaration") else {
                        continue;
                    };
                    decl = inner;
                }
                if !matches!(decl.kind(), "lexical_declaration" | "variable_declaration") {
                    continue;
                }
                let mut cursor = decl.walk();
                for var in decl.named_children(&mut cursor) {
                    let Some(binding) = var.child_by_field_name("name") else {
                        continue;
                    };
                    if mentions(binding) {
                        if f.text(binding) != name
                            || var.end_byte() > n.start_byte()
                            || decl.child(0)?.kind() != "const"
                            || imported.is_some()
                        {
                            return None;
                        }
                        return part(var.child_by_field_name("value")?);
                    }
                }
            }
        }
        scope = parent;
    }
    let (module, original) = imported?;
    if !module.starts_with("./") && !module.starts_with("../") {
        return None;
    }
    let source = resolve(module)?;
    let imported = File {
        src: &source,
        file: "constants.ts",
        ..*f
    };
    let tree = imported.parse().ok()?;
    let root = tree.root_node();
    let mut c = root.walk();
    let mut result = None;
    for export in root
        .named_children(&mut c)
        .filter(|e| e.kind() == "export_statement")
    {
        let Some(decl) = export.child_by_field_name("declaration") else {
            continue;
        };
        if decl.kind() != "lexical_declaration" || decl.child(0)?.kind() != "const" {
            continue;
        }
        let mut cursor = decl.walk();
        for var in decl.named_children(&mut cursor) {
            if var
                .child_by_field_name("name")
                .is_some_and(|n| imported.text(n) == original)
            {
                if result.is_some() {
                    return None;
                }
                let value = var.child_by_field_name("value")?;
                result = Some(static_string(&imported, value, &|_| None, remaining)?);
            }
        }
    }
    result
}

fn registration_handler<'a>(f: &File<'_>, n: Node<'a>) -> Option<Node<'a>> {
    let callee = n.child_by_field_name("function")?;
    let first = arg(n, 0)?;
    let receiver = f
        .text(callee.child_by_field_name("object")?)
        .to_ascii_lowercase();
    if !receiver.contains("mcp")
        && !receiver.ends_with("server")
        && !f.src.contains("@modelcontextprotocol/")
    {
        return None;
    }
    let args = n.child_by_field_name("arguments")?;
    let mut c = args.walk();
    let last = args
        .named_children(&mut c)
        .filter(|v| v.kind() != "comment")
        .last()?;
    if last == first {
        return None;
    }
    Some(last)
}

fn callback_name(f: &File<'_>, first: Node<'_>) -> Option<String> {
    let name = if first.kind() == "identifier" {
        f.text(first)
    } else {
        f.literal(first)?
    };
    Some(format!("mcp:{name}"))
}

fn enclosing_callback(f: &File<'_>, mut n: Node<'_>, unnamed: bool) -> Option<String> {
    let pos = n.start_position();
    let mut fallback = None;
    while let Some(parent) = n.parent() {
        n = parent;
        match n.kind() {
            "function_declaration" | "method_definition" => break,
            "arrow_function" | "function_expression" => {
                let args = n.parent()?;
                if args.kind() != "arguments" {
                    break;
                }
                let call = args.parent()?;
                if unnamed
                    && call.kind() == "call_expression"
                    && n.child_by_field_name("name").is_none()
                {
                    fallback = Some(format!("mcp-call@{}:{}", pos.row + 1, pos.column));
                }
                let callee = call.child_by_field_name("function")?;
                let Some(prop) = callee.child_by_field_name("property") else {
                    continue;
                };
                if matches!(f.text(prop), "registerTool" | "tool")
                    && registration_handler(f, call) == Some(n)
                {
                    return callback_name(f, arg(call, 0)?).or(fallback);
                }
            }
            _ => {}
        }
    }
    fallback
}

fn forwarded_tool(f: &File<'_>, mut n: Node<'_>, name: &str) -> Option<Option<String>> {
    let n_call = n;
    while let Some(scope) = n.parent() {
        n = scope;
        if ["parameter", "parameters"].iter().any(|field| {
            n.child_by_field_name(field).is_some_and(|params| {
                f.text(params)
                    .split(|c: char| !c.is_alphanumeric() && c != '_' && c != '$')
                    .any(|word| word == name)
            })
        }) {
            return None;
        }
        if !matches!(n.kind(), "statement_block" | "program") {
            continue;
        }
        let mut c = n.walk();
        for mut d in n.named_children(&mut c) {
            if matches!(d.kind(), "lexical_declaration" | "variable_declaration") {
                let mut cursor = d.walk();
                let Some(binding) = d.named_children(&mut cursor).find(|v| {
                    v.child_by_field_name("name")
                        .is_some_and(|id| f.text(id) == name)
                }) else {
                    continue;
                };
                if d.child(0)?.kind() != "const" || binding.end_byte() > n_call.start_byte() {
                    return None;
                }
                d = binding.child_by_field_name("value")?;
                if !matches!(d.kind(), "arrow_function" | "function_expression") {
                    return None;
                }
            } else if d.kind() != "function_declaration"
                || f.text(d.child_by_field_name("name").unwrap_or(d)) != name
            {
                continue;
            }
            let first = d.child_by_field_name("parameters")?.named_child(0)?;
            let first = first.child_by_field_name("pattern").unwrap_or(first);
            if first.kind() != "identifier" {
                return None;
            }
            let mut stack = vec![d.child_by_field_name("body")?];
            let mut forwarded = false;
            let mut endpoint = None;
            while let Some(item) = stack.pop() {
                if matches!(
                    item.kind(),
                    "function_declaration"
                        | "function_expression"
                        | "arrow_function"
                        | "statement_block"
                        | "method_definition"
                ) && item.parent() != Some(d)
                    && !item.parent().is_some_and(|p| {
                        p.kind() == "try_statement" && p.child_by_field_name("body") == Some(item)
                    })
                {
                    continue;
                }
                if matches!(
                    item.kind(),
                    "assignment_expression" | "augmented_assignment_expression"
                ) && f.text(item.child_by_field_name("left")?) == f.text(first)
                {
                    return None;
                }
                if item.kind() == "call_expression" {
                    let callee = item.child_by_field_name("function")?;
                    let object = if callee
                        .child_by_field_name("property")
                        .is_some_and(|k| f.text(k) == "callTool")
                    {
                        arg(item, 0)?
                    } else if callee.kind() == "identifier" && f.text(callee).starts_with("fetch") {
                        // Require an actual JSON-RPC tools/call envelope in a fetch body.
                        // The wrapper name and endpoint alone cannot prove forwarding.
                        let body = f.prop(arg(item, 1)?, "body")?;
                        if f.text(body.child_by_field_name("function")?) != "JSON.stringify" {
                            return None;
                        }
                        let request = arg(body, 0)?;
                        if f.literal(f.prop(request, "jsonrpc")?)? != "2.0"
                            || f.literal(f.prop(request, "method")?)? != "tools/call"
                        {
                            return None;
                        }
                        let url = tool_name(f, arg(item, 0)?, &|_| None)?;
                        if !url.starts_with("https://") && !url.starts_with("http://") {
                            return None;
                        }
                        endpoint = Some(url);
                        f.prop(request, "params")?
                    } else {
                        let mut walk = item.walk();
                        stack.extend(item.named_children(&mut walk));
                        continue;
                    };
                    if forwarded || object.kind() != "object" {
                        return None;
                    }
                    let mut cursor = object.walk();
                    for prop in object.named_children(&mut cursor) {
                        if prop.kind() == "spread_element" {
                            return None;
                        }
                        let key = prop.child_by_field_name("key").unwrap_or(prop);
                        if f.literal(key).unwrap_or(f.text(key)) == "name" {
                            let value = prop.child_by_field_name("value").unwrap_or(prop);
                            if forwarded || f.text(value) != f.text(first) {
                                return None;
                            }
                            forwarded = true;
                        }
                    }
                }
                let mut walk = item.walk();
                stack.extend(item.named_children(&mut walk));
            }
            return forwarded.then_some(endpoint);
        }
    }
    None
}

fn has_tool_wrapper(f: &File<'_>, mut n: Node<'_>, bare: bool) -> bool {
    while let Some(parent) = n.parent() {
        n = parent;
        let scope = if bare {
            n.kind() == "program"
        } else {
            matches!(n.kind(), "class_body" | "object")
        };
        if scope {
            let mut c = n.walk();
            return n.named_children(&mut c).any(|m| {
                let kind = if bare {
                    "function_declaration"
                } else {
                    "method_definition"
                };
                if m.kind() != kind
                    || m.child_by_field_name("name")
                        .is_none_or(|k| f.text(k) != "callTool")
                {
                    return false;
                }
                let mut stack = vec![m];
                while let Some(node) = stack.pop() {
                    if node.kind() == "object"
                        && f.prop(node, "method").and_then(|v| f.literal(v)) == Some("tools/call")
                    {
                        return true;
                    }
                    let mut walk = node.walk();
                    stack.extend(node.named_children(&mut walk));
                }
                false
            });
        }
        if bare {
            if ["parameters", "parameter"].iter().any(|field| {
                n.child_by_field_name(field)
                    .is_some_and(|p| f.text(p).contains("callTool"))
            }) {
                return false;
            }
            if n.kind() == "statement_block" {
                let mut c = n.walk();
                let shadows = |d: Node<'_>| {
                    d.child_by_field_name("name")
                        .is_some_and(|v| f.text(v) == "callTool")
                };
                if n.named_children(&mut c).any(|d| {
                    let mut cursor = d.walk();
                    shadows(d)
                        || (matches!(d.kind(), "lexical_declaration" | "variable_declaration")
                            && d.named_children(&mut cursor).any(shadows))
                }) {
                    return false;
                }
            }
        }
    }
    false
}

fn local_value<'a>(f: &File<'_>, n: Node<'a>) -> Option<Node<'a>> {
    if n.kind() != "identifier" {
        return Some(n);
    }
    let mut scope = n.parent()?;
    while !matches!(scope.kind(), "statement_block" | "program") {
        scope = scope.parent()?;
    }
    let mut cursor = scope.walk();
    for decl in scope
        .named_children(&mut cursor)
        .take_while(|v| v.end_byte() < n.start_byte())
    {
        if decl.kind() == "lexical_declaration" && decl.child(0)?.kind() == "const" {
            let mut walk = decl.walk();
            for var in decl.named_children(&mut walk) {
                if var
                    .child_by_field_name("name")
                    .is_some_and(|k| f.text(k) == f.text(n))
                {
                    return var.child_by_field_name("value");
                }
            }
        }
    }
    None
}

// Resolve only positional, immutable tuples returned by Promise.all. A spread
// or omitted element would change the binding between a namespace and a URL.
fn combined(f: &File<'_>, call: Node<'_>, callee: Node<'_>) -> Option<ToolSite> {
    fn children(n: Node) -> Vec<Node> {
        let mut c = n.walk();
        n.named_children(&mut c)
            .filter(|x| x.kind() != "comment")
            .collect()
    }
    let namespace = callee.child_by_field_name("object")?;
    let tools = namespace.child_by_field_name("object")?;
    let name = f.literal(callee.child_by_field_name("index")?)?;
    let docs = tools.child_by_field_name("object")?;
    if docs.kind() != "identifier" || f.text(tools.child_by_field_name("property")?) != "tools" {
        return None;
    }
    let combine = local_value(f, docs)?;
    if f.text(combine.child_by_field_name("function")?) != "combineMcpTada" {
        return None;
    }
    let services = arg(combine, 0)?;
    let key = f.text(namespace.child_by_field_name("property")?);
    let mut seen = std::collections::HashSet::new();
    for pair in children(services) {
        let k = pair.child_by_field_name("key")?;
        if !matches!(k.kind(), "property_identifier" | "string")
            || !seen.insert(f.literal(k).unwrap_or(f.text(k)))
        {
            return None;
        }
    }
    let typed = f.prop(services, key)?;
    let factory = typed.child_by_field_name("function")?;
    let init = factory.child_by_field_name("object")?;
    let client = arg(typed, 0)?;
    if f.text(factory.child_by_field_name("property")?) != "typed"
        || f.text(init.child_by_field_name("function")?) != "initMcpTada"
        || client.kind() != "identifier"
    {
        return None;
    }
    let scope = combine.parent()?.parent()?.parent()?;
    let entries = children(scope);
    let mut endpoint = None;
    for decl in &entries {
        if decl.kind() != "lexical_declaration"
            || decl.child(0)?.kind() != "const"
            || decl.end_byte() > combine.start_byte()
        {
            continue;
        }
        let var = decl.named_child(0)?;
        let pattern = var.child_by_field_name("name")?;
        if pattern.kind() != "array_pattern" {
            continue;
        }
        let Some(index) = children(pattern)
            .into_iter()
            .position(|n| f.text(n) == f.text(client))
        else {
            continue;
        };
        let pending = var.child_by_field_name("value")?;
        if pending.kind() != "await_expression" {
            return None;
        }
        let promise = pending.named_child(0)?;
        if f.text(promise.child_by_field_name("function")?) != "Promise.all" {
            return None;
        }
        let array = arg(promise, 0)?;
        if array.kind() != "array" {
            return None;
        }
        for (node, kind) in [(pattern, "identifier"), (array, "call_expression")] {
            let mut walk = node.walk();
            for (i, child) in node
                .children(&mut walk)
                .filter(|n| n.kind() != "comment")
                .skip(1)
                .enumerate()
            {
                if child.kind() != "]" && child.kind() != if i % 2 == 0 { kind } else { "," } {
                    return None;
                }
            }
        }
        let invocation = *children(array).get(index)?;
        let connect = f.text(invocation.child_by_field_name("function")?);
        let mut functions = entries.iter().filter(|n| {
            n.kind() == "function_declaration"
                && n.child_by_field_name("name")
                    .is_some_and(|id| f.text(id) == connect)
        });
        let fun = functions.next()?;
        if functions.next().is_some() || endpoint.is_some() {
            return None;
        }
        let param = fun.child_by_field_name("parameters")?.named_child(0)?;
        let url = f.text(param.child_by_field_name("pattern").unwrap_or(param));
        let block = fun.child_by_field_name("body")?;
        let statements = children(block);
        let [create, bind, ret] = statements.as_slice() else {
            return None;
        };
        let creation = create.named_child(0)?;
        let id = f.text(creation.child_by_field_name("name")?);
        let value = creation.child_by_field_name("value")?;
        if f.text(value.child_by_field_name("constructor")?) != "Client"
            || ret.kind() != "return_statement"
            || f.text(ret.named_child(0)?) != id
        {
            return None;
        }
        let expr = bind.named_child(0)?.named_child(0)?;
        let transport = arg(expr, 0)?;
        let target = arg(transport, 0)?;
        if f.text(expr.child_by_field_name("function")?) != format!("{id}.connect")
            || f.text(transport.child_by_field_name("constructor")?)
                != "StreamableHTTPClientTransport"
            || f.text(target.child_by_field_name("constructor")?) != "URL"
            || f.text(arg(target, 0)?) != url
        {
            return None;
        }
        endpoint = Some(f.literal(arg(invocation, 0)?)?.to_owned());
    }
    let owner = enclosing(f, call).or_else(|| {
        let decl = call.parent()?.parent()?;
        if decl.kind() != "variable_declarator" || decl.parent()?.parent()?.kind() != "program" {
            return None;
        }
        Some(f.text(decl.child_by_field_name("name")?).to_owned())
    })?;
    Some(ToolSite {
        endpoint: Some(endpoint?),
        offset: call.start_byte(),
        function: Some(owner),
        name: Some(name.to_owned()),
        line: call.start_position().row + 1,
        provider: false,
        callback: None,
    })
}

// An anonymous callback may have no function symbol. Keep the indexed binding
// of its enclosing call as a fallback, never the callback's local result.
fn callback_binding(f: &File<'_>, mut n: Node<'_>) -> Option<String> {
    while let Some(parent) = n.parent() {
        n = parent;
        match n.kind() {
            "function_declaration" | "method_definition" => return None,
            "arrow_function" | "function_expression" => {
                let args = n.parent()?;
                if args.kind() != "arguments" {
                    return None;
                }
                let call = args.parent()?;
                let binding = call.parent()?;
                if binding.kind() == "variable_declarator"
                    && binding.child_by_field_name("value") == Some(call)
                {
                    let name = binding.child_by_field_name("name")?;
                    return (name.kind() == "identifier").then(|| f.text(name).to_owned());
                }
            }
            _ => {}
        }
    }
    None
}

fn site(f: &File<'_>, n: Node<'_>, resolve: &dyn Fn(&str) -> Option<String>) -> Option<ToolSite> {
    let callee = n.child_by_field_name("function")?;
    if callee.kind() == "subscript_expression" && f.src.contains("mcp-tada") {
        return combined(f, n, callee);
    }
    let bare = callee.kind() == "identifier";
    let method = if bare {
        let method = f.text(callee);
        if !matches!(method, "callTool" | "fetch")
            && (f.literal(arg(n, 0)?).is_none()
                || (!f.src.contains(".callTool") && !f.src.contains("tools/call")))
        {
            return None;
        }
        method
    } else {
        f.text(callee.child_by_field_name("property")?)
    };
    let first = arg(n, 0)?;
    let mut line = n.start_position().row + 1;
    let mut handler = None;
    let mut callback = None;
    let mut endpoint = None;
    let (provider, name) = match method {
        _ if bare && !matches!(method, "fetch" | "callTool") => {
            endpoint = forwarded_tool(f, n, method)?;
            (false, Some(first))
        }
        "registerTool" | "tool" => {
            let last = registration_handler(f, n)?;
            if matches!(
                last.kind(),
                "arrow_function" | "function_expression" | "call_expression"
            ) {
                callback = callback_name(f, first);
            }
            if last.kind() == "identifier" {
                handler = Some(f.text(last).to_owned());
            }
            (true, Some(first))
        }
        "fetch" if bare => {
            let body = local_value(f, f.prop(arg(n, 1)?, "body")?)?;
            if f.text(body.child_by_field_name("function")?) != "JSON.stringify" {
                return None;
            }
            let request = local_value(f, arg(body, 0)?)?;
            if f.literal(f.prop(request, "jsonrpc")?)? != "2.0"
                || f.literal(f.prop(request, "method")?)? != "tools/call"
            {
                return None;
            }
            line = request.start_position().row + 1;
            (false, Some(f.prop(f.prop(request, "params")?, "name")?))
        }
        "callTool" if !bare && first.kind() == "object" => (
            false,
            f.prop(first, "name").or_else(|| {
                let mut c = first.walk();
                let value = first
                    .named_children(&mut c)
                    .find(|v| v.kind() == "shorthand_property_identifier" && f.text(*v) == "name");
                value
            }),
        ),
        "callTool"
            if f.literal(first).is_some()
                && (bare || f.text(callee.child_by_field_name("object")?) == "this")
                && has_tool_wrapper(f, n, bare) =>
        {
            (false, Some(first))
        }
        "callTool" if !bare && first.kind() == "identifier" => (false, None),
        "request" | "send" | "sendRequest"
            if f.literal(f.prop(first, "method")?)? == "tools/call" =>
        {
            (false, f.prop(f.prop(first, "params")?, "name"))
        }
        _ => return None,
    };
    let mut function = handler.or_else(|| enclosing(f, n));
    if !provider {
        callback = enclosing_callback(f, n, function.is_none());
        if function.is_none() {
            function = callback_binding(f, n);
        }
    }
    Some(ToolSite {
        endpoint,
        offset: n.start_byte(),
        callback,
        provider,
        name: name.and_then(|v| tool_name(f, v, resolve)),
        function,
        line,
    })
}

#[cfg(test)]
fn extract(src: &str, file: &str) -> Vec<ToolSite> {
    extract_with_imports(src, file, |_| None)
}

pub(super) fn extract_with_imports(
    src: &str,
    file: &str,
    resolve: impl Fn(&str) -> Option<String>,
) -> Vec<ToolSite> {
    let f = File {
        repo: "",
        file,
        src,
        config: &Config::default(),
        rows: &[],
    };
    let mut sites = Vec::new();
    let Ok(tree) = f.parse() else { return sites };
    let mut stack = vec![tree.root_node()];
    while let Some(n) = stack.pop() {
        if n.kind() == "call_expression" {
            sites.extend(site(&f, n, &resolve));
        }
        let mut c = n.walk();
        stack.extend(n.named_children(&mut c));
    }
    sites.reverse();
    sites
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn anonymous_callback_falls_back_to_its_assigned_call() {
        let sites = extract(
            r#"
            server.setRequestHandler(schema, async () => {
                const jobs = items.map(async item => {
                    const result = await client.callTool({name:"first"});
                    if (result) await client.callTool({name:"second"});
                });
            });
        "#,
            "client.ts",
        );
        assert_eq!(sites.len(), 2);
        for site in sites {
            assert_eq!(site.function.as_deref(), Some("jobs"));
            assert!(site.callback.as_deref().unwrap().starts_with("mcp-call@"));
        }
    }

    #[test]
    fn forwards_rpc_names_to_their_own_fetch_endpoints() {
        let sites = extract(
            r#"
            const url = "https://one/mcp";
            async function invoke(method: string, args: object) {
                return fetchWithContext(url, {body: JSON.stringify({
                    jsonrpc:"2.0", method:"tools/call", params:{name:method,arguments:args}
                })}, context);
            }
            function caller() {
                const other = async (tool: string) => {
                    try { return await fetch("https://two/mcp", {body:JSON.stringify({
                        jsonrpc:"2.0", method:"tools/call", params:{name:tool}
                    })}); } catch { return null; }
                };
                invoke("alpha", {});
                other("beta");
                { const invoke = ignored; invoke("shadow"); }
            }
        "#,
            "client.ts",
        );
        let named: Vec<_> = sites
            .iter()
            .filter_map(|s| {
                Some((
                    s.name.as_deref()?,
                    s.endpoint.as_deref()?,
                    s.function.as_deref()?,
                ))
            })
            .collect();
        assert_eq!(
            named,
            vec![
                ("alpha", "https://one/mcp", "caller"),
                ("beta", "https://two/mcp", "caller")
            ]
        );
        assert!(!sites.iter().any(|s| s.name.as_deref() == Some("shadow")));
    }

    #[test]
    fn rejects_unrelated_and_overridden_rpc_names() {
        let sites = extract(
            r#"
            function list(tool) {
                return fetch("https://one", {body:JSON.stringify({
                    jsonrpc:"2.0",method:"tools/list",params:{name:tool}
                })});
            }
            function override(tool) {
                return fetch("https://two", {body:JSON.stringify({
                    jsonrpc:"2.0",method:"tools/call",params:{name:tool,...extra}
                })});
            }
            list("bad"); override("bad");
        "#,
            "client.js",
        );
        assert!(!sites.iter().any(|s| s.name.as_deref() == Some("bad")));
    }

    #[test]
    fn resolves_registration_and_direct_handler() {
        let sites = extract(
            r#"
            const name = "echo";
            export const install = (server: McpServer) => {
                server.registerTool(name, {}, async () => 42);
                server.tool("sum", schema, add);
            };"#,
            "tools.ts",
        );
        assert_eq!(sites.len(), 2);
        assert!(sites[0].provider);
        assert_eq!(sites[0].name.as_deref(), Some("echo"));
        assert_eq!(sites[0].function.as_deref(), Some("install"));
        assert_eq!(sites[1].function.as_deref(), Some("add"));
    }

    #[test]
    fn distinguishes_inline_handlers_and_their_calls() {
        let sites = extract(
            r#"function install(server) {
                server.registerTool("relay", {}, async () => {
                    client.callTool({name: "lookup"});
                    function nested() { client.callTool({name: "inner"}); }
                });
                server.tool("echo", function() { client.callTool({name: "repeat"}); });
                server.tool("sum", add);
            }"#,
            "tools.ts",
        );
        assert_eq!(sites.len(), 6);
        assert_eq!(sites[0].callback.as_deref(), Some("mcp:relay"));
        assert_eq!(sites[0].function.as_deref(), Some("install"));
        assert_eq!(sites[2].callback, sites[0].callback);
        assert!(sites[1].callback.is_none());
        assert_eq!(sites[3].callback.as_deref(), Some("mcp:echo"));
        assert_eq!(sites[4].callback, sites[3].callback);
        assert!(sites[5].callback.is_none());
    }

    #[test]
    fn indexes_factory_bindings_and_unnamed_client_actions() {
        let sites = extract(
            r#"const TOOL = "query";
server.tool(TOOL, createHandler());
server.registerTool("search", {}, createHandler());
cli.action(async () => {
  client.callTool({name: TOOL});
});
client.callTool({name: TOOL});"#,
            "index.ts",
        );
        assert_eq!(sites.len(), 4);
        assert_eq!(sites[0].callback.as_deref(), Some("mcp:TOOL"));
        assert_eq!(sites[0].name.as_deref(), Some("query"));
        assert_eq!(sites[1].callback.as_deref(), Some("mcp:search"));
        assert_eq!(sites[2].callback.as_deref(), Some("mcp-call@5:2"));
        assert!(sites[3].callback.is_none());
    }

    #[test]
    fn nested_wrappers_must_forward_the_first_parameter() {
        let sites = extract(
            r#"function run(client) {
            async function call(name: string,args: Row){ const r=await client.callTool({name,arguments:args}); return r; }
            function fixed(name){return client.callTool({name:"fixed"});}
            function shadow(call){call("shadow",{});}
            function mutate(name){name="replace"; return client.callTool({name});}
            call("lookup",{});
            fixed("wrong");
            mutate("wrong");
        }
        call("outside",{});"#,
            "tools.ts",
        );
        let names: Vec<_> = sites.iter().filter_map(|s| s.name.as_deref()).collect();
        assert_eq!(names, ["fixed", "lookup"]);
        assert_eq!(sites.last().unwrap().function.as_deref(), Some("run"));
    }

    #[test]
    fn combined_namespaces_use_the_matching_transport() {
        let source = r#"import { combineMcpTada, initMcpTada } from 'mcp-tada';
            async function open(addr:string){
                const c=new Client({});
                await c.connect(new StreamableHTTPClientTransport(new URL(addr)));
                return c;
            }
            const [left,right]=await Promise.all([open('https://one'),open('https://two')]);
            const sdk=combineMcpTada({customers:initMcpTada<Customers>().typed(right)});
            const result=await sdk.tools.customers["lookup"]({});
        "#;
        let run = |s: &str| extract(s, "test.ts");
        let sites = run(source);
        assert_eq!(sites.len(), 1);
        assert_eq!(sites[0].function.as_deref(), Some("result"));
        assert_eq!(sites[0].endpoint.as_deref(), Some("https://two"));
        for bad in ["left,,right", "left,...right", "rightish,left"] {
            assert!(run(&source.replace("left,right", bad)).is_empty());
        }
        assert!(run(&source.replace("new URL(addr)", "new URL(other)")).is_empty());
    }

    #[test]
    fn positional_call_requires_matching_wrapper() {
        let sites = extract(
            r#"class Client {
                callTool(name, args) { return send({method:"tools/call", params:{name,args}}); }
                lookup() { this.callTool("get_doc", {}); }
            }
            class Other { lookup() { this.callTool("other", {}); } }"#,
            "tools.ts",
        );
        assert_eq!(sites.len(), 1);
        assert_eq!(sites[0].name.as_deref(), Some("get_doc"));
        assert_eq!(sites[0].function.as_deref(), Some("lookup"));
    }

    #[test]
    fn detects_fetch_payloads_and_local_wrappers() {
        let sites = extract(
            r#"function callTool(name) {
                return fetch(url, {body: JSON.stringify({jsonrpc:"2.0", method:"tools/call", params:{name}})});
            }
            function lookup() { callTool("lookup", {}); }
            function unrelated(callTool) { callTool("unrelated", {}); }
            function local() { const callTool = log; callTool("ignored", {}); }
            function sendEcho() {
                const unused = {jsonrpc:"2.0", method:"tools/call", params:{ name:"ignored" }};
                const req = {jsonrpc:"2.0", method:"tools/call", params:{ name:"echo" }};
                const payload = JSON.stringify(req);
                fetch(url, {body:payload});
            }"#,
            "tools.ts",
        );
        assert_eq!(sites.len(), 2);
        assert_eq!(sites[0].name.as_deref(), Some("lookup"));
        assert_eq!(sites[1].name.as_deref(), Some("echo"));
        assert_eq!(sites[1].line, 9);
    }

    #[test]
    fn direct_dynamic_and_json_rpc_calls() {
        let sites = extract(
            r#"
            const name = "echo";
            class Client {
                async run(name: string) {
                    await this.client.callTool({name: "sum"});
                    await this.client.callTool({name});
                    await this.client.request({method: "tools/call", params: {name: "echo"}});
                    await this.client.request({method: "tools/list", params: {name: "no"}});
                    // client.callTool({name: "no"});
                }
            }
            client.callTool({name: `dynamic-${x}`});
            other.tool("unrelated", fn);
            "#,
            "client.ts",
        );
        assert_eq!(sites.len(), 4);
        assert!(!sites[0].provider);
        assert_eq!(sites[0].function.as_deref(), Some("run"));
        assert_eq!(sites[0].name.as_deref(), Some("sum"));
        assert_eq!(sites[0].line, 5);
        assert!(sites[1].name.is_none());
        assert_eq!(sites[2].name.as_deref(), Some("echo"));
        assert!(sites[3].function.is_none());
        assert!(sites[3].name.is_none());
    }

    #[test]
    fn folds_only_static_string_parts() {
        let sites = extract(
            r#"
            const prefix = "get", entity = "doc" as const;
            const name = (prefix + "_") + entity;
            client.callTool({ name });
            server.registerTool(`${prefix}_${entity}`, {}, handle);
            function run(entity: string) {
                client.callTool({ name: `${prefix}_${entity}` });
            }
            for (const entity of list) client.callTool({ name: prefix + entity });
            function other(data) {
                const {entity} = data;
                client.callTool({ name: prefix + entity });
            }
            let suffix = "_doc";
            client.callTool({ name: prefix + suffix });
            client.callTool({ name: prefix - "doc" });
            client.callTool({ name: prefix + runtime() });
            const cycle = cycle + cycle;
            client.callTool({ name: cycle });
            "#,
            "tools.ts",
        );
        assert_eq!(sites.len(), 9);
        assert_eq!(sites[0].name.as_deref(), Some("get_doc"));
        assert_eq!(sites[1].name.as_deref(), Some("get_doc"));
        assert!(sites[2..].iter().all(|s| s.name.is_none()));
    }

    #[test]
    fn resolves_only_unambiguous_imported_constants() {
        let source = r#"import { TOOL as alias } from "./lib/tool-names.js";
          function install(server: McpServer) {
            server.registerTool(alias, {}, callback);
          }
          function shadowed(alias: string) {
            client.callTool({ name: alias });
          }"#;
        let run = |module: &str| {
            extract_with_imports(source, "index.ts", |path| {
                assert_eq!(path, "./lib/tool-names.js");
                Some(module.into())
            })
        };
        let sites = run("export const TOOL = 'echo' as const;");
        assert_eq!(sites[0].name.as_deref(), Some("echo"));
        assert!(sites[1].name.is_none());
        for module in [
            "const TOOL = 'echo';",
            "export let TOOL = 'echo';",
            "export const TOOL = 'a'; export const TOOL = 'b';",
        ] {
            assert!(run(module)[0].name.is_none());
        }
    }
}
