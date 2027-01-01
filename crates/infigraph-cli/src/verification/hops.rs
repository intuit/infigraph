//! Prove direct return chains from complete source snippets in the same module.
use super::ast::{snippets, Snippet};

pub(super) fn supported(answer: &str, evidence: &[&str]) -> bool {
    if answer.len() > 1024 || !answer.contains(" returns ") {
        return false;
    }
    let answer = answer.trim().trim_end_matches('.').replace('`', "");
    let Some((route, value)) = answer.split_once(" returns ") else {
        return false;
    };
    let route = route.strip_suffix(", which").unwrap_or(route);
    let names = route.replace(", which calls ", " calls ");
    let mut claims = names
        .split(" calls ")
        .map(|s| s.strip_suffix("()").unwrap_or(s));
    let Some(mut name) = claims.next() else {
        return false;
    };
    let mut expected = claims.next();
    let explicit = expected.is_some();
    let entries: Vec<_> = evidence.iter().flat_map(|text| snippets(text)).collect();
    // A malformed duplicate must not silently disappear during parsing.
    if entries.len()
        != evidence
            .iter()
            .map(|s| s.matches("\n#### ").count())
            .sum::<usize>()
    {
        return false;
    }
    let mut file = None;
    for depth in 0..entries.len().min(8) {
        let mut matches = entries.iter().filter(|s| s.name == name);
        let Some(entry) = matches.next() else {
            return false;
        };
        if matches.next().is_some() || file.is_some_and(|f| f != entry.path) {
            return false;
        }
        file = Some(entry.path);
        let Some(expr) = returned(entry) else {
            return false;
        };
        if let Some(target) = expr.strip_suffix("()") {
            if !target.chars().all(|c| c.is_alphanumeric() || c == '_')
                || (explicit && expected != Some(target))
            {
                return false;
            }
            expected = claims.next();
            name = target;
        } else {
            return depth > 0
                && expected.is_none()
                && super::literal_return(&format!("returns {value}"), expr);
        }
    }
    false
}

fn returned<'a>(s: &Snippet<'a>) -> Option<&'a str> {
    let root = s.tree.root_node();
    if root.has_error() || root.named_child_count() != 1 {
        return None;
    }
    let f = root.named_child(0)?;
    let text = |n: tree_sitter::Node<'_>| s.source.get(n.byte_range());
    if !matches!(
        f.kind(),
        "function_definition" | "function_declaration" | "function_item"
    ) || text(f.child_by_field_name("name")?)? != s.name
        || text(f.child_by_field_name("parameters")?)? != "()"
        || !matches!(f.child(0)?.kind(), "def" | "function" | "func" | "fn")
    {
        return None;
    }
    let mut body = f.child_by_field_name("body")?;
    if body.named_child_count() != 1 {
        return None;
    }
    if body.named_child(0)?.kind() == "statement_list" {
        body = body.named_child(0)?;
    }
    let statement = body.named_child(0)?;
    if body.named_child_count() != 1
        || statement.named_child_count() != 1
        || !matches!(
            statement.kind(),
            "return_statement" | "expression_statement"
        )
    {
        return None;
    }
    let mut expr = statement.named_child(0)?;
    if statement.kind() == "expression_statement" {
        if expr.kind() != "return_expression" || expr.named_child_count() != 1 {
            return None;
        }
        expr = expr.named_child(0)?;
    }
    if expr.kind() == "expression_list" && expr.named_child_count() == 1 {
        expr = expr.named_child(0)?;
    }
    matches!(
        expr.kind(),
        "call_expression"
            | "call"
            | "integer"
            | "integer_literal"
            | "int_literal"
            | "number"
            | "true"
            | "false"
            | "none"
            | "null"
            | "string"
            | "interpreted_string_literal"
            | "list"
            | "dictionary"
    )
    .then(|| text(expr))?
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snippet(name: &str, ret: &str) -> String {
        format!("## Memory Context: \"load\"\n\n### Code (1 results)\n\n#### lib.py::{name} (score: 1.000)\nKind: Function | Lines: 1-2\n```\ndef {name}():\n    return {ret}\n```")
    }

    #[test]
    fn checks_every_return_edge() {
        let a = snippet("load", "read()");
        let b = snippet("read", "leaf()");
        let c = snippet("leaf", "42");
        let chain = [&*a, &*b, &*c];
        assert!(supported("load returns 42", &chain));
        assert!(supported(
            "load calls read, which calls leaf, which returns 42.",
            &chain
        ));
        assert!(!supported("load calls leaf, which returns 42", &chain));
        assert!(!supported("load returns 41", &chain));
        assert!(!supported("load returns 42", &[&a, &c]));
        assert!(!supported(
            "load returns 42",
            &[&a, &b, &c, &snippet("leaf", "41")]
        ));
        assert!(!supported(
            "load returns 42",
            &[&a, &b, &snippet("leaf", "load()")]
        ));
        assert!(!supported(
            "load returns 42",
            &[&a, &b, &c.replace("lib.py", "other.py")]
        ));
    }
}
