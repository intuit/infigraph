//! Claude Code Stop hook. Only compare evidence within a single completed turn.
mod ast;
mod bindings;
pub(crate) use bindings::empty_return;
mod flow;
mod hops;
mod lang;
mod prose;

use serde_json::Value;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

// A prose lookup can restate a single labelled row. Require every value in
// field order, with the same subject and lookup key as the question.
fn row_supported(answer: &str, evidence: &str) -> bool {
    let mut lines = evidence.lines();
    let Some(question) = lines
        .next()
        .and_then(|h| h.strip_prefix("## Memory Context: "))
    else {
        return false;
    };
    let document = lines
        .clone()
        .find_map(|s| s.strip_prefix("#### ")?.split_whitespace().next());
    let mut body = lines.filter(|s| !s.is_empty() && !s.starts_with('#'));
    let Some(row) = body.next() else { return false };
    if body.next().is_some() || !row.contains(" | ") {
        return false;
    }
    let clean = |s: &str| s.replace(['"', '`'], "").to_lowercase();
    let question = clean(question);
    let answer = clean(answer.trim_end_matches('.'));
    let mut fields = row.split(" | ").map(|s| s.split_once(": "));
    let (Some(Some((_, key))), Some(Some((label, value)))) = (fields.next(), fields.next()) else {
        return false;
    };
    // Reverse lookups can identify the record by its second column.
    // Bind both the subject and lookup phrase to the question.
    let Some(extra) = fields.clone().collect::<Option<Vec<_>>>() else {
        return false;
    };
    let bare = answer.strip_prefix("the ").unwrap_or(&answer);
    if let [(field, detail)] = extra.as_slice() {
        let suffix =
            format!(" gives the number {key} and {field} {detail} for {value}").to_lowercase();
        if let Some(subject) = bare.strip_suffix(&suffix) {
            return row.starts_with("Value: ")
                && key.parse::<u64>().is_ok()
                && !subject.is_empty()
                && question.contains(&format!(" {subject} "))
                && question.contains(&format!(" for {}?", clean(value)));
        }
    }
    if let Some((subject, lookup)) = bare
        .split_once(" value of ")
        .or_else(|| bare.split_once(" value for "))
    {
        if !row.starts_with("Value: ")
            || subject.is_empty()
            || !question.contains(&format!(" {subject} "))
            || !question.contains(&format!(" {}", clean(value)))
        {
            return false;
        }
        let mut expected = format!("{value} is {key}");
        for (k, v) in extra {
            match k {
                "Description" => expected.push_str(&format!(", with the description {v}")),
                "Specification" => {
                    let Some(doc) = document else { return false };
                    expected.push_str(if expected.contains(", with ") {
                        " as"
                    } else {
                        ","
                    });
                    expected.push_str(&format!(" specified in {v} of {doc}"));
                }
                _ => return false,
            }
        }
        return lookup == clean(&expected);
    }
    let Some((subject, pred)) = answer.split_once(&format!("{} for ", clean(label))) else {
        return false;
    };
    let subject = subject.trim_start_matches("the ").trim();
    if !question.contains(subject) {
        return false;
    }
    let Some((lookup, rest)) = pred.split_once(" is ") else {
        return false;
    };
    let key = clean(key);
    if !question.contains(lookup) || lookup.split_whitespace().last() != Some(key.as_str()) {
        return false;
    }
    let Some(mut tail) = rest.strip_prefix(&clean(value)) else {
        return false;
    };
    for field in fields {
        let Some((k, v)) = field else { return false };
        let Some(next) = tail
            .strip_prefix(" and ")
            .map(|s| s.strip_prefix("the ").unwrap_or(s))
            .and_then(|s| s.strip_prefix(&format!("{} is {}", clean(k), clean(v))))
        else {
            return false;
        };
        tail = next;
    }
    tail.is_empty()
}

