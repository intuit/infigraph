//! Prove Python scalar results through concrete branches and positional calls.
use super::{
    ast::{snippets, Snippet},
    bindings,
};
use std::collections::HashMap;
use tree_sitter::Node;

pub(super) fn supported(answer: &str, evidence: &[&str], roots: &[&str]) -> bool {
    if answer.len() > 1024
        || !answer.contains(" returns ")
        || !(1..=8).contains(&evidence.len())
        || (!roots.is_empty() && roots.len() != evidence.len())
    {
        return false;
    }
    let Some((call, result)) = answer.trim().trim_end_matches('.').split_once(" returns ") else {
        return false;
    };
    let call = call.trim_matches('`');
    let (name, args) = match call.split_once('(') {
        Some((name, raw)) => {
            let Some(raw) = raw.strip_suffix(')') else {
                return false;
            };
            let mut args = Vec::new();
            if !raw.trim().is_empty() {
                for arg in raw.split(',') {
                    let Some(value) = scalar(arg.trim()) else {
                        return false;
                    };
                    args.push(value);
                }
            }
            (name, args)
        }
        None => (call, vec![]),
    };
    let mut entries = Vec::new();
    let mut owners = Vec::new();
    for (i, receipt) in evidence.iter().enumerate() {
        let group = snippets(receipt);
        if group.is_empty() || group.len() != receipt.matches("\n#### ").count() {
            return false;
        }
        owners.extend(std::iter::repeat_n(
            roots.get(i).copied().unwrap_or(""),
            group.len(),
        ));
        entries.extend(group);
    }
    let mut starts = entries
        .iter()
        .enumerate()
        .filter_map(|(i, s)| (s.name == name).then_some(i));
    let Some(start) = starts.next() else {
        return false;
    };
    if starts.next().is_some() {
        return false;
    }
    let mut flow = Flow {
        entries: &entries,
        roots: &owners,
        remaining: 8,
        visited: Vec::new(),
    };
    let Some(value) = flow.invoke(start, args) else {
        return false;
    };
    owners
        .iter()
        .all(|root| flow.visited.iter().any(|&i| owners[i] == *root))
        && scalar(result.trim_matches('`')).as_deref() == Some(value.as_str())
}

fn scalar(value: &str) -> Option<String> {
    if matches!(value, "True" | "False" | "None") || value.parse::<i64>().is_ok() {
        return Some(value.into());
    }
    let quote = value.chars().next()?;
    if !matches!(quote, '"' | '\'') {
        return None;
    }
    let inner = value.strip_prefix(quote)?.strip_suffix(quote)?;
    if inner.contains([quote, '\\', '\n']) {
        return None;
    }
    Some(format!("\"{inner}\""))
}

fn truth(value: &str) -> bool {
    !matches!(value, "False" | "None" | "\"\"") && value.parse::<i64>() != Ok(0)
}

struct Flow<'a> {
    entries: &'a [Snippet<'a>],
    roots: &'a [&'a str],
    remaining: u8,
    visited: Vec<usize>,
}

