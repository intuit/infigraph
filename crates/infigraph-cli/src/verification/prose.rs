//! Bounded prose checks. A replacement must preserve the subject, predicate and units.
use super::{assess, ast, canonical};

fn scalar(s: &str) -> bool {
    matches!(s, "true" | "false" | "True" | "False" | "None" | "null")
        || s.parse::<i64>().is_ok_and(|v| v.to_string() == s)
}

fn code_value(claim: &str, evidence: &[&str]) -> Option<String> {
    let clean = claim.replace('`', "");
    let statement = clean.strip_prefix("The ").unwrap_or(&clean);
    let (name, parameter, expected) =
        if let Some((subject, expected)) = statement.split_once(" returns ") {
            let name = subject
                .strip_prefix("function ")
                .or_else(|| subject.strip_suffix(" function"))
                .unwrap_or(subject);
            (
                name,
                None,
                expected.strip_prefix("the value ").unwrap_or(expected),
            )
        } else {
            let rest = statement
                .strip_prefix("default value for ")
                .or_else(|| statement.strip_prefix("default value of "))?;
            let (p, tail) = rest.split_once(" in ")?;
            let (f, v) = tail.split_once(" is ")?;
            (f, Some(p), v)
        };
    if !scalar(expected)
        || !name.chars().all(|c| c.is_alphanumeric() || c == '_')
        || name.is_empty()
    {
        return None;
    }
    let header = format!("::{name} (score: ");
    if evidence
        .iter()
        .map(|s| s.matches(&header).count())
        .sum::<usize>()
        != 1
    {
        return None;
    }
    let receipt = *evidence.iter().find(|e| e.contains(&header))?;
    if receipt.contains("\nExcerpt L") {
        return None;
    }
    let entry = ast::snippets(receipt)
        .into_iter()
        .find(|s| s.name == name)?;
    let f = entry.tree.root_node().named_child(0)?;
    let text = |n: tree_sitter::Node| &entry.source[n.byte_range()];
    let actual = if let Some(p) = parameter {
        if !entry.path.ends_with(".py")
            || f.kind() != "function_definition"
            || text(f.child_by_field_name("name")?) != name
        {
            return None;
        }
        let args = f.child_by_field_name("parameters")?;
        let mut cursor = args.walk();
        let mut matching = args.named_children(&mut cursor).filter(|a| {
            matches!(a.kind(), "default_parameter" | "typed_default_parameter")
                && a.child_by_field_name("name").map(text) == Some(p)
        });
        let value = text(matching.next()?.child_by_field_name("value")?);
        if matching.next().is_some() {
            return None;
        }
        value
    } else {
        let mut body = f.child_by_field_name("body")?;
        while body.named_child_count() == 1 {
            body = body.named_child(0)?;
        }
        let value = text(body);
        if !scalar(value) || !ast::supported(&format!("{name} returns {value}"), receipt) {
            return None;
        }
        value
    };
    if !scalar(actual) {
        return None;
    }
    let at = claim.rfind(expected)?;
    Some(format!(
        "{}{}{}",
        &claim[..at],
        actual,
        &claim[at + expected.len()..]
    ))
}

// Restrict document edits to a single value slot, never a changed identifier.
fn quantity(claim: &str, evidence: &[&str]) -> Option<String> {
    if evidence.iter().any(|s| {
        s.contains(
            "
### Code (",
        ) || s.contains("```")
    }) {
        return None;
    }
    let digit = |c: char| c.is_ascii_digit();
    let pos = claim.find(digit)?;
    let end = pos
        + claim[pos..]
            .find(|c| !digit(c))
            .unwrap_or(claim.len() - pos);
    if !claim[..pos].ends_with(' ')
        || !(claim[end..].is_empty() || claim[end..].starts_with(' '))
        || claim[end..].contains(digit)
    {
        return None;
    }
    let key = canonical(&format!("{}#{}", &claim[..pos], &claim[end..]));
    let (before, after) = key.split_once('#')?;
    if ![
        " has a default value of ",
        " is ",
        " expires after ",
        " must be ",
        " allows ",
    ]
    .iter()
    .any(|s| before.ends_with(s))
    {
        return None;
    }
    let mut value = None;
    for fact in evidence
        .iter()
        .flat_map(|s| s.lines())
        .flat_map(|line| line.split(". "))
    {
        let fact = canonical(fact.trim().trim_end_matches('.'));
        let Some(raw) = fact.strip_prefix(before) else {
            continue;
        };
        // Another unit or condition for this subject makes the slot ambiguous.
        let n = raw.strip_suffix(after)?;
        if n.parse::<u64>().is_err() || value.as_ref().is_some_and(|v| v != n) {
            return None;
        }
        value = Some(n.to_owned());
    }
    let corrected = format!("{}{}{}", &claim[..pos], value?, &claim[end..]);
    (assess(&corrected, evidence)?.0).then_some(corrected)
}

pub(super) fn review(answer: &str, evidence: &[&str]) -> Option<String> {
    if answer.len() > 1024 || answer.contains(['\n', ';']) || answer.split(". ").count() > 8 {
        return None;
    }
    let mut output = Vec::new();
    for claim in answer.trim().trim_end_matches('.').split(". ") {
        let result = match assess(claim, evidence) {
            Some((true, _)) => claim.to_owned(),
            Some((false, _)) => quantity(claim, evidence)?,
            None => code_value(claim, evidence)?,
        };
        output.push(result);
    }
    let single_repair = output.len() == 1 && output[0] != answer.trim_end_matches('.');
    let suffix = if !single_repair && answer.ends_with('.') {
        "."
    } else {
        ""
    };
    Some(format!("{}{suffix}", output.join(". ")))
}