// A typed lookup may span several columns but never several rows.
// Bind scope to the question, and all identifiers and values to the source.
fn bound_fact(answer: &str, source: &str) -> Option<bool> {
    let mut lines = source.lines();
    let question = lines.next()?.strip_prefix("## Memory Context: ")?;
    let question = question.trim_matches('"').trim_end_matches('?');
    let answer = answer
        .trim_end_matches('.')
        .strip_prefix("The ")
        .unwrap_or(answer.trim_end_matches('.'));
    let mut documents = lines
        .clone()
        .filter_map(|s| s.strip_prefix("#### ")?.split_whitespace().next());
    let doc = documents.next()?;
    if documents.any(|s| s != doc) {
        return None;
    }
    let mut rows =
        lines.filter(|s| !s.is_empty() && *s != "### Documents" && !s.starts_with("#### "));
    let row = rows.next()?;
    let other = rows.next();
    if rows.next().is_some() {
        return None;
    }
    if row.starts_with("Value: ") {
        let (subject, key, detail) =
            if let Some((subject, tail)) = answer.split_once(" with value ") {
                let (key, value) = tail.split_once(" is ")?;
                let (name, spec) = value.split_once(" and is specified in ")?;
                let kind = subject.split_whitespace().last()?;
                let mut label = format!("{kind} Name");
                label.get_mut(..1)?.make_ascii_uppercase();
                (
                    subject,
                    key,
                    format!(
                        "{label}: {} | Specification: {spec}",
                        name.trim_matches('"')
                    ),
                )
            } else {
                let (subject, tail) = answer.split_once(" name for ")?;
                let (key, value) = tail.split_once(" is ")?;
                let (name, description) = value.split_once(" with the ")?;
                if !subject.ends_with("error") {
                    return None;
                }
                let description = description
                    .strip_prefix("description ")
                    .or_else(|| description.strip_prefix("reason "))?;
                (
                    subject,
                    key,
                    format!(
                        "Code: {} | Description: {}",
                        name.trim_end_matches(',').trim_matches('"'),
                        description.trim_matches('"').trim_end_matches('.')
                    ),
                )
            };
        if subject.is_empty()
            || !question.contains(&format!(" {subject} "))
            || !question.split_whitespace().any(|w| w == key)
        {
            return None;
        }
        let prefix = format!("Value: {key} | ");
        let mut candidates = [Some(row), other]
            .into_iter()
            .flatten()
            .map(|r| r.strip_prefix(&prefix))
            .collect::<Option<Vec<_>>>()?;
        let label = detail.split_once(": ")?.0;
        candidates.retain(|s| s.split_once(": ").is_some_and(|(k, _)| k == label));
        let [candidate] = candidates.as_slice() else {
            return None;
        };
        return Some(
            candidate == &detail
                || candidate.strip_prefix(&detail).is_some_and(|s| {
                    s.strip_prefix(" | Specification: ")
                        .is_some_and(|cite| !cite.contains('|'))
                }),
        );
    }
    if other.is_some() {
        return None;
    }
    if let Some((name, rule)) = row.split_once(": This ") {
        let (kind, rule) = rule.split_once(" MUST ")?;
        if rule != "always be present and MUST NOT appear more than once." {
            return None;
        }
        let (field, rest) = answer.split_once(" is required in ")?;
        let scope = rest.strip_suffix(" and may appear only once")?;
        return Some(
            field == format!("{name} {kind}")
                && question.contains(&format!(" {field} required in {scope} ")),
        );
    }
    if let Some((subject, rest)) = answer.split_once(" according to ") {
        let (subject, flags) = subject.split_once(" is ")?;
        let (label, fields) = row.split_once(" | ")?;
        let (kind, name) = label.split_once(": ")?;
        let (attrs, citation) = fields.rsplit_once(" | ")?;
        let (key, value) = citation.split_once(": ")?;
        let expected = attrs
            .split(" | ")
            .map(|f| f.strip_suffix(": yes").map(str::to_lowercase))
            .collect::<Option<Vec<_>>>()?;
        return Some(
            subject
                .split_whitespace()
                .rev()
                .take(2)
                .eq([kind.to_lowercase().as_str(), name])
                && question.contains(&format!(" {subject} "))
                && flags == expected.join(" and ")
                && rest == format!("{doc} {} {value}", key.to_lowercase()),
        );
    }
    if let Some((subject, bounds)) = answer.split_once(" must be between ") {
        let (name, definition) = row.split_once(" = ")?;
        let (definition, limits) = definition.split_once(", with a minimum length of ")?;
        if definition.split_whitespace().any(|w| {
            matches!(
                w,
                "not" | "unless" | "except" | "if" | "sometimes" | "example"
            )
        }) {
            return None;
        }
        let (low, high) = limits
            .trim_end_matches('.')
            .split_once(" and a maximum length of ")?;
        let (low, unit) = low.split_once(' ')?;
        if !unit.chars().all(char::is_alphabetic) {
            return None;
        }
        let high = high.strip_suffix(&format!(" {unit}"))?;
        let (low, high) = (low.parse::<u64>().ok()?, high.parse::<u64>().ok()?);
        return Some(
            low <= high
                && subject
                    .strip_suffix(&name.replace('_', " "))
                    .is_some_and(|prefix| prefix.is_empty() || prefix.ends_with(' '))
                && question.ends_with(&format!(" {subject}"))
                && bounds == format!("{low} and {high} {unit} in length"),
        );
    }
    None
}

// Normalize only whole predicates. Preserve ordering, identifiers, units,
// qualifiers and negations. Never infer entailment from overlapping words.
fn canonical(statement: &str) -> String {
    let mut s = statement.replace('`', "");
    if let Some(rest) = s.strip_prefix("The ").or_else(|| s.strip_prefix("the ")) {
        s = rest.to_owned();
    }
    for (from, to) in [
        (" is required to ", " must "),
        (" MUST NOT ", " must not "),
        (" MUST ", " must "),
        (" defaults to ", " has a default value of "),
    ] {
        if let Some((subject, tail)) = s.split_once(from) {
            if !subject.is_empty() && !subject.contains(" not ") && !tail.is_empty() {
                return format!("{subject}{to}{tail}");
            }
        }
    }
    if let Some(subject) = s.strip_suffix(" is mandatory") {
        return format!("{subject} is required");
    }
    s
}

