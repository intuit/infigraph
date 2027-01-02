//! Prove static integer transfers from JavaScript to Python.
//! Neither the command nor the received code is executed.
#[path = "payload.rs"]
mod payload;
use super::{ast::snippets, flow};
use std::{collections::HashMap, path::Path};
use tree_sitter::Node;

pub(super) fn supported(answer: &str, evidence: &[&str], roots: &[&str]) -> bool {
    answer.len() <= 1024
        && (1..=8).contains(&evidence.len())
        && roots.len() == evidence.len()
        && (answer.contains(" maps to ") || evidence.iter().any(|s| s.contains("execFileSync")))
        && prove(answer, evidence, roots) == Some(true)
}

fn integer(s: &str) -> Option<&str> {
    let n = s.parse::<i64>().ok()?;
    (n.unsigned_abs() < 1 << 53 && n.to_string() == s).then_some(s)
}

fn identifier(s: &str) -> bool {
    !s.is_empty()
        && !s.as_bytes()[0].is_ascii_digit()
        && s.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
}

fn literal(s: &str) -> Option<&str> {
    let q = s.chars().next()?;
    let inner = s.strip_prefix(q)?.strip_suffix(q)?;
    (matches!(q, '"' | '\'') && !inner.contains([q, '\\', '\n', '\r'])).then_some(inner)
}

