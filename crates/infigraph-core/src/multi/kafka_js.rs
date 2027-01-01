//! KafkaJS clients created from immutable module-level bindings.
use super::{arg, only, text, File, Graph, Map, Set, Site};
use tree_sitter::Node;

fn module_const(n: Node) -> bool {
    n.parent().is_some_and(|p| {
        p.kind() == "lexical_declaration"
            && p.child(0).is_some_and(|k| k.kind() == "const")
            && p.parent().is_some_and(|r| r.kind() == "program")
    })
}

fn member<'a>(src: &'a str, n: Node) -> Option<(&'a str, &'a str)> {
    let f = n.child_by_field_name("function")?;
    let obj = f.child_by_field_name("object")?;
    if obj.kind() != "identifier" {
        return None;
    }
    Some((
        text(src, obj),
        text(src, f.child_by_field_name("property")?),
    ))
}

pub(super) fn scan(f: &File<'_>, g: &mut Graph) -> anyhow::Result<()> {
    let tree = f.parse()?;
    let mut stack = vec![tree.root_node()];
    let mut bindings = Map::new();
    let mut blocked = Set::new();
    let mut calls = Vec::new();
    let mut imported = false;
    while let Some(n) = stack.pop() {
        match n.kind() {
            "import_statement"
                if n.child_by_field_name("source").and_then(|s| f.literal(s))
                    == Some("kafkajs") =>
            {
                let mut children = n.walk();
                imported |= n.named_children(&mut children).any(|clause| {
                    clause.kind() == "import_clause"
                        && clause.named_children(&mut clause.walk()).any(|items| {
                            items.kind() == "named_imports"
                                && items
                                    .named_children(&mut items.walk())
                                    .any(|s| f.text(s) == "Kafka")
                        })
                });
            }
            "variable_declarator" => {
                if let (Some(name), Some(v)) = (
                    n.child_by_field_name("name"),
                    n.child_by_field_name("value"),
                ) {
                    if module_const(n)
                        && name.kind() == "object_pattern"
                        && v.kind() == "call_expression"
                        && v.child_by_field_name("function")
                            .is_some_and(|x| f.text(x) == "require")
                        && arg(v, 0).and_then(|a| f.literal(a)) == Some("kafkajs")
                    {
                        imported |= name
                            .named_children(&mut name.walk())
                            .any(|s| f.text(s) == "Kafka");
                    }
                    if module_const(n) && name.kind() == "identifier" {
                        bindings.insert(f.text(name), v);
                    } else if name.kind() == "identifier" {
                        blocked.insert(f.text(name));
                    }
                }
            }
            "formal_parameters" | "object_pattern" | "array_pattern" | "catch_clause" => {
                for item in n.named_children(&mut n.walk()) {
                    let id = item.child_by_field_name("pattern").unwrap_or(item);
                    if id.kind() == "identifier"
                        || id.kind() == "shorthand_property_identifier_pattern"
                    {
                        blocked.insert(f.text(id));
                    }
                }
            }
            "arrow_function" => {
                if let Some(param) = n.child_by_field_name("parameter") {
                    blocked.insert(f.text(param));
                }
            }
            "call_expression" => calls.push(n),
            _ => (),
        }
        stack.extend(n.named_children(&mut n.walk()));
    }
    if !imported || blocked.contains("require") {
        return Ok(());
    }
    let binding = |key: &str| {
        bindings
            .get(key)
            .copied()
            .filter(|_| !blocked.contains(key))
    };
    let literal = |n: Node| {
        if n.kind() == "identifier" {
            binding(f.text(n)).and_then(|v| f.literal(v))
        } else {
            f.literal(n)
        }
    };
    for n in calls.into_iter().rev() {
        let Some((receiver, method @ ("send" | "subscribe"))) = member(f.src, n) else {
            continue;
        };
        let consumer = method == "subscribe";
        let Some((client, factory)) = binding(receiver).and_then(|v| member(f.src, v)) else {
            continue;
        };
        if factory != if consumer { "consumer" } else { "producer" } {
            continue;
        }
        let Some(ctor) = binding(client).filter(|v| {
            v.kind() == "new_expression"
                && v.child_by_field_name("constructor")
                    .is_some_and(|c| f.text(c) == "Kafka")
        }) else {
            continue;
        };
        let Some(obj) = arg(n, 0).filter(|a| a.kind() == "object") else {
            continue;
        };
        let line = n.start_position().row + 1;
        let Some(topic) = f.prop(obj, "topic").and_then(literal).filter(|s| {
            !s.is_empty()
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        }) else {
            g.issues
                .insert(format!("dynamic Kafka topic: {}:{}:{line}", f.repo, f.file));
            continue;
        };
        let mut brokers = Set::new();
        if let Some(a) = arg(ctor, 0)
            .and_then(|cfg| f.prop(cfg, "brokers"))
            .filter(|a| a.kind() == "array")
        {
            brokers.extend(
                a.named_children(&mut a.walk())
                    .filter_map(literal)
                    .map(|s| s.trim().to_lowercase()),
            );
        }
        let symbol = f.caller(n).or_else(|| {
            only(
                f.rows
                    .iter()
                    .filter(|r| r[0] == f.file && r[2] == receiver && r[3] == "Variable"),
            )
            .map(|r| format!("{}:{}", f.repo, r[1]))
        });
        if symbol.is_none() {
            g.issues.insert(format!(
                "unresolved Kafka symbol: {}:{}:{line} {topic}",
                f.repo, f.file
            ));
        }
        let site = Site {
            repo: f.repo.into(),
            file: f.file.into(),
            line,
            offset: n.start_byte(),
            brokers,
            symbol,
            key: format!("KAFKA {topic}"),
        };
        if consumer {
            g.routes.push(site)
        } else {
            g.calls.push(site)
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::multi::api::{kafka, Config};

    fn analyze(src: &str) -> Graph {
        let mut g = Graph::default();
        scan(
            &File {
                repo: "web",
                file: "post.ts",
                src,
                config: &Config::default(),
                rows: &[vec![
                    "post.ts".into(),
                    "post.ts::post".into(),
                    "post".into(),
                    "Function".into(),
                ]],
            },
            &mut g,
        )
        .unwrap();
        kafka::scan(
            &mut g,
            "worker",
            "main.py",
            r#"from kafka import KafkaConsumer
consumer = KafkaConsumer("events",bootstrap_servers="localhost:9092")
"#,
            &[vec![
                "main.py".into(),
                "main.py::consumer".into(),
                "consumer".into(),
                "Variable".into(),
            ]],
        );
        g.connect();
        g
    }
    #[test]
    fn links_to_module_level_python_subscription() {
        let src = r#"import { Kafka } from 'kafkajs';
const client = new Kafka({brokers:['localhost:9092']});
const topic = 'events';
const producer = client.producer();
export async function post() { await producer.send({topic: topic, messages: []}) }"#;
        let g = analyze(src);
        assert_eq!(g.links.len(), 1);
        assert_eq!(
            g.links[0].caller.symbol.as_deref(),
            Some("web:post.ts::post")
        );
        assert_eq!(
            g.links[0].handler.symbol.as_deref(),
            Some("worker:main.py::consumer")
        );
        for bad in [
            src.replace("localhost", "other"),
            src.replace("events", "Events"),
            src.replace("kafkajs", "fake"),
            src.replace("post()", "post(producer)"),
            src.replace("producer.send", "mail.send"),
            src.replace("topic: topic", "topic: req.topic"),
        ] {
            assert!(analyze(&bad).links.is_empty(), "{bad}");
        }
    }
    #[test]
    fn commonjs_consumer_uses_single_topic() {
        let g = analyze(
            r#"const { Kafka } = require("kafkajs");
const k = new Kafka({});
const c = k.consumer({groupId:"g"});
function post() { c.subscribe({topic:"updates"}); }"#,
        );
        assert!(g
            .routes
            .iter()
            .any(|s| s.repo == "web" && s.key == "KAFKA updates"));
    }
}