// Only accept complete, source-backed statements. The question can qualify a
// method name but never supplies an operator, default or return value.
fn code_supported(answer: &str, evidence: &str) -> bool {
    let Some((question, entries)) = evidence.split_once("\n\n### Code (") else {
        return false;
    };
    if !question.starts_with("## Memory Context: ")
        || entries.contains("\n### Documents")
        || answer.len() > 1024
    {
        return false;
    }
    let answer = answer.trim().trim_end_matches('.').replace('`', "");
    let answer = answer.strip_prefix("The ").unwrap_or(&answer);
    let Some((subject, predicate)) = answer.split_once(' ') else {
        return false;
    };
    let predicate = predicate
        .strip_prefix("method ")
        .or_else(|| predicate.strip_prefix("function "))
        .unwrap_or(predicate);
    let (owner, name) = subject.rsplit_once('.').unwrap_or(("", subject));
    if name.is_empty()
        || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        || (!owner.is_empty()
            && !question
                .split(|c: char| !c.is_alphanumeric() && !matches!(c, '_' | '.'))
                .any(|w| w.trim_matches('.') == subject))
    {
        return false;
    }
    let mut hits = entries.split("\n#### ").skip(1).filter_map(|entry| {
        let (id, body) = entry.split_once(" (score: ")?;
        let (path, method) = id.rsplit_once("::")?;
        (method == name).then_some((path, body))
    });
    let Some((path, entry)) = hits.next() else {
        return false;
    };
    if hits.next().is_some() {
        return false;
    }
    let Some((_, source)) = entry.split_once("\n```\n") else {
        return false;
    };
    let Some((source, _)) = source.split_once("\n```") else {
        return false;
    };
    if source
        .lines()
        .any(|line| line.trim_start().starts_with("..."))
    {
        return false;
    }
    let Some(source) = source.trim().strip_prefix("def ") else {
        if path.ends_with(".go") && !owner.is_empty() {
            return lookup_supported(subject, predicate, path, source);
        }
        return owner.is_empty() && direct_body(path, name, predicate, source);
    };
    if !path.ends_with(".py") || !source.starts_with(&format!("{name}(")) {
        return false;
    }
    let Some((signature, body)) = source.split_once(":\n") else {
        return false;
    };
    let mut body = body.trim();
    if let Some(doc) = body.strip_prefix("\"\"\"") {
        let Some((_, rest)) = doc.split_once("\"\"\"") else {
            return false;
        };
        body = rest.trim();
    }
    if let Some(ret) = body.strip_prefix("return ") {
        return !matches!(ret, "null" | "undefined" | "true" | "false")
            && literal_return(predicate, ret);
    }
    if let Some(raise) = body.strip_prefix("raise ") {
        let Some((ty, arg)) = raise.strip_suffix(')').and_then(|r| r.split_once('(')) else {
            return false;
        };
        if !arg.chars().all(|c| c.is_alphanumeric() || c == '_') || arg.is_empty() || ty.is_empty()
        {
            return false;
        }
        let Some((args, value)) = signature.split_once(&format!("{arg}: int = ")) else {
            return false;
        };
        if !args.ends_with('(') && !args.ends_with(", ") {
            return false;
        }
        let Some((value, _)) = value.split_once(')') else {
            return false;
        };
        if value.parse::<i64>().is_err() || !ty.chars().all(char::is_alphanumeric) {
            return false;
        }
        let parameter = if ty == "Exit" {
            format!("exit {arg}")
        } else {
            format!("{name} {arg}")
        };
        let Some((action, default)) = predicate.split_once(". The default ") else {
            return false;
        };
        let action = action
            .strip_prefix("terminates execution by raising an ")
            .or_else(|| action.strip_prefix("stops execution by raising an "))
            .and_then(|a| a.strip_suffix(&format!(" exception with a specified {parameter}")))
            .or_else(|| action.strip_prefix("raises "));
        let default = if parameter == "exit code" && value == "0" {
            default
                .strip_suffix(", indicating successful execution")
                .unwrap_or(default)
        } else {
            default
        };
        return action == Some(ty) && default == format!("{parameter} is {value}");
    }
    // Match a leading guard with an immediate return. Later statements can
    // only run when that guard is false.
    let mut lines = body.lines();
    let Some(condition) = lines
        .next()
        .and_then(|s| s.strip_prefix("if "))
        .and_then(|s| s.strip_suffix(':'))
    else {
        return false;
    };
    let Some(guard) = condition.strip_prefix("self.is_") else {
        return false;
    };
    let Some(ret) = lines
        .next()
        .and_then(|l| l.strip_prefix(' '))
        .and_then(|l| l.trim_start().strip_prefix("return "))
    else {
        return false;
    };
    if !guard.chars().all(char::is_alphabetic) || guard.is_empty() {
        return false;
    }
    let (claim, explanation) = predicate.split_once(". ").unwrap_or((predicate, ""));
    let claim = claim
        .strip_suffix(", as shown in the code snippet")
        .unwrap_or(claim);
    let Some((result, test)) = claim
        .split_once(" if ")
        .or_else(|| claim.split_once(" when "))
    else {
        return false;
    };
    let object = owner.to_lowercase();
    let state = format!("the {object} is {guard}");
    if matches!(ret, "null" | "undefined" | "true" | "false")
        || !literal_return(result, ret)
        || !(test == condition || (!owner.is_empty() && test == state))
    {
        return false;
    }
    if explanation.is_empty() {
        return true;
    }
    let Some((check, action)) = explanation.split_once(" and returning ") else {
        return false;
    };
    let Some((value, continuation)) = action.split_once(" if true. ") else {
        return false;
    };
    if check.strip_prefix("This behavior is explicitly handled by checking ") != Some(condition)
        || value != ret
    {
        return false;
    }
    let Some(noun) = continuation
        .strip_prefix("The function continues to process ")
        .and_then(|s| s.strip_suffix(&format!(" only when the {object} is not {guard}")))
    else {
        return false;
    };
    !noun.is_empty()
        && noun.chars().all(char::is_alphabetic)
        && lines.any(|line| {
            line.trim_start().starts_with(&format!(
                "for {} in self.{noun}_",
                noun.trim_end_matches('s')
            ))
        })
}

fn literal_return(predicate: &str, ret: &str) -> bool {
    let Some(value) = predicate.strip_prefix("returns ") else {
        return false;
    };
    match ret {
        "[]" => matches!(value, "[]" | "an empty list" | "the empty list"),
        "{}" => matches!(value, "{}" | "an empty dictionary"),
        "\"\"" | "''" => matches!(
            value,
            "\"\"" | "''" | "an empty string" | "the empty string"
        ),
        "True" | "False" | "None" | "true" | "false" | "null" | "undefined" => value == ret,
        _ => ret.parse::<i64>().is_ok() && value == ret,
    }
}

