//! Parse the evidence in the receipt, never a potentially newer file on disk.
use tree_sitter::{Node, Parser, Tree};

pub(super) struct Snippet<'a> {
    pub(super) path: &'a str,
    pub(super) name: &'a str,
    pub(super) source: &'a str,
    pub(super) tree: Tree,
}

pub(super) fn snippets(evidence: &str) -> Vec<Snippet<'_>> {
    let Some((heading, entries)) = evidence.split_once("\n\n### Code (") else {
        return vec![];
    };
    if !heading.starts_with("## Memory Context: ")
        || heading.contains('\n')
        || entries.contains("\n### ")
    {
        return vec![];
    }
    let mut parser = Parser::new();
    entries
        .split("\n#### ")
        .skip(1)
        .take(32)
        .filter_map(|entry| {
            let (id, body) = entry.split_once(" (score: ")?;
            let (path, name) = id.rsplit_once("::")?;
            let (_, rest) = body.split_once("\n```\n")?;
            let (source, suffix) = rest.split_once("\n```")?;
            let source = source.trim();
            if suffix.contains("```")
                || source.len() > 32768
                || source.lines().any(|l| l.trim_start().starts_with("..."))
            {
                return None;
            }
            let language = match path.rsplit_once('.')?.1 {
                "py" => tree_sitter_python::LANGUAGE,
                "js" | "mjs" | "cjs" | "ts" => tree_sitter_javascript::LANGUAGE,
                "go" => tree_sitter_go::LANGUAGE,
                "rs" => tree_sitter_rust::LANGUAGE,
                _ => return None,
            };
            parser.set_language(&language.into()).ok()?;
            let tree = parser.parse(source, None)?;
            if tree.root_node().has_error() || tree.root_node().named_child_count() != 1 {
                return None;
            }
            Some(Snippet {
                path,
                name,
                source,
                tree,
            })
        })
        .collect()
}

