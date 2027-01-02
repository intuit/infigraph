//! Static Python Kafka publish and subscription sites in the group overlay.
use super::{arg, only, text, Graph, Map, Set, Site};
use tree_sitter::{Node, Parser};

fn owner(mut n: Node) -> Node {
    while let Some(p) = n.parent() {
        if p.kind() == "function_definition" {
            return p;
        }
        n = p;
    }
    n
}

fn string(src: &str, n: Node) -> Option<String> {
    if n.kind() != "string" || n.named_child_count() != 3 {
        return None;
    }
    let content = n.named_child(1)?;
    let value = text(src, content);
    (content.kind() == "string_content" && !value.contains('\\')).then(|| value.to_owned())
}

fn field<'a>(src: &str, args: Node<'a>, name: &str) -> Option<Node<'a>> {
    let mut c = args.walk();
    let value = args.named_children(&mut c).find_map(|n| {
        let key = n
            .child_by_field_name("name")
            .or_else(|| n.child_by_field_name("key"))?;
        (text(src, key).trim_matches(['\'', '"']) == name)
            .then(|| n.child_by_field_name("value"))?
    });
    value
}

#[derive(Default)]
struct Python<'a, 's> {
    src: &'s str,
    imports: Set<String>,
    factories: Map<&'s str, Option<Node<'a>>>,
    assignments: Map<(usize, &'s str), Option<Node<'a>>>,
}

impl<'a, 's> Python<'a, 's> {
    fn resolve(&self, mut n: Node<'a>) -> Option<Node<'a>> {
        for _ in 0..8 {
            if !matches!(n.kind(), "identifier" | "attribute") {
                return Some(n);
            }
            let scope = owner(n);
            let key = text(self.src, n);
            let v = (*self
                .assignments
                .get(&(scope.id(), key))
                .or_else(|| self.assignments.get(&(0, key)))?)?;
            if v.end_byte() > n.start_byte() {
                return None;
            }
            n = v;
        }
        None
    }

    fn event(&self, n: Node<'a>) -> Option<(bool, Vec<Node<'a>>, Set<String>)> {
        let src = self.src;
        let target = n.child_by_field_name("function")?;
        let args = n.child_by_field_name("arguments")?;
        let attr = target
            .child_by_field_name("attribute")
            .map(|a| text(src, a));
        let method = attr.unwrap_or("");
        let constructor = if matches!(method, "produce" | "send" | "subscribe") {
            self.resolve(target.child_by_field_name("object")?)?
        } else {
            n
        };
        let name = text(src, constructor.child_by_field_name("function")?);
        let constructor = if let Some(returned) = self.factories.get(name) {
            if arg(constructor, 0).is_some()
                || self
                    .assignments
                    .contains_key(&(owner(constructor).id(), name))
                || self.assignments.contains_key(&(0, name))
            {
                return None;
            }
            (*returned)?
        } else {
            constructor
        };
        let ctor = text(src, constructor.child_by_field_name("function")?);
        if !self.imports.contains(ctor) {
            return None;
        }
        let kind = ctor.rsplit('.').next()?;
        let consumer = matches!(kind, "Consumer" | "KafkaConsumer");
        let inputs = constructor.child_by_field_name("arguments")?;
        let first = || arg(n, 0).filter(|a| a.kind() != "keyword_argument");
        let topics = match (kind, method) {
            ("Producer", "produce") | ("KafkaProducer", "send") => {
                vec![field(src, args, "topic").or_else(first)?]
            }
            ("Consumer" | "KafkaConsumer", "subscribe") => {
                let list = field(src, args, "topics").or_else(first)?;
                match self.resolve(list) {
                    Some(v) if matches!(v.kind(), "list" | "tuple" | "set") => v
                        .named_children(&mut v.walk())
                        .filter(|s| s.kind() != "comment")
                        .collect(),
                    _ => vec![list],
                }
            }
            ("KafkaConsumer", _) if n == constructor => args
                .named_children(&mut args.walk())
                .filter(|s| !matches!(s.kind(), "comment" | "keyword_argument"))
                .collect(),
            _ => return None,
        };
        if topics.is_empty() {
            return None;
        }
        let mut brokers = Set::new();
        let broker = field(src, inputs, "bootstrap_servers").or_else(|| {
            field(
                src,
                self.resolve(arg(constructor, 0)?)?,
                "bootstrap.servers",
            )
        });
        if let Some(v) = broker.and_then(|s| self.resolve(s)) {
            if let Some(b) = string(src, v) {
                brokers.extend(b.split(',').map(|s| s.trim().to_lowercase()));
            } else if matches!(v.kind(), "tuple" | "list") {
                brokers.extend(
                    v.named_children(&mut v.walk())
                        .filter_map(|a| string(src, a))
                        .map(|s| s.to_lowercase()),
                );
            }
        }
        Some((consumer, topics, brokers))
    }
}

pub(super) fn scan(g: &mut Graph, repo: &str, file: &str, src: &str, rows: &[Vec<String>]) {
    if !src.contains("kafka") {
        return;
    }
    let mut p = Parser::new();
    if p.set_language(&tree_sitter_python::LANGUAGE.into())
        .is_err()
    {
        return;
    }
    let Some(tree) = p.parse(src, None) else {
        return;
    };
    let mut parsed = Python {
        src,
        ..Default::default()
    };
    // Only unwrap simple zero-argument factories. Keep the original
    // constructor node so broker configuration resolves in its own scope.
    let root = tree.root_node();
    for def in root
        .named_children(&mut root.walk())
        .filter(|n| n.kind() == "function_definition")
    {
        let Some(name) = def.child_by_field_name("name") else {
            continue;
        };
        let returned = (|| {
            if def.child_by_field_name("parameters")?.named_child_count() != 0
                || def.child(0)?.kind() != "def"
            {
                return None;
            }
            let body = def.child_by_field_name("body")?;
            let mut ret = None;
            for stmt in body.named_children(&mut body.walk()) {
                match stmt.kind() {
                    "comment" => (),
                    "expression_statement" if ret.is_none() => (),
                    "return_statement" if ret.is_none() => {
                        ret = stmt.named_child(0).filter(|v| v.kind() == "call")
                    }
                    _ => return None,
                }
            }
            ret
        })();
        parsed
            .factories
            .entry(text(src, name))
            .and_modify(|v| *v = None)
            .or_insert(returned);
    }
    let mut stack = vec![root];
    let mut calls = Vec::new();
    while let Some(n) = stack.pop() {
        match n.kind() {
            "import_from_statement" | "import_statement"
                if n.parent() == Some(tree.root_node()) =>
            {
                let module = n.child_by_field_name("module_name").map(|m| text(src, m));
                for item in n.children_by_field_name("name", &mut n.walk()) {
                    let name = text(src, item);
                    match (module, name) {
                        (Some("kafka"), "KafkaProducer" | "KafkaConsumer")
                        | (Some("confluent_kafka"), "Producer" | "Consumer") => {
                            parsed.imports.insert(name.to_owned());
                        }
                        (None, "kafka" | "confluent_kafka") => {
                            let prefix = if name == "kafka" { "Kafka" } else { "" };
                            for ty in ["Producer", "Consumer"] {
                                parsed.imports.insert(format!("{name}.{prefix}{ty}"));
                            }
                        }
                        _ => (),
                    }
                }
            }
            "assignment" | "augmented_assignment" | "parameters" => {
                let scope = owner(n);
                let id = if scope == tree.root_node() {
                    0
                } else {
                    scope.id()
                };
                let mut bind = |key, value| {
                    parsed
                        .assignments
                        .entry((id, key))
                        .and_modify(|v| *v = None)
                        .or_insert(value);
                };
                if n.kind() == "parameters" {
                    for v in n.named_children(&mut n.walk()) {
                        if let Some(name) = v.child_by_field_name("name").or_else(|| {
                            if v.kind() == "identifier" {
                                Some(v)
                            } else {
                                v.named_child(0)
                            }
                        }) {
                            bind(text(src, name), None);
                        }
                    }
                } else if let Some(left) = n.child_by_field_name("left") {
                    let direct = n
                        .parent()
                        .and_then(|s| s.parent())
                        .is_some_and(|b| b == scope || b.parent() == Some(scope));
                    let value = n.child_by_field_name("right").filter(|v| {
                        let factory = v.child_by_field_name("function").is_some_and(|f| {
                            parsed
                                .factories
                                .get(text(src, f))
                                .is_some_and(Option::is_some)
                        });
                        n.kind() == "assignment" && (direct || factory)
                    });
                    bind(text(src, left), value);
                }
            }
            "call" => calls.push(n),
            _ => (),
        }
        stack.extend(n.named_children(&mut n.walk()));
    }
    for n in calls.into_iter().rev() {
        let Some((consumer, topics, brokers)) = parsed.event(n) else {
            continue;
        };
        let line = n.start_position().row + 1;
        // A module-level subscription may have an indexed consumer variable
        // instead of an enclosing function. Keep that specific declaration.
        let scope = owner(n);
        let module = scope.kind() == "module";
        let name = if module {
            n.parent()
                .filter(|p| p.kind() == "assignment" && p.child_by_field_name("right") == Some(n))
                .and_then(|p| p.child_by_field_name("left"))
                .filter(|v| v.kind() == "identifier")
        } else {
            scope.child_by_field_name("name")
        };
        let symbol = name.and_then(|f| {
            let ids = rows
                .iter()
                .filter(|r| {
                    r[0] == file
                        && r[2] == text(src, f)
                        && if module {
                            r[3] == "Variable"
                        } else {
                            matches!(r[3].as_str(), "Function" | "Method")
                        }
                })
                .map(|r| &r[1])
                .collect::<Set<_>>();
            only(ids.into_iter()).map(|id| format!("{repo}:{id}"))
        });
        let mut unique = Set::new();
        for node in topics {
            let Some(topic) = parsed
                .resolve(node)
                .and_then(|s| string(src, s))
                .filter(|t| {
                    !t.is_empty()
                        && t.bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
                })
            else {
                g.issues
                    .insert(format!("dynamic Kafka topic: {repo}:{file}:{line}"));
                continue;
            };
            if !unique.insert(topic.clone()) {
                continue;
            }
            if symbol.is_none() {
                g.issues.insert(format!(
                    "unresolved Kafka symbol: {repo}:{file}:{line} {topic}"
                ));
            }
            let site = Site {
                repo: repo.into(),
                file: file.into(),
                offset: n.start_byte(),
                line,
                symbol: symbol.clone(),
                brokers: brokers.clone(),
                key: format!("KAFKA {topic}"),
            };
            if consumer {
                g.routes.push(site)
            } else {
                g.calls.push(site)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn add(g: &mut Graph, repo: &str, src: &str) {
        scan(
            g,
            repo,
            "events.py",
            src,
            &[vec![
                "events.py".into(),
                "events.py::run".into(),
                "run".into(),
                "Function".into(),
            ]],
        );
    }

    #[test]
    fn topic_fanout_is_exact_and_respects_explicit_brokers() {
        let mut g = Graph::default();
        add(
            &mut g,
            "orders",
            r#"from confluent_kafka import Producer
TOPIC = "orders.v1"
p=Producer({"bootstrap.servers": "broker:9092"})
def run():
    p.produce(TOPIC,b"")
"#,
        );
        add(
            &mut g,
            "audit",
            r#"import confluent_kafka
def run():
    c=confluent_kafka.Consumer({"bootstrap.servers":"broker:9092"})
    topics=["orders.v1","orders.v1","other"]
    c.subscribe(topics)
"#,
        );
        add(
            &mut g,
            "notify",
            r#"from kafka import KafkaConsumer
def run():
    c=KafkaConsumer("orders.v1",bootstrap_servers=["broker:9092"])
"#,
        );
        add(
            &mut g,
            "different",
            r#"from kafka import KafkaConsumer
def run():
    KafkaConsumer("orders.v1",bootstrap_servers=["different:9092"])
    KafkaConsumer("ORDERS.v1")
"#,
        );
        g.connect();
        assert_eq!(g.links.len(), 2);
        assert_eq!(g.links[0].caller.line, 5);
        assert_eq!(g.links[0].handler.repo, "audit");
        assert_eq!(g.links[1].handler.repo, "notify");
        assert_eq!(g.links[1].caller.key, "KAFKA orders.v1");
        assert!(!serde_json::to_string(&g.links)
            .unwrap()
            .contains("broker:9092"));
    }

    #[test]
    fn single_return_consumer_factory_with_retry() {
        let src = r#"from confluent_kafka import Consumer
def connect():
    cfg={"bootstrap.servers":"localhost:9092"}
    return Consumer(cfg)
def run():
    while True:
        try:
            c=connect()
            break
        except Exception:
            pass
    c.subscribe(["orders"])
"#;
        let mut g = Graph::default();
        add(&mut g, "worker", src);
        assert_eq!(g.routes.len(), 1);
        assert!(g.routes[0].brokers.contains("localhost:9092"));
        for wrong in [
            src.replace("run():", "run(connect):"),
            src.replace(
                "return Consumer(cfg)",
                "if test: return Fake()\n    return Consumer(cfg)",
            ),
            src.replace("c.subscribe", "c=other\n    c.subscribe"),
        ] {
            let mut bad = Graph::default();
            add(&mut bad, "worker", &wrong);
            assert!(bad.routes.is_empty());
        }
    }

    #[test]
    fn reject_shadowed_dynamic_and_non_kafka_receivers() {
        let mut g = Graph::default();
        add(
            &mut g,
            "publish",
            r#"from kafka import KafkaProducer
TOPIC="global"
def run(TOPIC):
    p=KafkaProducer()
    p.send(TOPIC,b"")
    p.send(f"prefix.{TOPIC}",b"")
    p.send(topic="fixed",value=b"")
    mail.send("not-a-topic")
    unrelated.subscribe(["not-a-topic"])
"#,
        );
        add(
            &mut g,
            "fake",
            r#"from another import KafkaProducer
def run():
    KafkaProducer().send("fixed")
"#,
        );
        assert_eq!(g.calls.len(), 1);
        assert!(g.routes.is_empty());
        assert_eq!(g.issues.len(), 2);
        assert_eq!(g.calls[0].key, "KAFKA fixed");
    }
}