// For brace languages, recognize only a single unconditional statement.
// Unparsed expressions, nested blocks and comments are not evidence.
fn direct_body(path: &str, name: &str, predicate: &str, source: &str) -> bool {
    let Some((header, body)) = source
        .trim()
        .strip_suffix('}')
        .and_then(|s| s.split_once('{'))
    else {
        return false;
    };
    let header = header.trim();
    let body = body.trim();
    let Some((signature, ty)) = header.split_once("()") else {
        return false;
    };
    let signature = signature
        .strip_prefix("export ")
        .or_else(|| signature.strip_prefix("pub "))
        .unwrap_or(signature);
    let language = path.rsplit_once('.').map(|p| p.1);
    let valid = match language {
        Some("js" | "ts" | "mjs") => {
            signature.strip_prefix("function ").unwrap_or(signature) == name && ty.is_empty()
        }
        Some("go") => signature.strip_prefix("func ") == Some(name) && !ty.is_empty(),
        Some("rs") => {
            signature.strip_prefix("fn ") == Some(name) && ty.trim_start().starts_with("-> ")
        }
        _ => false,
    };
    if !valid || ty.contains(['/', '#', '\n']) {
        return false;
    }
    // Rust tail expressions return a value only without a semicolon.
    let statement = body.strip_suffix(';').unwrap_or(body);
    if let Some(ret) = statement
        .strip_prefix("return ")
        .or_else(|| (language == Some("rs")).then_some(body))
    {
        if matches!(ret, "True" | "False" | "None")
            || (matches!(language, Some("go" | "rs"))
                && matches!(ret, "null" | "undefined" | "[]" | "{}" | "''"))
        {
            return false;
        }
        return literal_return(predicate, ret);
    }
    if !matches!(language, Some("js" | "ts" | "mjs")) {
        return false;
    }
    let Some((field, value)) = statement
        .strip_prefix("this.")
        .and_then(|s| s.split_once(" = "))
    else {
        return false;
    };
    let field = field.trim_start_matches('#');
    !field.is_empty()
        && field.chars().all(|c| c.is_alphanumeric() || c == '_')
        && (matches!(value, "undefined" | "null" | "false" | "true")
            || value.parse::<i64>().is_ok())
        && predicate == format!("sets {field} to {value}")
}

fn lookup_supported(subject: &str, predicate: &str, path: &str, source: &str) -> bool {
    let Some((ty, name)) = subject.split_once('.') else {
        return false;
    };
    let Some((receiver, rest)) = source
        .strip_prefix("func (")
        .and_then(|s| s.split_once(' '))
    else {
        return false;
    };
    let Some((arg, body)) = rest
        .strip_prefix(&format!("{ty}) {name}("))
        .and_then(|s| s.split_once(" string) string {"))
    else {
        return false;
    };
    let words = body.split_whitespace().collect::<Vec<_>>().join(" ");
    let Some((index, _)) = words.strip_prefix("for ").and_then(|s| s.split_once(' ')) else {
        return false;
    };
    let target = format!("{receiver}[{index}]");
    if words!=format!("for {index} := range {receiver} {{ if {target}.Key == {arg} {{ return {target}.Value }} }} return \"\" }}"){return false}
    let (claim, explanation) = predicate.split_once(". ").unwrap_or((predicate, ""));
    let Some(result) = claim.strip_suffix(" when the parameter is missing") else {
        return false;
    };
    if !literal_return(result, "\"\"") {
        return false;
    }
    if explanation.is_empty() {
        return true;
    }
    let Some((location, behavior)) =
        explanation.split_once(", where it iterates through the parameters and ")
    else {
        return false;
    };
    location.strip_prefix("This is evident from the implementation in ")
        == Some(format!("{path}::{name}").as_str())
        && behavior.strip_suffix(" if no matching parameter is found") == Some(result)
}

// Return the outcome and bitmask of receipts that cover the entire answer.
// Complementary evidence can verify a turn but cannot teach a single route.
fn assess(answer: &str, evidence: &[&str]) -> Option<(bool, u8)> {
    fn claims(text: &str) -> impl Iterator<Item = &str> {
        text.lines()
            .filter(|line| !line.trim().is_empty())
            .flat_map(|line| line.split(". "))
            .map(|s| s.trim().trim_end_matches('.').trim_matches('`'))
    }
    fn shape(s: &str) -> String {
        let mut last_digit = false;
        let mut out = String::new();
        for c in s.chars() {
            if c.is_ascii_digit() {
                if !last_digit {
                    out.push('#');
                }
            } else {
                out.push(c);
            }
            last_digit = c.is_ascii_digit();
        }
        out
    }

    if !(1..=8).contains(&evidence.len()) {
        return None;
    }
    let count = claims(answer).count();
    if !(1..=8).contains(&count) {
        return None;
    }
    if let [source] = evidence {
        if ast::supported(answer, source)
            || code_supported(answer, source)
            || (count == 1 && bound_fact(answer.trim(), source) == Some(true))
        {
            return Some((true, 1));
        }
    }
    if hops::supported(answer, evidence) {
        // Only a receipt containing the whole chain can teach a route.
        let mut complete = 0;
        for (i, source) in evidence.iter().enumerate() {
            if evidence.len() == 1 || hops::supported(answer, &[*source]) {
                complete |= 1 << i;
            }
        }
        return Some((true, complete));
    }
    let mut verified = true;
    let mut complete = u8::MAX;
    for claim in claims(answer) {
        if claim.len() < 12 || claim.split_whitespace().count() < 3 {
            return None;
        }
        let mut sources = 0u8;
        let claim = canonical(claim);
        let template = shape(&claim);
        let positive = claim.replace(" not ", " ");
        let mut result = None;
        for (i, source) in evidence.iter().enumerate() {
            if row_supported(&claim, source) {
                // A single-row lookup is ambiguous when other tools return
                // competing rows. Don't silently prefer the matching one.
                if result == Some(false)
                    || evidence.iter().enumerate().any(|(j, other)| {
                        i != j && other.contains(" | ") && !row_supported(&claim, other)
                    })
                {
                    return None;
                }
                result = Some(true);
                sources |= 1 << i;
            }
            for line in source.lines().map(str::trim) {
                if line.starts_with(['#', '`']) || line.starts_with("Kind:") {
                    continue;
                }
                for fact in claims(line) {
                    let fact = canonical(fact);
                    if fact != claim && fact.replace(" not ", " ") == positive {
                        return None;
                    }
                    if fact == claim || (template != claim && shape(&fact) == template) {
                        sources |= 1 << i;
                        if result.is_some_and(|prev| prev != (fact == claim)) {
                            return None;
                        }
                        result = Some(fact == claim);
                    }
                }
            }
        }
        complete &= sources;
        verified &= result?;
    }
    Some((verified, complete))
}

