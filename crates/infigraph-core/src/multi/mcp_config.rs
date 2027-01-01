//! Resolve project defaults without launching servers or inspecting user settings.
use super::*;
use std::path::PathBuf;

// A generic probe can be corroborated by one project launcher. Require the
// adapter to name that exact package too, not merely a matching tool.
pub(super) fn project_launcher(root: &Path, src: &str) -> Option<String> {
    let data = read(root, Path::new(".mcp.json"))?;
    let j: serde_json::Value = serde_json::from_str(&data).ok()?;
    let server = only(j["mcpServers"].as_object()?.values())?;
    let command = server["command"].as_str()?;
    let name = match command {
        "uvx" | "npx" => {
            let mut args = server["args"].as_array()?.iter();
            loop {
                match args.next()?.as_str()? {
                    "-y" | "--yes" | "--offline" => continue,
                    "--python" if command == "uvx" => {
                        args.next()?.as_str()?;
                    }
                    s if s.starts_with('-') => return None,
                    s => break s,
                }
            }
        }
        _ => command,
    };
    (name.len() > 2
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_-./@".contains(&c))
        && src.contains(&format!("`{name}`")))
    .then(|| name.to_owned())
}

fn module(root: &Path, file: &Path, spec: &str) -> Option<PathBuf> {
    if spec.starts_with("./") || spec.starts_with("../") {
        let base = file.parent()?.join(spec);
        return only(["ts", "js"].into_iter().filter_map(|ext| {
            let path = root.join(base.with_extension(ext)).canonicalize().ok()?;
            let rel = path.strip_prefix(root).ok()?;
            (!super::super::test_file(rel.to_str()?)).then(|| rel.to_owned())
        }));
    }
    // Resolve a sibling workspace only when the manifest declares this exact import.
    let leaf = spec.rsplit('/').next()?;
    if leaf.is_empty() || leaf.starts_with('.') {
        return None;
    }
    file.ancestors().skip(1).find_map(|dir| {
        let sibling = dir.join(leaf);
        let manifest = read(root, &sibling.join("package.json"))?;
        let pkg: serde_json::Value = serde_json::from_str(&manifest).ok()?;
        (pkg["name"].as_str()? == spec).then(|| sibling.join("src/index.ts"))
    })
}

fn named(src: &str, n: Node, name: &str, kind: &str) -> bool {
    let mut todo = vec![n];
    while let Some(node) = todo.pop() {
        if node.kind() == kind && text(src, node) == name {
            return true;
        }
        let mut cursor = node.walk();
        todo.extend(node.named_children(&mut cursor));
    }
    false
}

fn exported(root: &Path, file: &Path, name: &str, key: Option<&str>, depth: u8) -> Option<String> {
    if depth > 3 {
        return None;
    }
    let src = read(root, file)?;
    let tree = parse(&src, false)?;
    let mut c = tree.root_node().walk();
    let result = only(tree.root_node().named_children(&mut c).filter_map(|n| {
        if n.kind() != "export_statement" {
            return None;
        }
        if named(&src, n, name, "export_specifier") {
            let spec = literal(&src, n.child_by_field_name("source")?)?;
            return exported(root, &module(root, file, spec)?, name, key, depth + 1);
        }
        let decl = n.child_by_field_name("declaration")?;
        if decl.kind() != "lexical_declaration" || !text(&src, decl).starts_with("const ") {
            return None;
        }
        let binding = decl.named_child(0)?;
        if text(&src, binding.child_by_field_name("name")?) != name {
            return None;
        }
        let mut value = binding.child_by_field_name("value")?;
        if value.kind() == "as_expression" {
            value = value.named_child(0)?
        }
        if let Some(key) = key {
            if value.kind() != "object" || text(&src, value).contains("...") {
                return None;
            }
            value = field(&src, value, key)?;
        }
        literal(&src, default_value(&src, value)).map(str::to_owned)
    }));
    result
}

fn default_value<'a>(src: &str, n: Node<'a>) -> Node<'a> {
    if n.kind() == "binary_expression"
        && n.child_by_field_name("operator")
            .is_some_and(|op| matches!(text(src, op), "??" | "||"))
    {
        return n.child_by_field_name("right").unwrap_or(n);
    }
    n
}

fn imported(root: &Path, file: &str, f: &File<'_, '_>, node: Node) -> Option<String> {
    let expr = text(f.src, node);
    let (name, key) = expr
        .split_once('.')
        .map_or((expr, None), |(n, k)| (n, Some(k)));
    let mut c = f.root.walk();
    let import =
        only(f.root.named_children(&mut c).filter(|n| {
            n.kind() == "import_statement" && named(f.src, *n, name, "import_specifier")
        }))?;
    let spec = literal(f.src, import.child_by_field_name("source")?)?;
    exported(root, &module(root, Path::new(file), spec)?, name, key, 0)
}