fn only(node: Node<'_>) -> Option<Node<'_>> {
    (node.named_child_count() == 1)
        .then(|| node.named_child(0))
        .flatten()
}

impl<'a> Snippet<'a> {
    fn text(&self, node: Node<'_>) -> &'a str {
        &self.source[node.byte_range()]
    }

    fn check(&self, claim: &str, qualified: bool) -> Option<bool> {
        let mut function = only(self.tree.root_node())?;
        if function.kind() == "export_statement" {
            function = function.child_by_field_name("declaration")?;
        }
        if !matches!(
            function.kind(),
            "function_definition" | "function_declaration" | "function_item"
        ) || self.text(function.child_by_field_name("name")?) != self.name
            || self.text(function).starts_with("async ")
        {
            return None;
        }
        let body = function.child_by_field_name("body")?;
        if self.path.ends_with(".py") && claim.starts_with("raises ") {
            return self.guarded_raise(body, claim);
        }
        if qualified {
            return None;
        }
        let mut statement = only(body)?;
        if statement.kind() == "statement_list" {
            statement = only(statement)?;
        }
        let mut value = match statement.kind() {
            "return_statement" | "return_expression" => only(statement)?,
            "expression_statement" if only(statement)?.kind() == "return_expression" => {
                only(only(statement)?)?
            }
            _ if self.path.ends_with(".rs") => statement,
            _ => return None,
        };
        if value.kind() == "expression_list" {
            value = only(value)?;
        }
        if !matches!(
            value.kind(),
            "integer"
                | "integer_literal"
                | "int_literal"
                | "number"
                | "boolean_literal"
                | "true"
                | "false"
                | "none"
                | "null"
                | "list"
                | "string"
                | "interpreted_string_literal"
                | "string_literal"
        ) {
            return None;
        }
        Some(super::literal_return(claim, self.text(value)))
    }

    fn guarded_raise(&self, body: Node<'_>, claim: &str) -> Option<bool> {
        // Only straight-line bindings preceding the first guard are valid.
        let mut bindings = std::collections::HashMap::new();
        let mut cursor = body.walk();
        for stmt in body.named_children(&mut cursor) {
            if stmt.kind() == "expression_statement" {
                let assignment = only(stmt)?;
                if assignment.kind() != "assignment" {
                    return None;
                }
                let left = assignment.child_by_field_name("left")?;
                let right = assignment.child_by_field_name("right")?;
                if left.kind() != "identifier"
                    || self.text(left) == "self"
                    || bindings.insert(self.text(left), self.text(right)).is_some()
                {
                    return None;
                }
                continue;
            }
            if stmt.kind() != "if_statement" {
                return None;
            }
            let cond = stmt.child_by_field_name("condition")?;
            if cond.kind() != "comparison_operator" || cond.child_count() != 3 {
                return None;
            }
            let branch = only(stmt.child_by_field_name("consequence")?)?;
            if branch.kind() != "raise_statement" {
                return None;
            }
            let call = only(branch)?;
            if call.kind() != "call" {
                return None;
            }
            let error = call.child_by_field_name("function")?;
            let message = only(call.child_by_field_name("arguments")?)?;
            if error.kind() != "identifier" || message.kind() != "string" {
                return None;
            }
            let msg = self.text(message);
            if !msg.starts_with(['\'', '"']) || msg.contains(['\\', '\n', '{']) {
                return None;
            }
            let (action, guard) = claim.split_once(" if ")?;
            let ty = self.text(error);
            let msg = &msg[1..msg.len() - 1];
            if action != format!("raises a {ty} with the message \"{msg}\"")
                && action != format!("raises {ty}(\"{msg}\")")
            {
                return None;
            }
            if guard == self.text(cond) {
                return Some(true);
            }
            let left = bindings.get(self.text(cond.child(0)?))?;
            let right = bindings.get(self.text(cond.child(2)?))?;
            let arg = left.strip_prefix("self.getsizeof(")?.strip_suffix(')')?;
            if !arg.chars().all(|c| c.is_alphanumeric() || c == '_')
                || bindings.contains_key(arg)
                || self.text(cond.child(1)?) != ">"
                || !matches!(*right, "self.maxsize" | "self.__maxsize")
            {
                return None;
            }
            return Some(
                guard
                    == format!(
                        "the {arg}'s size exceeds the maximum cache size specified by {right}"
                    )
                    || guard == format!("the size of {arg} exceeds {right}"),
            );
        }
        None
    }
}

pub(super) fn supported(answer: &str, evidence: &str) -> bool {
    if answer.len() > 1024 {
        return false;
    }
    let clean = answer.trim().trim_end_matches('.').replace('`', "");
    let Some((subject, rest)) = clean.strip_prefix("The ").unwrap_or(&clean).split_once(' ') else {
        return false;
    };
    let name = subject.rsplit('.').next().unwrap_or(subject);
    let qualified = name != subject;
    if name.is_empty()
        || (qualified
            && !evidence
                .lines()
                .next()
                .is_some_and(|q| q.split_whitespace().any(|w| w == subject)))
    {
        return false;
    }
    let claim = rest
        .strip_prefix("method ")
        .or_else(|| rest.strip_prefix("function "))
        .unwrap_or(rest);
    if evidence.matches(&format!("::{name} (score: ")).count() != 1 {
        return false;
    }
    snippets(evidence)
        .iter()
        .any(|s| s.name == name && s.check(claim, qualified) == Some(true))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn result(file: &str, code: &str) -> String {
        format!("## Memory Context: f\n\n### Code (1 results)\n\n#### {file}::f (score: 1.000)\nKind: Function\n```\n{code}\n```")
    }
    #[test]
    fn literal_must_be_returned_by_named_function() {
        for (file, code) in [
            ("a.py", "def f(item):\n    return 7"),
            ("a.rs", "fn f(x:i32)->i32 { 7 }"),
            ("a.go", "func f(x int) int { return 7 }"),
            ("a.js", "function f(x) {return 7;}"),
        ] {
            let e = result(file, code);
            assert!(supported("f returns 7", &e), "{file}");
            assert!(!supported("f returns 8", &e));
            assert!(!supported("f returns 7", &format!("{e}{e}")));
        }
        for code in [
            "function f() {if (x) return 7;}",
            "function g() {return 7;}",
            "function f() {return 7;",
            "function f() {return 7 + 8;}",
        ] {
            assert!(!supported("f returns 7", &result("a.js", code)));
        }
    }
    #[test]
    fn comparison_and_exception_are_bound_to_same_branch() {
        let code = "def f(x):\n    if x > 4:\n        raise OverflowError('large')";
        let answer = "f raises OverflowError(\"large\") if x > 4";
        assert!(supported(answer, &result("a.py", code)));
        for bad in [
            code.replace('>', "<"),
            code.replace("large", "small"),
            code.replace("raise", "return"),
        ] {
            assert!(!supported(answer, &result("a.py", &bad)));
        }
    }
}