fn indexed_edge(answer: &str, evidence: &[&str], roots: &[&str]) -> bool {
    if answer.len() > 1024 || roots.len() != 2 || evidence.len() != 2 {
        return false;
    }
    let clean = answer.trim().trim_end_matches('.').replace('`', "");
    let Some((caller, callee)) = clean.split_once(" calls ") else {
        return false;
    };
    let mut entries = Vec::new();
    for (i, source) in evidence.iter().enumerate() {
        for entry in ast::snippets(source) {
            let Some(module) = entry.path.strip_suffix(".py") else {
                continue;
            };
            let module = module
                .strip_prefix("src/")
                .unwrap_or(module)
                .replace('/', ".");
            entries.push((format!("{module}.{}", entry.name), i, entry));
        }
    }
    let mut from = entries.iter().filter(|(id, _, _)| id == caller);
    let mut to = entries.iter().filter(|(id, _, _)| id == callee);
    let (Some((_, i, a)), Some((_, j, b))) = (from.next(), to.next()) else {
        return false;
    };
    if i == j || from.next().is_some() || to.next().is_some() {
        return false;
    }
    let Some(f) = a.tree.root_node().named_child(0) else {
        return false;
    };
    if f.kind() != "function_definition" {
        return false;
    }
    let Some(body) = f.child_by_field_name("body") else {
        return false;
    };
    let mut stack = vec![body];
    let mut candidates = Vec::new();
    while let Some(node) = stack.pop() {
        if matches!(
            node.kind(),
            "function_definition" | "class_definition" | "lambda"
        ) {
            continue;
        }
        if node.kind() == "call" {
            if let Some(target) = node.child_by_field_name("function") {
                let alias = &a.source[target.byte_range()];
                if alias.rsplit('.').next() == Some(b.name) || !alias.contains('.') {
                    candidates.push(alias);
                }
            }
        }
        let mut cursor = node.walk();
        stack.extend(node.named_children(&mut cursor));
    }
    // Bound graph opens and try exact symbol names before possible aliases.
    candidates.sort_unstable_by_key(|s| (s.rsplit('.').next() != Some(b.name), *s));
    candidates.dedup();
    candidates
        .into_iter()
        .take(8)
        .any(|alias| bindings::indexed_call(a, alias, b, roots[*i], roots[*j]))
}

fn propagated(answer: &str, evidence: &[&str], roots: &[&str]) -> bool {
    flow::supported(answer, evidence, roots) || lang::supported(answer, evidence, roots)
}

pub(crate) fn review_prose(answer: &str, evidence: &[&str], roots: &[&str]) -> Option<String> {
    if roots.windows(2).any(|pair| pair[0] != pair[1]) {
        return None;
    }
    prose::review(answer, evidence)
}

pub(crate) fn assess_scoped(answer: &str, evidence: &[&str], roots: &[&str]) -> Option<(bool, u8)> {
    if !(1..=8).contains(&evidence.len()) || (!roots.is_empty() && roots.len() != evidence.len()) {
        return None;
    }
    let mixed = roots.windows(2).any(|pair| pair[0] != pair[1]);
    if !mixed {
        if let Some(result) = assess(answer, evidence) {
            return Some(result);
        }
    }
    if indexed_edge(answer, evidence, roots) {
        return Some((true, 0));
    }
    if !propagated(answer, evidence, roots) {
        return None;
    }
    let mut credit = 0;
    if !mixed {
        for (i, source) in evidence.iter().enumerate() {
            let scope = if roots.is_empty() {
                roots
            } else {
                &roots[i..=i]
            };
            if evidence.len() == 1 || propagated(answer, &[*source], scope) {
                credit |= 1 << i;
            }
        }
    }
    Some((true, credit))
}

#[cfg(test)]
fn verdict(answer: &str, evidence: &str) -> Option<bool> {
    assess(answer, &[evidence]).map(|r| r.0)
}

fn text(value: &Value) -> Option<&str> {
    if let Some(s) = value.as_str() {
        return Some(s);
    }
    match value.as_array()?.as_slice() {
        [item] if item["type"] == "text" => item["text"].as_str(),
        _ => None,
    }
}

struct Outcome {
    combined: bool,
    query: String,
    tool: String,
    evidence: String,
    verified: bool,
}

fn verify(event: &Value, transcript: &str) -> Option<Outcome> {
    if event["hook_event_name"] != "Stop" {
        return None;
    }
    let session = event["session_id"].as_str()?;
    let answer = event["last_assistant_message"].as_str()?.trim();
    let cwd = Path::new(event["cwd"].as_str()?).canonicalize().ok()?;
    let mut pending = std::collections::HashMap::new();
    let mut seen = std::collections::HashSet::new();
    let mut roots = Vec::<String>::new();
    let mut outcomes: Vec<Outcome> = Vec::new();
    let mut final_seen = false;
    for line in transcript.lines().rev() {
        let entry: Value = serde_json::from_str(line).ok()?;
        if !matches!(entry["type"].as_str(), Some("user" | "assistant")) {
            continue;
        }
        if entry["sessionId"] != session || entry["isSidechain"] == true {
            return None;
        }
        let content = &entry["message"]["content"];
        if entry["type"] == "user" && text(content).is_some() {
            if !pending.is_empty() {
                return None;
            }
            let sources = outcomes
                .iter()
                .map(|o| o.evidence.as_str())
                .collect::<Vec<_>>();
            let paths: Vec<_> = roots.iter().map(String::as_str).collect();
            let local = paths.iter().position(|root| Path::new(root) == cwd)?;
            let (verified, complete) = assess_scoped(answer, &sources, &paths)?;
            let index = if complete == 0 {
                local
            } else {
                complete.trailing_zeros() as usize
            };
            let mut outcome = outcomes.swap_remove(index);
            outcome.combined = complete == 0;
            outcome.verified = verified;
            return Some(outcome);
        }
        for block in content.as_array()?.iter().rev() {
            match block["type"].as_str()? {
                "text" if entry["type"] == "assistant" && !final_seen => {
                    if block["text"].as_str()?.trim() != answer {
                        return None;
                    }
                    final_seen = true;
                }
                "tool_result"
                    if entry["type"] == "user"
                        && final_seen
                        && seen.len() < 8
                        && block["is_error"] != true =>
                {
                    let id = block["tool_use_id"].as_str()?;
                    if id.is_empty() || !seen.insert(id.to_owned()) {
                        return None;
                    }
                    pending.insert(id.to_owned(), text(&block["content"])?.to_owned());
                }
                "tool_use" if entry["type"] == "assistant" => {
                    let evidence = pending.remove(block["id"].as_str()?)?;
                    let input = &block["input"];
                    let tool = block["name"].as_str()?.strip_prefix("mcp__infigraph__")?;
                    if !matches!(tool, "search" | "memory_context") {
                        return None;
                    }
                    let path = Path::new(input["path"].as_str()?).canonicalize().ok()?;
                    roots.push(path.to_str()?.to_owned());
                    outcomes.push(Outcome {
                        combined: false,
                        verified: false,
                        query: input["query"].as_str()?.to_owned(),
                        tool: tool.to_owned(),
                        evidence,
                    });
                }
                "thinking" | "redacted_thinking" | "text" if entry["type"] == "assistant" => {}
                _ => return None,
            }
        }
    }
    None
}

