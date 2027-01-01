use serde_json::{json, Value};

// Route at the MCP boundary so the response uses the selected tool's compressor.
// A plain search must never opt the caller into reading session history.
pub(super) fn invoke<'a>(name: &'a str, args: &Value) -> anyhow::Result<(&'a str, String)> {
    if name == "search" && accepts_context(args) {
        if let Some(topic) = history_topic(args) {
            if let Some(text) = super::tools::memory_context::exact_history(args, &topic) {
                return Ok(("memory_context", text));
            }
        }
        if let Some((tool, id)) = graph_request(args) {
            let request = json!({"path":args["path"], "symbol_id":id, "detail":true});
            if let Ok(text) = super::dispatch_tool(tool, &request) {
                if !text.trim().is_empty()
                    && text.len() <= 4096
                    && (tool != "get_doc_context" || text.contains("Source:"))
                {
                    return Ok((tool, text));
                }
            }
        }
        let docs = document_sources(args);
        if docs.is_some() || wants_context(args) || args.get("token_budget").is_some() {
            let mut request = json!({
                "path": args["path"],
                "query": args["query"],
                "sources": docs.unwrap_or("code"),
                "limit": args["limit"].as_u64().unwrap_or(4).min(5),
            });
            if let Some(budget) = args.get("token_budget") {
                request["token_budget"] = budget.clone();
            }
            let context = super::dispatch_tool("memory_context", &request);
            if args.get("token_budget").is_some() {
                return context.map(|text| ("memory_context", text));
            }
            if let Ok(text) = context {
                if text.contains("\n### Code (") || text.contains("\n### Documents\n") {
                    return Ok(("memory_context", text));
                }
            }
        }
    }
    super::dispatch_tool(name, args).map(|text| (name, text))
}

// Explicit requests for a past decision or session change only. Never infer
// permission to read sessions from a generic code or document query.
fn history_topic(args: &Value) -> Option<String> {
    if args["scope"] == "code" || args.get("file").is_some() {
        return None;
    }
    let q = args["query"].as_str()?.trim().to_ascii_lowercase();
    let q = q.trim_end_matches(['?', '.']);
    let topic = q
        .strip_prefix("what decisions were made about ")
        .or_else(|| q.strip_prefix("what did we decide about "))
        .or_else(|| q.strip_prefix("what did we decide on "))
        .or_else(|| {
            q.strip_prefix("what changed in ")?
                .strip_suffix(" recently")
                .filter(|s| {
                    s.split_whitespace()
                        .any(|w| matches!(w, "session" | "sessions"))
                })
        })?;
    (topic.split_whitespace().count() >= 2).then(|| topic.to_owned())
}

// Only an unambiguous, fully qualified ID can bypass normal search.
fn graph_request(args: &Value) -> Option<(&'static str, &str)> {
    if args.get("token_budget").is_some() || args.get("limit").is_some() {
        return None;
    }
    let q = args["query"].as_str()?.trim().trim_end_matches('?');
    let (tool, id) = match q.split_whitespace().collect::<Vec<_>>().as_slice() {
        [who, calls, id]
            if who.eq_ignore_ascii_case("who") && calls.eq_ignore_ascii_case("calls") =>
        {
            ("trace_callers", *id)
        }
        [what, does, id, call]
            if what.eq_ignore_ascii_case("what")
                && does.eq_ignore_ascii_case("does")
                && call.eq_ignore_ascii_case("call") =>
        {
            ("trace_callees", *id)
        }
        [verb, id] if verb.eq_ignore_ascii_case("explain") => ("get_doc_context", *id),
        _ => return None,
    };
    let (file, symbol) = id.split_once("::")?;
    (file.contains('.') && !symbol.is_empty() && !file.contains("..") && !file.starts_with('/'))
        .then_some((tool, id))
}

fn evidence_source(tool: &str, text: &str) -> Option<&'static str> {
    match tool {
        "search" if text.starts_with("Search:") => Some("search"),
        "memory_context" if !text.contains("\n### Sessions") => {
            match (
                text.contains("\n### Code ("),
                text.contains("\n### Documents\n"),
            ) {
                (true, true) => Some("code,docs"),
                (false, true) => Some("docs"),
                (true, false) => Some("code"),
                _ => None,
            }
        }
        _ => None,
    }
}

