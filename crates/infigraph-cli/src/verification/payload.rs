//! Static payload mappings between a JavaScript client and a Python handler.
use super::super::ast::Snippet;
use super::{identifier, integer, literal, HashMap, Node, Path};

fn property<'a>(obj: Node<'a>, src: &str, key: &str, size: usize) -> Option<Node<'a>> {
    if obj.kind() != "object" || obj.named_child_count() != size {
        return None;
    }
    let mut found = None;
    let mut walk = obj.walk();
    for pair in obj.named_children(&mut walk) {
        let k = &src[pair.child_by_field_name("key")?.byte_range()];
        if literal(k).unwrap_or(k) == key
            && found.replace(pair.child_by_field_name("value")?).is_some()
        {
            return None;
        }
    }
    found
}

pub(super) fn verify(
    claim: &str,
    call: Node<'_>,
    js: &Snippet<'_>,
    vars: &HashMap<&str, &str>,
    entries: &[(Snippet<'_>, &Path)],
) -> Option<bool> {
    let (assignment, operation) = claim.split_once(" via ")?;
    let (target, expected) = assignment.split_once('=')?;
    let (receiver, key) = target.split_once('.')?;
    let (kind, route) = operation.split_once(' ')?;
    if entries.len() != 2
        || entries[0].1 == entries[1].1
        || !identifier(key)
        || key == "__proto__"
        || route.is_empty()
        || vars.contains_key("JSON")
    {
        return None;
    }
    let (py, _) = entries
        .iter()
        .find(|(s, _)| s.path.ends_with(".py") && s.name == receiver)?;
    let src = js.source;
    let text = |n: Node| &src[n.byte_range()];
    let method = text(call.child_by_field_name("function")?);
    if call.kind() != "call_expression" || vars.contains_key(method.split('.').next()?) {
        return None;
    }
    let args = call.child_by_field_name("arguments")?;
    let arg = args.named_child(0)?;
    let (channel, data, decorator) = match (kind, method, args.named_child_count()) {
        ("POST", "axios.post" | "client.post", 2) if route.starts_with('/') => {
            (arg, args.named_child(1)?, "app.post")
        }
        ("MCP", "client.callTool", 1) => (
            property(arg, src, "name", 2)?,
            property(arg, src, "arguments", 2)?,
            "mcp.tool",
        ),
        ("Kafka", "producer.send", 1) => {
            let messages = property(arg, src, "messages", 2)?;
            if messages.kind() != "array" || messages.child_count() != 3 {
                return None;
            }
            let value = property(messages.named_child(0)?, src, "value", 1)?;
            let fields = value.child_by_field_name("arguments")?;
            if value.kind() != "call_expression"
                || text(value.child_by_field_name("function")?) != "JSON.stringify"
                || fields.named_child_count() != 1
            {
                return None;
            }
            (
                property(arg, src, "topic", 2)?,
                fields.named_child(0)?,
                "broker.subscriber",
            )
        }
        _ => return None,
    };
    let value = text(property(data, src, key, 1)?);
    if literal(text(channel))? != route || vars.get(value).copied()? != integer(expected)? {
        return None;
    }

    let source = |n: Node| &py.source[n.byte_range()];
    let annotated = py.tree.root_node().named_child(0)?;
    let registration = annotated.named_child(0)?.named_child(0)?;
    let f = annotated.child_by_field_name("definition")?;
    let params = f.child_by_field_name("parameters")?;
    let body = f.child_by_field_name("body")?;
    let ret = body.named_child(0)?;
    let args = registration.child_by_field_name("arguments")?;
    if annotated.named_child_count() != 2
        || registration.kind() != "call"
        || source(registration.child_by_field_name("function")?) != decorator
        || f.kind() != "function_definition"
        || source(f.child_by_field_name("name")?) != receiver
        || params.named_child_count() != 1
        || body.named_child_count() != 1
        || ret.kind() != "return_statement"
    {
        return None;
    }
    let expr = ret.named_child(0)?;
    let param = params.named_child(0)?;
    if kind == "MCP" {
        let name = match args.named_child_count() {
            0 => receiver,
            1 => {
                let kw = args.named_child(0)?;
                if source(kw.child_by_field_name("name")?) != "name" {
                    return None;
                }
                literal(source(kw.child_by_field_name("value")?))?
            }
            _ => return None,
        };
        let p = if param.kind() == "typed_parameter"
            && source(param.child_by_field_name("type")?) == "int"
        {
            param.named_child(0)?
        } else {
            param
        };
        return Some(name == route && source(p) == key && source(expr) == key);
    }
    Some(
        args.named_child_count() == 1
            && literal(source(args.named_child(0)?))? == route
            && param.kind() == "typed_parameter"
            && source(param.child_by_field_name("type")?) == "dict"
            && expr.kind() == "subscript"
            && source(expr.child_by_field_name("value")?) == source(param.named_child(0)?)
            && expr.named_child_count() == 2
            && literal(source(expr.child_by_field_name("subscript")?))? == key,
    )
}

#[cfg(test)]
mod tests {
    use super::super::supported;
    #[test]
    fn matches_channel_key_and_actual_argument() {
        let root = std::env::current_dir().unwrap();
        let paths =
            ["server", "client", "other"].map(|name| root.join(name).to_str().unwrap().to_owned());
        let roots = paths.each_ref().map(String::as_str);
        for (channel, call, decorator, signature) in [
            (
                "POST /orders",
                "axios.post('/orders', {order_id: y})",
                "app.post('/orders')",
                "data: dict): return data['order_id']",
            ),
            (
                "MCP lookup",
                "client.callTool({ name: 'lookup', arguments: {order_id: y} })",
                "mcp.tool(name='lookup')",
                "order_id: int): return order_id",
            ),
            (
                "Kafka orders",
                "producer.send({topic:'orders', messages:[{value:JSON.stringify({order_id: y})}]})",
                "broker.subscriber('orders')",
                "event: dict): return event['order_id']",
            ),
        ] {
            let js = format!("## Memory Context: send\n\n### Code (1 results)\n\n#### client.ts::send (score: 1)\nKind: Function\n```\nfunction send(x,y) {{ return {call}; }}\n```");
            let py = format!("## Memory Context: receive\n\n### Code (1 results)\n\n#### server.py::receive (score: 1)\nKind: Function\n```\n@{decorator}\ndef receive({signature}\n```");
            let claim = format!("send(3,9) maps to receive.order_id=9 via {channel}");
            let check = |j: &str, p: &str, c: &str| supported(c, &[p, j], &roots[..2]);
            assert!(check(&js, &py, &claim), "{channel}");
            assert!(!check(&js, &py, &claim.replace("=9", "=3")));
            assert!(!check(&js, &py.replace("order_id", "other"), &claim));
            assert!(!check(
                &js,
                &py.replace(channel.split_once(' ').unwrap().1, "other"),
                &claim
            ));
            assert!(!check(&js.replace(": y", ": x"), &py, &claim));
            assert!(!check(&js.replace(": y", ": y, order_id: x"), &py, &claim));
            assert!(!check(
                &js,
                &py,
                &claim.replace("3,9", "3,9007199254740992")
            ));
            assert!(!supported(
                &claim,
                &[&js, &py, &py],
                &[roots[1], roots[0], roots[2]]
            ));
        }
    }
}