// No transcript or answer is persisted. Stop hooks must not block completion.
pub(crate) fn on_stop() -> Option<()> {
    let event: Value = serde_json::from_reader(std::io::stdin().take(128 * 1024)).ok()?;
    let mut file = std::fs::File::open(event["transcript_path"].as_str()?).ok()?;
    let len = file.metadata().ok()?.len();
    const LIMIT: u64 = 1 << 20;
    file.seek(SeekFrom::Start(len.saturating_sub(LIMIT))).ok()?;
    let mut tail = Vec::new();
    file.take(LIMIT).read_to_end(&mut tail).ok()?;
    let o = verify(&event, &String::from_utf8_lossy(&tail))?;
    // No individual route receives credit for a proof requiring several tools.
    if o.combined {
        return Some(());
    }
    infigraph_mcp::record_verified_outcome(
        event["cwd"].as_str()?,
        &o.query,
        &o.tool,
        o.verified,
        &o.evidence,
    );
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn cross_project_proof_requires_local_dependency_and_cannot_train_one_route() {
        let d = tempfile::tempdir().unwrap();
        let app = d.path().join("app");
        let lib = d.path().join("vendor");
        for p in [&app, &lib] {
            std::fs::create_dir(p).unwrap();
        }
        let answer = "load returns 3";
        let event = json!({"hook_event_name":"Stop","session_id":"s","cwd":app,"last_assistant_message":answer});
        let item = |role, content: Value| {
            json!({"sessionId":"s","type":role,"message":{"content":content}}).to_string()
        };
        let call = |name, root: &Path| json!({"type":"tool_use","name":"mcp__infigraph__search","id":name,"input":{"path":root,"query":name}});
        let result = |name: &str, file: &str, code: &str| json!({"type":"tool_result","tool_use_id":name,"content":format!("## Memory Context: load\n\n### Code (1 results)\n\n#### {file}::{name} (score: 1.000)\nKind: Function | Lines: 1-3\n```\n{code}\n```")});
        let log = [
            item("user",json!("What does load return?")),
            item("assistant",json!([call("load",&app),call("transform",&lib)])),
            item("user",json!([result("transform","lib.py","def transform(value):\n    return value"),result("load","main.py","def load():\n    from lib import transform as mapped\n    return mapped(3)")])),
            item("assistant",json!([{"type":"text","text":answer}]))
        ].join("\n");
        assert!(verify(&event, &log).is_none());
        std::fs::write(app.join("requirements.txt"), "-e ../vendor\n").unwrap();
        let result = verify(&event, &log).unwrap();
        assert!(result.verified && result.combined);
        assert!(verify(&event, &log.replace("mapped(3)", "mapped(4)")).is_none());
    }

    #[test]
    fn partial_receipts_cannot_teach_a_chain() {
        let snippet = |name: &str, ret: &str| {
            format!("## Memory Context: load\n\n### Code (1 results)\n\n#### lib.py::{name} (score: 1.000)\nKind: Function | Lines: 1-2\n```\ndef {name}():\n    return {ret}\n```")
        };
        let a = snippet("load", "read()");
        let b = snippet("read", "42");
        assert_eq!(assess("load returns 42", &[&a, &b]), Some((true, 0)));
        assert_eq!(assess("load returns 42", &[&a]), None);
        let joined = format!("{a}\n\n#### {}", b.split_once("#### ").unwrap().1);
        assert_eq!(assess("load returns 42", &[&joined]), Some((true, 1)));
    }

    #[test]
    fn rejects_discarded_values_and_nonliteral_identifiers() {
        for (file, source, claim) in [
            ("a.rs", "fn ready() -> () { 42; }", "42"),
            ("a.go", "func ready() int { return null }", "null"),
            (
                "a.py",
                "def ready(self):\n    if self.is_disabled:\n        return null",
                "null when self.is_disabled",
            ),
        ] {
            let evidence = format!("## Memory Context: ready\n\n### Code (1 results)\n\n#### {file}::ready (score: 1.000)\nKind: Function\n```\n{source}\n```");
            assert_eq!(
                verdict(&format!("ready returns {claim}"), &evidence),
                None,
                "{file}"
            );
        }
    }

    #[test]
    fn verifies_only_supported_literal_code_statements() {
        for (file, source, answer) in [
            (
                "flags.py",
                "def ready():\n    return True",
                "ready returns True",
            ),
            (
                "flags.js",
                "export function ready() { return true; }",
                "ready returns true",
            ),
            (
                "flags.ts",
                "ready() { this.#active = false; }",
                "ready sets active to false",
            ),
            (
                "flags.rs",
                "pub fn ready() -> i32 { 42 }",
                "ready returns 42",
            ),
            (
                "flags.go",
                "func ready() string { return \"\" }",
                "ready returns an empty string",
            ),
        ] {
            let evidence = format!("## Memory Context: \"How does ready work?\"\n\n### Code (1 results)\n\n#### {file}::ready (score: 1.000)\nKind: Function\n```\n{source}\n```");
            assert_eq!(verdict(answer, &evidence), Some(true), "{file}");
            for bad in [
                answer.replace("ready", "other"),
                format!("{answer}. It also resets all caches."),
                answer
                    .replace("returns", "never returns")
                    .replace("sets", "never sets"),
            ] {
                assert_eq!(verdict(&bad, &evidence), None);
            }
            assert_eq!(
                verdict(answer, &evidence.replace(source, "// return true;")),
                None
            );
        }
    }

    #[test]
    fn conditional_code_requires_matching_guard_and_value() {
        let evidence="## Memory Context: \"How does Channel.dispatch work?\"\n\n### Code (1 results)\n\n#### events.py::dispatch (score: 0.95)\nKind: Method\n```\ndef dispatch(self):\n    if self.is_closed:\n        return []\n    return self.events\n```";
        let answer = "Channel.dispatch returns an empty list when the channel is closed.";
        assert_eq!(verdict(answer, evidence), Some(true));
        for bad in [
            evidence.replace("if self", "if not self"),
            evidence.replace("[]", "[1]"),
            evidence.replace("closed", "open"),
            evidence.replace("\n```", ""),
        ] {
            assert_eq!(verdict(answer, &bad), None);
        }
    }

    #[test]
    fn binds_scoped_values_and_conflicting_rows() {
        let source = "## Memory Context: Which queue error name and reason correspond to 7?\n#### manual\nValue: 7 | Code: FULL | Description: Queue full | Specification: A\n#### manual\nValue: 7 | Parameter Name: capacity | Specification: B";
        let answer = "The queue error name for 7 is FULL with the reason \"Queue full.\"";
        assert_eq!(verdict(answer, source), Some(true));
        for wrong in [
            answer.replace("7", "8"),
            answer.replace("FULL", "capacity"),
            answer.replace("FULL", "full"),
            answer.replace("full.", "empty."),
            answer.replace("is FULL", "is not FULL"),
        ] {
            assert_eq!(verdict(&wrong, source), None);
        }
        assert_eq!(
            verdict(
                answer,
                &source.replace("Parameter Name: capacity", "Code: MISSING")
            ),
            None
        );
        assert_eq!(assess(answer, &[source, "Conflicting source."]), None);
        let lookup = "## Memory Context: Which queue parameter is assigned 7?\n#### manual\nValue: 7 | Parameter Name: capacity | Specification: B";
        let answer = "The queue parameter with value 7 is capacity and is specified in B.";
        assert_eq!(verdict(answer, lookup), Some(true));
        assert_eq!(verdict(answer, &lookup.replace("B", "A")), None);
    }

    #[test]
    fn requires_exact_flags_and_bounds() {
        let flags = "## Memory Context: Is the queue PUSH action allowed and logged?\n#### manual\nAction: PUSH | Allowed: yes | Logged: yes | Part: 4";
        let answer = "The queue PUSH action is allowed and logged according to manual part 4.";
        assert_eq!(verdict(answer, flags), Some(true));
        assert_eq!(
            verdict(answer, &flags.replace("Allowed: yes", "Allowed: no")),
            None
        );
        let bounds = "## Memory Context: What limits apply to a queue item key?\n#### manual\nitem_key = string, with a minimum length of 2 bytes and a maximum length of 50 bytes.";
        let answer = "The queue item key must be between 2 and 50 bytes in length.";
        assert_eq!(verdict(answer, bounds), Some(true));
        for wrong in [
            answer.replace("50", "5"),
            answer.replace("key", "body"),
            answer.replace("bytes", "bits"),
            answer.replace("must", "must not"),
        ] {
            assert_eq!(verdict(&wrong, bounds), None);
        }
        assert_eq!(
            verdict(answer, &bounds.replace("string,", "string if enabled,")),
            None
        );
    }

    #[test]
    fn preserves_cardinality() {
        let source="## Memory Context: Is the Name field required in manifest and how often may it appear?\n#### manual\nName: This field MUST always be present and MUST NOT appear more than once.";
        let answer = "The Name field is required in manifest and may appear only once.";
        assert_eq!(verdict(answer, source), Some(true));
        assert_eq!(verdict(answer, &source.replace("NOT ", "")), None);
        assert_eq!(
            verdict(answer, &source.replace("MUST always", "SHOULD always")),
            None
        );
    }

    #[test]
    fn conflicting_tools_cannot_confirm_each_other() {
        let fact = "The client must present a certificate.";
        let denial = "The client MUST NOT present a certificate.";
        assert_eq!(assess(fact, &[fact, denial]), None);
        assert_eq!(assess(denial, &[fact, denial]), None);
        let row = "## Memory Context: Give the plan title for tier 7.\nTier: 7 | Title: Trial";
        let answer = "The plan title for tier 7 is Trial.";
        assert_eq!(assess(answer, &[row, &row.replace("Trial", "Pro")]), None);
    }

    #[test]
    fn checks_semantic_claims_and_provenance() {
        let a = "The client is required to send a token.";
        let b = "The port defaults to 80.";
        let both = format!("{a} {b}");
        let sources = [
            "client MUST send a token.",
            "port has a default value of 80.",
        ];
        assert_eq!(assess(&both, &sources), Some((true, 0)));
        assert_eq!(assess(&both, &[sources[0], &both]), Some((true, 2)));
        assert_eq!(
            assess(
                &both,
                &[sources[0], "port has a default value of 8.", &both]
            ),
            None
        );
        assert_eq!(assess(&a.replace("send", "not send"), &sources), None);
        assert_eq!(assess(&a.replace("client", "server"), &sources), None);
        assert_eq!(
            assess(&a.replace("token", "token unless disabled"), &sources),
            None
        );
        assert_eq!(assess(&both, &[sources[0]; 9]), None);
    }

    #[test]
    fn verifies_inverse_lookup_without_swapping_values() {
        let evidence = "## Memory Context: What number and part does the test registry give for Sample?\n#### registry\nValue: 20 | Description: Sample | Part: 45";
        let answer = "The test registry gives the number 20 and part 45 for Sample.";
        assert_eq!(verdict(answer, evidence), Some(true));
        assert_eq!(
            verdict(
                &answer.replace("20 and part 45", "45 and part 20"),
                evidence
            ),
            None
        );
        assert_eq!(
            verdict(&answer.replace("Sample", "Related"), evidence),
            None
        );
    }

    #[test]
    fn checks_labelled_rows_without_mixing_fields() {
        let result = "## Memory Context: Give the plan title and quota for tier 7.\n### Documents\n#### plan.md\nTier: 7 | Title: Trial | Quota: 25";
        let answer = "The plan title for tier 7 is Trial and the quota is 25.";
        assert_eq!(verdict(answer, result), Some(true));
        for wrong in [
            answer.replace("25", "27"),
            answer.replace("Trial", "not Trial"),
            answer.replace("7", "8"),
            answer.replace("quota", "price"),
        ] {
            assert_eq!(verdict(&wrong, result), None);
        }
        assert_eq!(
            verdict(
                answer,
                &format!("{result}\nTier: 7 | Title: Free | Quota: 2")
            ),
            None
        );
    }

    #[test]
    fn requires_an_unambiguous_claim() {
        let evidence =
            "## Memory Context: test\n#### guide.md\nDefault timeout is 10 seconds. Separate fact.";
        assert_eq!(
            verdict("Default timeout is 10 seconds.", evidence),
            Some(true)
        );
        assert_eq!(
            verdict("Default timeout is 20 seconds.", evidence),
            Some(false)
        );
        assert_eq!(
            verdict(
                "Default timeout is 20 seconds.",
                &format!("{evidence}\nDefault timeout is 20 seconds.")
            ),
            None
        );
        assert_eq!(verdict("Timeouts are not supported.", evidence), None);
        assert_eq!(
            verdict("Default timeout is 10 seconds. More facts.", evidence),
            None
        );
    }

    #[test]
    fn every_claim_must_be_checkable() {
        let source = "The port is 8000. Retries default to 5.";
        assert_eq!(
            verdict("The port is 8000.\nRetries default to 5.", source),
            Some(true)
        );
        assert_eq!(
            verdict("The port is 80. Retries default to 5.", source),
            Some(false)
        );
        assert_eq!(verdict("The port is 8000. It uses TLS.", source), None);
    }

    #[test]
    fn matches_parallel_calls_by_id_and_rejects_conflicts() {
        let dir = tempfile::tempdir().unwrap();
        let answer = "Timeout defaults to 10 seconds.";
        let event = json!({"hook_event_name":"Stop","session_id":"s","cwd":dir.path(),"last_assistant_message":answer});
        let item = |role: &str, content: Value| {
            json!({"sessionId":"s","type":role,"message":{"role":role,"content":content}})
                .to_string()
        };
        let call = |id: &str| json!({"type":"tool_use","name":"mcp__infigraph__search","id":id,"input":{"path":dir.path(),"query":id}});
        let result = |id: &str, content: &str| json!({"type":"tool_result","tool_use_id":id,"content":content});
        let log = [
            item("user", json!("Timeout?")),
            item("assistant", json!([call("a"), call("b")])),
            item(
                "user",
                json!([
                    result("b", "Unrelated information."),
                    result("a", "Timeout has a default value of 10 seconds.")
                ]),
            ),
            item("assistant", json!([{"type":"text","text":answer}])),
        ]
        .join("\n");
        assert_eq!(verify(&event, &log).unwrap().query, "a");
        assert!(verify(
            &event,
            &log.replace("Unrelated information.", "Timeout defaults to 5 seconds.")
        )
        .is_none());
    }

    #[test]
    fn binds_one_result_to_the_latest_turn_only() {
        let dir = tempfile::tempdir().unwrap();
        let mut event = json!({"hook_event_name":"Stop","session_id":"s","cwd":dir.path(),"last_assistant_message":"Timeout is 10 seconds."});
        let item = |role: &str, content: Value| {
            json!({"sessionId":"s","type":role,"message":{"role":role,"content":content}})
                .to_string()
        };
        let prompt = item("user", json!("Default timeout?"));
        let call = item(
            "assistant",
            json!([{"type":"tool_use","name":"mcp__infigraph__search","id":"a","input":{"path":dir.path(),"query":"Default timeout?"}}]),
        );
        let result = item(
            "user",
            json!([{"type":"tool_result","tool_use_id":"a","content":[{"type":"text","text":"#### doc\nTimeout is 10 seconds."}]}]),
        );
        let end = item(
            "assistant",
            json!([{"type":"text","text":event["last_assistant_message"]}]),
        );
        let log = [&prompt, &call, &result, &end]
            .map(String::as_str)
            .join("\n");
        let outcome = verify(&event, &log).unwrap();
        assert!(outcome.verified);
        assert_eq!(outcome.query, "Default timeout?");
        assert_eq!(outcome.tool, "search");
        assert_eq!(outcome.evidence, "#### doc\nTimeout is 10 seconds.");
        assert!(verify(&event, &format!("{log}\n{prompt}\n{end}")).is_none());
        assert!(verify(&event, &format!("{log}\n{call}\n{result}\n{end}")).is_none());
        assert!(verify(
            &event,
            &log.replace("tool_use_id\":\"a", "tool_use_id\":\"b")
        )
        .is_none());
        event["session_id"] = json!("another");
        assert!(verify(&event, &log).is_none());
    }
}