fn configured<'s, 't>(root: &Path, file: &str, f: &File<'s, 't>, n: Node<'t>) -> Option<String> {
    let v = default_value(f.src, f.value(n).unwrap_or(n));
    literal(f.src, v)
        .map(str::to_owned)
        .or_else(|| imported(root, file, f, v))
}

pub(super) fn resolve<'t>(
    root: &Path,
    file: &str,
    f: &File<'_, 't>,
    transports: &[Node<'t>],
) -> Option<Identity> {
    let mut launch = None;
    let mut endpoint = None;
    for &n in transports {
        match method(f.src, n)? {
            "StdioClientTransport" => {
                let command = configured(root, file, f, field(f.src, arg(n, 0)?, "command")?)?;
                if matches!(
                    command.as_str(),
                    "uvx" | "npx" | "node" | "python" | "python3"
                ) {
                    return None;
                }
                launch = Some(command);
            }
            "StreamableHTTPClientTransport" | "SSEClientTransport" => {
                let mut url = arg(n, 0)?;
                if method(f.src, url) == Some("URL") {
                    if arg(url, 1).is_some() {
                        return None;
                    }
                    url = arg(url, 0)?;
                }
                endpoint = Some(mcp_endpoint::normalize(&configured(root, file, f, url)?)?);
            }
            _ => return None,
        }
    }
    match (launch, endpoint, transports) {
        (Some(command), Some(url), [a, b]) if scope(*a) == scope(*b) => {
            let mut parent = a.parent()?;
            while parent.kind() != "function_declaration" {
                parent = parent.parent()?
            }
            if parent.id() != scope(*a) {
                return None;
            }
            let factory = text(f.src, parent.child_by_field_name("name")?);
            let connect = only(
                f.calls
                    .iter()
                    .copied()
                    .filter(|&n| method(f.src, n) == Some("connect")),
            )?;
            let builder = f.value(arg(connect, 0)?)?;
            if method(f.src, builder) != Some(factory) || receiver(f.src, builder).is_some() {
                return None;
            }
            let client = receiver(f.src, connect)?;
            let call = only(
                f.calls
                    .iter()
                    .copied()
                    .filter(|&n| method(f.src, n) == Some("callTool")),
            )?;
            if receiver(f.src, call) != Some(client) || call.start_byte() < connect.end_byte() {
                return None;
            }
            Some(Identity::Defaults(command, url))
        }
        (Some(command), None, [_]) => Some(Identity::Local(Launch {
            command,
            install: None,
            source: "configured default",
        })),
        (None, Some(url), [_]) => Some(Identity::Remote("configured endpoint", url)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launcher_requires_one_project_entry_and_adapter_evidence() {
        let d = tempfile::tempdir().unwrap();
        let root = &d.path().canonicalize().unwrap();
        let config = root.join(".mcp.json");
        fs::write(
            &config,
            r#"{"mcpServers":{"a":{"command":"uvx","args":["--python","3.11","example-mcp"]}}}"#,
        )
        .unwrap();
        assert_eq!(
            project_launcher(root, "Use `example-mcp`").as_deref(),
            Some("example-mcp")
        );
        assert_eq!(project_launcher(root, "Use `other`"), None);
        fs::write(
            config,
            r#"{"mcpServers":{"a":{"command":"example-mcp"},"b":{"command":"other"}}}"#,
        )
        .unwrap();
        assert_eq!(project_launcher(root, "`example-mcp`"), None);
    }

    #[test]
    fn workspace_defaults_follow_named_exports_and_reject_cycles() {
        let d = tempfile::tempdir().unwrap();
        let root = &d.path().canonicalize().unwrap();
        let dir = root.join("packages/config/src");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.parent().unwrap().join("package.json"),
            r#"{"name":"@demo/config"}"#,
        )
        .unwrap();
        fs::write(dir.join("index.ts"), "export { OPTS } from './values.js';").unwrap();
        let values = dir.join("values.ts");
        fs::write(&values,"export const OPTS = { program: process.env.CMD ?? 'example-mcp', url:'https://example.org/mcp' } as const;").unwrap();
        let src = r#"import { OPTS } from '@demo/config';
            function build(options) {
              const command = options.cmd ?? OPTS.program;
              if(options.http) return new StreamableHTTPClientTransport(new URL(OPTS.url));
              return new StdioClientTransport({command});
            }
            async function run(){
              const t=build({});
              await client.connect(t);
              await client.callTool({name:'test'});
            }"#;
        let tree = parse(src, false).unwrap();
        let f = File::parse(src, tree.root_node());
        let transports: Vec<_> = f
            .calls
            .iter()
            .copied()
            .filter(|&n| method(src, n).is_some_and(transport))
            .collect();
        let lookup = || resolve(root, "packages/app/src/tools.ts", &f, &transports);
        assert!(
            matches!(lookup(),Some(Identity::Defaults(c,u)) if c=="example-mcp" && u=="https://example.org/mcp")
        );
        fs::write(values, "export { OPTS } from './index.js';").unwrap();
        assert!(lookup().is_none());
    }
}