pub(super) fn select<'a>(
    requested: &str,
    args: &Value,
    tool: &'a str,
    text: String,
) -> (&'a str, String) {
    use super::tools::memory_context::learning;
    let search = requested == "search";
    let (Some(path), Some(query)) = (args["path"].as_str(), args["query"].as_str()) else {
        return (tool, text);
    };
    if !(search || requested == "memory_context")
        || !matches!(tool, "search" | "memory_context")
        || args["auto_context"] == false
        || args.get("file").is_some()
        || args.get("token_budget").is_some()
        || (search && (!accepts_context(args) || args.get("limit").is_some()))
    {
        return (tool, text);
    }
    let current = evidence_source(tool, &text);
    let alternative = if search && matches!(args["scope"].as_str(), None | Some("all")) {
        learning::verified_route(path, query, &text, |source| {
            if Some(source) == current {
                return None;
            }
            let (target, request) = match source {
                "code" | "docs" | "code,docs" => (
                    "memory_context",
                    json!({"path":path,"query":query,"sources":source}),
                ),
                "search" => ("search", args.clone()),
                _ => return None,
            };
            let raw = super::dispatch_tool(target, &request).ok()?;
            let rendered = super::compress::compress_pipeline_safe(&raw, target, &request);
            Some((target, rendered))
        })
    } else {
        None
    };
    let (selected, output) = alternative.unwrap_or((tool, text));
    if let Some(source) = evidence_source(selected, &output) {
        learning::stage_route(path, query, source, search, &output);
    }
    (selected, output)
}

fn accepts_context(args: &Value) -> bool {
    args["auto_context"] != false
        && args["regex"] != true
        && args["detail"] != true
        && args.get("kind").is_none()
        && args.get("file_pattern").is_none()
        && matches!(args["scope"].as_str(), None | Some("code" | "all"))
        && args["limit"].as_u64().is_none_or(|n| n >= 2)
}

pub(crate) fn document_sources(args: &Value) -> Option<&'static str> {
    if args["scope"] == "code" || args["file"].is_string() || args["auto_context"] == false {
        return None;
    }
    let query = args["query"].as_str()?.trim();
    let lower = query.to_ascii_lowercase();
    let words: Vec<_> = lower
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    let first = *words.first()?;
    if words.len() < 3
        || query.contains(['\n', '\\', '*', '|', '=', '{', '[', ';'])
        || matches!(
            first,
            "find" | "locate" | "grep" | "search" | "trace" | "refactor"
        )
        || !(query.ends_with('?')
            || matches!(
                first,
                "what"
                    | "how"
                    | "is"
                    | "does"
                    | "do"
                    | "which"
                    | "explain"
                    | "describe"
                    | "give"
                    | "compare"
                    | "according"
                    | "summarize"
                    | "why"
                    | "when"
            ))
    {
        return None;
    }
    let dir = std::path::Path::new(args["path"].as_str()?).join(".infigraph");
    let remote =
        cfg!(feature = "remote") && std::env::var("INFIGRAPH_BACKEND").as_deref() == Ok("neo4j");
    if !remote && !dir.join("docs.kuzu").is_file() {
        return None;
    }
    let has = |list: &str| list.split_whitespace().any(|w| words.contains(&w));
    let docs = has("docs document documentation manual guide pdf policy spec specification standard rfc registry directive section protocol requirements handbook");
    let code = query.contains("::") || has("function implementation crate class caller callers repository repo implements implement")
        || lower.contains("the code") || lower.contains("source code") || lower.contains("our code");
    if !remote && !dir.join("graph").exists() {
        return (!code || docs).then_some("docs");
    }
    if docs {
        return Some(if code || has("comply conforms match agree") {
            "code,docs"
        } else {
            "docs"
        });
    }
    let technical = query.split_whitespace().any(|w| {
        w.contains('-')
            || w.starts_with("0x")
            || w.chars().filter(char::is_ascii_uppercase).count() >= 2
    });
    (!code
        && technical
        && has("value values parameter error description behavior request response expiration"))
    .then_some("docs")
}