fn prove(answer: &str, evidence: &[&str], roots: &[&str]) -> Option<bool> {
    let claim = answer.trim().trim_end_matches('.');
    let mapping = claim.split_once(" maps to ");
    let (call, result) = mapping.or_else(|| claim.split_once(" returns "))?;
    let (name, raw) = call.trim_matches('`').strip_suffix(')')?.split_once('(')?;
    let args = raw
        .split(',')
        .map(|a| integer(a.trim()))
        .collect::<Option<Vec<_>>>()?;
    let mut entries = Vec::new();
    let mut caller = None;
    for (i, (&receipt, &root)) in evidence.iter().zip(roots).enumerate() {
        let group = snippets(receipt);
        if group.is_empty()
            || group.len() != receipt.matches("\n#### ").count()
            || !Path::new(root).is_absolute()
        {
            return None;
        }
        if group.len() == 1 && group[0].name == name {
            caller = Some(i);
        }
        entries.extend(group.into_iter().map(|s| (s, Path::new(root))));
    }
    let mut starts = entries.iter().filter(|(s, _)| s.name == name);
    let (js, root) = starts.next()?;
    let path = Path::new(js.path);
    if starts.next().is_some()
        || matches!(name, "String" | "Number" | "require" | "__dirname")
        || !matches!(path.extension()?.to_str()?, "js" | "cjs" | "ts")
        || path
            .components()
            .any(|c| !matches!(c, std::path::Component::Normal(_)))
    {
        return None;
    }
    let text = |n: Node| &js.source[n.byte_range()];
    let f = js.tree.root_node().named_child(0)?;
    let params = f.child_by_field_name("parameters")?;
    let body = f.child_by_field_name("body")?;
    let ret = body.named_child(0)?;
    if f.kind() != "function_declaration"
        || f.child(0)?.kind() != "function"
        || text(f.child_by_field_name("name")?) != name
        || params.named_child_count() != args.len()
        || body.named_child_count() != 1
        || ret.kind() != "return_statement"
        || ret.named_child_count() != 1
    {
        return None;
    }
    let mut vars = HashMap::new();
    for (i, arg) in args.into_iter().enumerate() {
        let p = text(params.named_child(i as u32)?);
        if !identifier(p)
            || matches!(p, "String" | "Number" | "require" | "__dirname")
            || vars.insert(p, arg).is_some()
        {
            return None;
        }
    }
    let number = ret.named_child(0)?;
    if mapping.is_some() {
        return payload::verify(result, number, js, &vars, &entries);
    }
    let result = integer(result.trim_matches('`'))?;
    let wrapper = number.child_by_field_name("arguments")?;
    let exec = wrapper.named_child(0)?;
    if number.kind() != "call_expression"
        || text(number.child_by_field_name("function")?) != "Number"
        || wrapper.named_child_count() != 1
        || exec.kind() != "call_expression"
        || !matches!(
            text(exec.child_by_field_name("function")?),
            "require('node:child_process').execFileSync"
                | "require(\"node:child_process\").execFileSync"
        )
    {
        return None;
    }
    let command = exec.child_by_field_name("arguments")?;
    let argv = command.named_child(1)?;
    let opts = command.named_child(2)?;
    let pair = opts.named_child(0)?;
    if command.named_child_count() != 3
        || literal(text(command.named_child(0)?))? != "python3"
        || argv.kind() != "array"
        || literal(text(argv.named_child(0)?))? != "-c"
        || opts.kind() != "object"
        || opts.named_child_count() != 1
        || text(pair.child_by_field_name("key")?) != "cwd"
    {
        return None;
    }
    // Array holes change sys.argv indices.
    if argv.child_count() != 2 * argv.named_child_count() + 1 {
        return None;
    }
    let cwd = pair.child_by_field_name("value")?;
    let mut dir = root.join(path.parent()?);
    if text(cwd) != "__dirname" {
        if text(cwd.child_by_field_name("left")?) != "__dirname"
            || text(cwd.child_by_field_name("operator")?) != "+"
        {
            return None;
        }
        let suffix = literal(text(cwd.child_by_field_name("right")?))?.strip_prefix('/')?;
        if Path::new(suffix).is_absolute() {
            return None;
        }
        dir.push(suffix);
    }
    let script = literal(text(argv.named_child(1)?))?;
    let (module, rest) = script
        .strip_prefix("import sys; from ")?
        .split_once(" import ")?;
    let (target, invocation) = rest.split_once("; print(")?;
    if !identifier(module) || !identifier(target) || matches!(target, "int" | "sys" | "print") {
        return None;
    }
    let mut targets = entries.iter().filter(|(s, _)| s.name == target);
    let (py, owner) = targets.next()?;
    let owner = owner.canonicalize().ok()?;
    let expected = dir.canonicalize().ok()?.join(format!("{module}.py"));
    if targets.next().is_some()
        || !expected.starts_with(&owner)
        || owner.join(py.path) != expected
        || Path::new(py.path).is_absolute()
    {
        return None;
    }
    let mut values = Vec::new();
    for i in 2..argv.named_child_count() {
        let arg = text(argv.named_child(i as u32)?);
        values.push(*vars.get(arg.strip_prefix("String(")?.strip_suffix(')')?)?);
    }
    let indices = invocation
        .strip_prefix(target)?
        .strip_prefix('(')?
        .strip_suffix("))")?;
    let mut mapped = Vec::new();
    for expr in indices.split(',') {
        let index = expr
            .trim()
            .strip_prefix("int(sys.argv[")?
            .strip_suffix("])")?;
        let i = integer(index)?.parse::<usize>().ok()?.checked_sub(1)?;
        mapped.push(*values.get(i)?);
    }
    // The Node receipt is consumed above. Require the Python verifier to
    // account for every remaining repository, including transitive imports.
    let mut data = Vec::new();
    let mut providers = Vec::new();
    for (i, (&receipt, &root)) in evidence.iter().zip(roots).enumerate() {
        if Some(i) == caller {
            continue;
        }
        data.push(receipt);
        providers.push(root);
    }
    Some(flow::supported(
        &format!("{target}({}) returns {result}", mapped.join(",")),
        &data,
        &providers,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn verifies_argv_order_and_module_identity() {
        let js = "## Memory Context: relay\n\n### Code (1 results)\n\n#### client.js::relay (score: 1)\nKind: Function\n```\nfunction relay(x,y) { return Number(require('node:child_process').execFileSync('python3', ['-c', 'import sys; from worker import transform; print(transform(int(sys.argv[2]), int(sys.argv[1])))', String(x), String(y)], {cwd: __dirname + '/src'})); }\n```";
        let py = "## Memory Context: transform\n\n### Code (1 results)\n\n#### worker.py::transform (score: 1)\nKind: Function\n```\ndef transform(a,b):\n    return a\n```";
        let root = std::env::current_dir().unwrap();
        let provider = root.join("src");
        let roots = [root.to_str().unwrap(), provider.to_str().unwrap()];
        let claim = "relay(3,9) returns 9";
        assert!(supported(claim, &[js, py], &roots));
        let alias = provider.join("../src");
        assert!(supported(
            claim,
            &[js, py],
            &[roots[0], alias.to_str().unwrap()]
        ));
        assert!(!supported("relay(3,9) returns 3", &[js, py], &roots));
        assert!(!supported(claim, &[js, py], &[roots[0]; 2]));
        for (a, b) in [
            ("worker", "other"),
            ("argv[2]", "argv[3]"),
            ("node:child_process", "shim"),
            ("String(y)", "String(x)"),
            ("return Number", "return parseInt"),
        ] {
            assert!(!supported(claim, &[&js.replace(a, b), py], &roots));
        }
    }
}