impl Flow<'_> {
    fn invoke(&mut self, index: usize, args: Vec<String>) -> Option<String> {
        self.remaining = self.remaining.checked_sub(1)?;
        self.visited.push(index);
        let entry = &self.entries[index];
        let f = entry.tree.root_node().named_child(0)?;
        let text = |n: Node| &entry.source[n.byte_range()];
        if !entry.path.ends_with(".py")
            || f.kind() != "function_definition"
            || f.child(0)?.kind() != "def"
            || text(f.child_by_field_name("name")?) != entry.name
        {
            return None;
        }
        let params = f.child_by_field_name("parameters")?;
        if params.named_child_count() != args.len() {
            return None;
        }
        let mut vars = HashMap::new();
        for (i, value) in args.into_iter().enumerate() {
            let param = params.named_child(i as u32)?;
            if param.kind() != "identifier" || vars.insert(text(param), value).is_some() {
                return None;
            }
        }
        let body = f.child_by_field_name("body")?;
        let mut imports = true;
        let mut pending: Vec<_> = body.named_children(&mut body.walk()).collect();
        pending.reverse();
        while let Some(stmt) = pending.pop() {
            if stmt.kind() == "comment" {
                continue;
            }
            if imports && matches!(stmt.kind(), "import_from_statement" | "import_statement") {
                if text(stmt)
                    .split(|c: char| !c.is_alphanumeric() && c != '_')
                    .any(|word| vars.contains_key(word))
                {
                    return None;
                }
                continue;
            }
            imports = false;
            if stmt.kind() == "if_statement" {
                let mut cursor = stmt.walk();
                let alternatives = stmt.children_by_field_name("alternative", &mut cursor);
                for clause in std::iter::once(stmt).chain(alternatives) {
                    let branch = if clause.kind() == "else_clause" {
                        clause.child_by_field_name("body")?
                    } else {
                        let test = clause.child_by_field_name("condition")?;
                        if !truth(&self.eval(index, test, &vars)?) {
                            continue;
                        }
                        clause.child_by_field_name("consequence")?
                    };
                    let start = pending.len();
                    pending.extend(branch.named_children(&mut branch.walk()));
                    pending[start..].reverse();
                    break;
                }
                continue;
            }
            if stmt.named_child_count() != 1 {
                return None;
            }
            let expr = stmt.named_child(0)?;
            if stmt.kind() == "return_statement" {
                return self.eval(index, expr, &vars);
            }
            if stmt.kind() != "expression_statement"
                || expr.kind() != "assignment"
                || expr.named_child_count() != 2
            {
                return None;
            }
            let lhs = expr.child_by_field_name("left")?;
            if lhs.kind() != "identifier" || vars.contains_key(text(lhs)) {
                return None;
            }
            let value = self.eval(index, expr.child_by_field_name("right")?, &vars)?;
            vars.insert(text(lhs), value);
        }
        None
    }

    fn eval(&mut self, index: usize, expr: Node, vars: &HashMap<&str, String>) -> Option<String> {
        let entry = &self.entries[index];
        let text = |n: Node| &entry.source[n.byte_range()];
        // Bound recursion even on deeply nested arithmetic expressions.
        if std::iter::successors(Some(expr), |n| n.parent())
            .nth(32)
            .is_some()
        {
            return None;
        }
        let mut child = |i| self.eval(index, expr.named_child(i)?, vars);
        match expr.kind() {
            "parenthesized_expression" if expr.named_child_count() == 1 => child(0),
            "conditional_expression" if expr.named_child_count() == 3 => {
                let test = child(1)?;
                child(if truth(&test) { 0 } else { 2 })
            }
            "not_operator" => Some(if truth(&child(0)?) { "False" } else { "True" }.into()),
            "unary_operator" if expr.child(0)?.kind() == "-" => {
                Some(child(0)?.parse::<i64>().ok()?.checked_neg()?.to_string())
            }
            "binary_operator" | "comparison_operator" if expr.child_count() == 3 => {
                let a = child(0)?;
                let b = child(1)?;
                let op = expr.child(1)?.kind();
                let ints = || Some((a.parse::<i64>().ok()?, b.parse::<i64>().ok()?));
                if expr.kind() == "binary_operator" {
                    let (x, y) = ints()?;
                    return Some(
                        match op {
                            "+" => x.checked_add(y),
                            "-" => x.checked_sub(y),
                            "*" => x.checked_mul(y),
                            _ => None,
                        }?
                        .to_string(),
                    );
                }
                let yes = if let Some((x, y)) = ints() {
                    match op {
                        "==" => x == y,
                        "!=" => x != y,
                        "<" => x < y,
                        "<=" => x <= y,
                        ">" => x > y,
                        ">=" => x >= y,
                        _ => return None,
                    }
                } else {
                    match op {
                        "is" if b == "None" => a == b,
                        "is not" if b == "None" => a != b,
                        "==" | "!=" if a.parse::<i64>().is_err() && b.parse::<i64>().is_err() => {
                            (a == b) == (op == "==")
                        }
                        _ => return None,
                    }
                };
                Some(if yes { "True" } else { "False" }.into())
            }
            "identifier" => vars.get(text(expr)).cloned(),
            "integer" | "string" | "true" | "false" | "none" => scalar(text(expr)),
            "call" => {
                let target = expr.child_by_field_name("function")?;
                if !matches!(target.kind(), "identifier" | "attribute") {
                    return None;
                }
                let name = text(target);
                let binding = name.split('.').next()?;
                if vars.contains_key(binding)
                    || entry.source.lines().any(|line| {
                        line.trim_start()
                            .strip_prefix(binding)
                            .is_some_and(|s| s.trim_start().starts_with('='))
                    })
                {
                    return None;
                }
                let next = bindings::resolve(index, name, self.entries, self.roots)?;
                let arguments = expr.child_by_field_name("arguments")?;
                let mut args = vec![];
                let mut cursor = arguments.walk();
                for arg in arguments.named_children(&mut cursor) {
                    if arg.kind() == "call" {
                        return None;
                    }
                    args.push(self.eval(index, arg, vars)?);
                }
                self.invoke(next, args)
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn receipt(path: &str, name: &str, code: &str) -> String {
        format!("## Memory Context: lookup\n\n### Code (1 results)\n\n#### {path}::{name} (score: 1.000)\nKind: Function\n```\n{code}\n```")
    }
    #[test]
    fn follows_positional_arguments_across_aliases() {
        let a = receipt(
            "client.py", "load",
            "def load(x, y):\n    from lib import transform as map_value\n    value = y\n    out = map_value(value, x)\n    return out");
        let b = receipt("lib.py", "transform", "def transform(a, b):\n    return a");
        let roots = ["/repo", "/repo"];
        assert!(supported("load(1, 42) returns 42", &[&a, &b], &roots));
        assert!(!supported("load(1, 42) returns 1", &[&a, &b], &roots));
        assert!(!supported("load(1) returns 42", &[&a, &b], &roots));
        let unrelated = receipt("c.py", "other", "def other(): return 42");
        assert!(!supported(
            "load(1, 42) returns 42",
            &[&a, &b, &unrelated],
            &["/repo", "/repo", "/other"]
        ));
        assert!(!supported(
            "load(1, 42) returns 42",
            &[&a.replace("as map_value", "as x"), &b],
            &roots
        ));
        assert!(!supported(
            "load(1, 42) returns 42",
            &[&a, &b.replace("return a", "return b")],
            &roots
        ));
        assert!(!supported(
            "load(1, 42) returns 42",
            &[&a, &b.replace("return a", "return a + 1")],
            &roots
        ));
    }

    #[test]
    fn selects_concrete_branches_across_calls() {
        let a = receipt(
            "app.py",
            "run",
            "def run(x):\n    from lib import adjust\n    return adjust(x + 1)",
        );
        let b = receipt("lib.py", "adjust", "def adjust(n):\n    if n < 0:\n        return -n\n    elif n == 0:\n        y = 7\n    else:\n        y = (n - 1) * 2\n    return y if y > 0 else 9");
        for claim in [
            "run(-3) returns 2",
            "run(-1) returns 7",
            "run(0) returns 9",
            "run(4) returns 8",
        ] {
            assert!(supported(claim, &[&a, &b], &["/repo", "/repo"]), "{claim}");
        }
        assert!(!supported(
            "run(4) returns 7",
            &[&a, &b],
            &["/repo", "/repo"]
        ));
    }

    #[test]
    fn refuses_unsupported_or_ambiguous_conditions() {
        for condition in [
            "missing",
            "x / 0",
            "x + 9223372036854775807",
            "x < 'x'",
            "x == 1 == 2",
        ] {
            let a = receipt(
                "app.py",
                "run",
                &format!("def run(x):\n    if {condition}:\n        return 1\n    return 2"),
            );
            for claim in ["run(1) returns 1", "run(1) returns 2"] {
                assert!(!supported(claim, &[&a], &[]), "{condition}");
            }
        }
    }
}