fn wants_context(args: &Value) -> bool {
    if !accepts_context(args) {
        return false;
    }
    let Some(query) = args["query"].as_str() else {
        return false;
    };
    let lower = query.trim().to_ascii_lowercase();
    let q = lower.trim_end_matches(['?', '.']);
    if q.contains(['/', '\\', '"', '`', '\n', '*', '|', '=', '{', '[', ';']) {
        return false;
    }
    let mut words = q.split_whitespace();
    let first = words.next().unwrap_or("");
    let count = 1 + words.clone().count();
    // Keep location lookups compact, but include source for actions such as decoding.
    if first == "where" {
        if count < 5
            || q.contains(['.', ':', '(', ')', '_'])
            || words.clone().any(|w| {
                matches!(
                    w,
                    "defined" | "declared" | "located" | "named" | "called" | "used"
                )
            })
        {
            return false;
        }
        return matches!(words.next(), Some("does" | "do"))
            || ((q.starts_with("where is ") || q.starts_with("where are "))
                && words.any(|w| w.len() > 4 && w.ends_with("ed")));
    }
    if count < 3 || matches!(first, "find" | "locate" | "list" | "grep" | "search") {
        return false;
    }
    // Agents often reduce a question to a phrase such as "request dispatch flow".
    matches!(first, "how" | "why" | "explain" | "trace" | "describe")
        || q.starts_with("what happens ")
        || q.starts_with("what does ")
        || (first == "what" && (q.ends_with(" exist") || q.ends_with(" supported")))
        || q.contains("call chain")
        || q.starts_with("architecture ")
        || words.any(|w| {
            matches!(
                w,
                "architecture" | "workflow" | "flow" | "lifecycle" | "pipeline"
            )
        })
        || (count >= 4
            && !q.contains(['.', ':', '(', ')', '_'])
            && q.split_whitespace().any(|w| {
                matches!(
                    w,
                    "during" | "through" | "across" | "into" | "from" | "when" | "convert"
                ) || w.len() > 5 && w.ends_with("ing")
            }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn document_routes_respect_sources_and_code_only_projects() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let db = dir.path().join(".infigraph");
        std::fs::create_dir(&db)?;
        let mut arg =
            json!({"path":dir.path(),"query":"What error code applies to an invalid header?"});
        assert_eq!(document_sources(&arg), None);
        std::fs::write(db.join("docs.kuzu"), [])?;
        assert_eq!(document_sources(&arg), Some("docs"));
        std::fs::write(db.join("graph"), [])?;
        arg["query"] = json!("Does Client::read match the specification?");
        assert_eq!(document_sources(&arg), Some("code,docs"));
        arg["scope"] = json!("code");
        assert_eq!(document_sources(&arg), None);
        Ok(())
    }

    #[test]
    fn graph_selection_requires_a_specific_target() {
        for (q, tool) in [
            ("Who calls src/a.rs::run?", "trace_callers"),
            ("What does src/a.rs::run call?", "trace_callees"),
            ("Explain src/a.rs::run", "get_doc_context"),
        ] {
            let mut a = json!({"query":q});
            assert_eq!(graph_request(&a), Some((tool, "src/a.rs::run")));
            a["token_budget"] = json!(80);
            assert_eq!(graph_request(&a), None);
        }
        assert!(graph_request(&json!({"query":"Who calls run?"})).is_none());
    }

    #[test]
    fn historical_search_respects_user_intent() {
        let mut args = json!({"query":"What changed in session persistence recently?"});
        assert_eq!(history_topic(&args).as_deref(), Some("session persistence"));
        args["scope"] = json!("code");
        assert!(history_topic(&args).is_none());
        for query in [
            "How does session persistence work?",
            "What changed in browser support recently?",
            "Where are decisions about browser support saved?",
        ] {
            assert!(history_topic(&json!({"query":query})).is_none());
        }
    }

    #[test]
    fn recognizes_questions_and_agent_phrases() {
        for query in [
            "How does the router choose a handler?",
            "WHY does dispatch() retry?",
            "Explain the auth flow",
            "What happens when validation fails?",
            "request dispatch flow error handling",
            "parse configuration from environment",
            "convert response body to bytes",
            "Where are headers parsed in the server?",
            "Where does the server validate inputs?",
            "What encodings are supported?",
            "call chain between parser and indexer",
        ] {
            assert!(wants_context(&json!({"query":query})), "{query}");
        }
    }

    #[test]
    fn preserves_lookup_and_search_controls() {
        for query in [
            "resolve_pairs",
            "file.rs::resolve_pairs",
            "http request parser",
            "file handle descriptor table",
            "where is authentication flow defined?",
            "Where is parse_config declared in this project?",
            "Where are client requests used?",
            "Where is the linked list defined?",
            "find session handling code",
            "how to use src/app.py",
            "\"what happens during startup\"",
        ] {
            assert!(!wants_context(&json!({"query":query})), "{query}");
        }
        for mut args in [
            json!({"scope":"docs"}),
            json!({"regex":true}),
            json!({"file_pattern":"*.go"}),
            json!({"detail":true}),
            json!({"kind":"Method"}),
            json!({"limit":1}),
            json!({"auto_context":false}),
        ] {
            args["query"] = json!("How does the router choose a handler?");
            assert!(!wants_context(&args), "{args}");
        }
    }

    #[test]
    fn search_returns_lm2_source_through_mcp() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let args = json!({"path":dir.path(), "query":"How does invoice export work?", "limit":2});
        std::fs::write(
            dir.path().join("billing.py"),
            "def export_invoice(invoice):\n    return invoice.to_csv()\n",
        )?;
        crate::tools::helpers::open_prism(&args)?.index()?;
        let request = json!({"params":{"name":"search","arguments":args}});
        let response = crate::handle_tools_call(&json!(1), &request);
        let text = response["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.starts_with("## Memory Context:"), "{text}");
        assert!(text.contains("return invoice.to_csv()"), "{text}");
        assert!(!text.contains("### Sessions"));
        Ok(())
    }
}
