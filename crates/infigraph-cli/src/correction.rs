//! Pre-delivery verification for agents that can still change a draft.
use crate::verification::assess_scoped;
use serde::Deserialize;
use serde_json::{json, Value};
use std::io::{self, BufRead, Read};

#[derive(Deserialize)]
struct Draft {
    answer: String,
    evidence: Vec<String>,
    #[serde(default)]
    roots: Vec<String>,
    #[serde(default)]
    question: String,
}

// Project labels scope separate claims. They cannot prove a cross-project edge.
fn labeled_claims(answer: &str, evidence: &[&str], roots: &[&str]) -> Option<()> {
    if answer.len() > 2048
        || !answer.starts_with('[')
        || roots.len() != evidence.len()
        || !(2..=8).contains(&answer.lines().count())
    {
        return None;
    }
    let mut used = std::collections::HashSet::new();
    for line in answer.lines() {
        let (name, claim) = line.strip_prefix('[')?.split_once("] ")?;
        if name.is_empty() || claim.trim().is_empty() || claim.contains('[') {
            return None;
        }
        let mut selected = Vec::new();
        let mut owner = None;
        for (&root, &source) in roots.iter().zip(evidence) {
            let path = std::path::Path::new(root);
            if !path.is_absolute()
                || path
                    .components()
                    .any(|c| c == std::path::Component::ParentDir)
            {
                return None;
            }
            if path.file_name()?.to_str()? == name {
                if owner.replace(root).is_some_and(|old| old != root) {
                    return None;
                }
                selected.push(source);
            }
        }
        let root = owner?;
        used.insert(root);
        if !assess_scoped(claim, &selected, &vec![root; selected.len()])?.0 {
            return None;
        }
    }
    (used.len() >= 2).then_some(())
}

fn check(draft: Draft) -> Value {
    let evidence: Vec<_> = draft.evidence.iter().map(String::as_str).collect();
    let roots: Vec<_> = draft.roots.iter().map(String::as_str).collect();
    let verify = |s: &str| assess_scoped(s, &evidence, &roots).map(|v| v.0);
    let answer = draft.answer;
    if labeled_claims(&answer, &evidence, &roots).is_some() {
        return json!({"answer":answer,"status":"verified"});
    }
    let verdict = verify(&answer);
    if verdict.is_none() {
        if let Some(revised) =
            crate::verification::empty_return(&draft.question, &answer, &evidence, &roots)
        {
            return json!({"answer":revised,"status":"corrected"});
        }
    }
    if verdict != Some(true) && answer.len() <= 512 && !answer.contains(['\n', ';']) {
        let bare = answer.trim().trim_end_matches('.');
        if let Some((prefix, value)) = bare.rsplit_once(' ') {
            let replacement = match value {
                "true" => Some("false"),
                "false" => Some("true"),
                "True" => Some("False"),
                "False" => Some("True"),
                _ => None,
            };
            let candidate = if prefix.ends_with(" returns") && !prefix.contains(". ") {
                replacement.map(|v| format!("{prefix} {v}"))
            } else {
                None
            };
            if let Some(candidate) = candidate.filter(|a| verify(a) == Some(true)) {
                return json!({"answer":candidate,"status":"corrected"});
            }
        }
    }
    if verdict != Some(true) {
        if let Some(revised) = crate::verification::review_prose(&answer, &evidence, &roots) {
            let status = if revised == answer {
                "verified"
            } else {
                "corrected"
            };
            return json!({"answer":revised,"status":status});
        }
    }
    let status = match verdict {
        Some(true) => "verified",
        Some(false) => "contradicted",
        None => "unknown",
    };
    json!({"answer":answer,"status":status})
}

pub(crate) fn run() -> anyhow::Result<()> {
    let mut input = io::stdin().lock();
    loop {
        let mut line = String::new();
        let limit = 1 << 20;
        if input.by_ref().take(limit + 1).read_line(&mut line)? == 0 {
            return Ok(());
        }
        anyhow::ensure!(line.len() as u64 <= limit, "draft exceeds one MiB");
        let draft: Draft = serde_json::from_str(&line)?;
        anyhow::ensure!(
            (1..=8).contains(&draft.evidence.len())
                && (draft.roots.is_empty() || draft.roots.len() == draft.evidence.len()),
            "expected one to eight evidence strings with matching roots"
        );
        println!("{}", check(draft));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    #[cfg(unix)]
    fn claims_are_bound_to_unique_project_names() {
        let a = "The port defaults to 80.";
        let b = "The port defaults to 81.";
        let text = format!("[api] {a}\n[web] {b}");
        let paths = ["/src/api", "/src/web"];
        assert_eq!(labeled_claims(&text, &[a, b], &paths), Some(()));
        assert_eq!(labeled_claims(&text, &[b, a], &paths), None);
        assert_eq!(
            labeled_claims(&text, &[a, b, a], &["/src/api", "/src/web", "/alt/api"]),
            None
        );
        assert_eq!(
            labeled_claims(&text, &[a, b, b], &["/src/api", "/src/web", "/src/api"]),
            None
        );
        assert_eq!(
            labeled_claims(&text.replace("[api]", "[other]"), &[a, b], &paths),
            None
        );
    }

    #[test]
    fn requires_unique_verified_replacement() {
        let test = |answer: &str, evidence: &[&str]| {
            check(Draft {
                answer: answer.into(),
                evidence: evidence.iter().map(|v| v.to_string()).collect(),
                roots: vec![],
                question: String::new(),
            })
        };
        let wrong = "The port defaults to 81.";
        let fact = "The port defaults to 80.";
        assert_eq!(test(wrong, &[fact])["answer"], "The port defaults to 80");
        assert_eq!(test(wrong, &[fact, wrong])["answer"], wrong);
        assert_eq!(test(fact, &[fact])["status"], "verified");
        assert_eq!(
            test(wrong, &["The retry interval is 80."])["status"],
            "unknown"
        );
        let body = "## Memory Context: ready\n\n### Code (1 results)\n\n#### flags.py::ready (score: 1)\nKind: Function\n```\ndef ready():\n    return True\n```";
        assert_eq!(
            test("ready returns False", &[body])["answer"],
            "ready returns True"
        );
        assert_eq!(
            test("ready returns False", &["unrelated"])["status"],
            "unknown"
        );
    }

    #[test]
    fn prose_requires_every_claim_and_distinguishes_default_from_return() {
        let body = "## Memory Context: fetch\n\n### Code (1 results)\n\n#### net.py::fetch (score: 1)\nKind: Function\n```\ndef fetch(url, retries: int = 3):\n    return 10\n```";
        let check_claim = |answer: &str, evidence: &[&str]| {
            check(Draft {
                answer: answer.into(),
                evidence: evidence.iter().map(|v| v.to_string()).collect(),
                roots: vec![],
                question: String::new(),
            })
        };
        let wrong = "The default value for `retries` in `fetch` is 7. The function `fetch` returns the value 9.";
        let right = "The default value for `retries` in `fetch` is 3. The function `fetch` returns the value 10.";
        assert_eq!(check_claim(wrong, &[body])["answer"], right);
        assert_eq!(check_claim(right, &[body])["status"], "verified");
        for unsupported in [
            format!("{wrong} Retry is always safe."),
            wrong.replace("retries", "delay"),
            wrong.replace("returns", "never returns"),
        ] {
            assert_eq!(check_claim(&unsupported, &[body])["answer"], unsupported);
        }
        assert_eq!(check_claim(wrong, &[body, body])["answer"], wrong);
        assert_eq!(
            check_claim(wrong, &[&body.replace("= 3", "= dynamic()")])["answer"],
            wrong
        );
    }

    #[test]
    fn prose_units_and_conflicts() {
        let claim = "The client must refresh. The cache defaults to 60 seconds.";
        let fact = "client MUST refresh. The cache defaults to 20 seconds.";
        let check_claim = |x: &[&str]| {
            check(Draft {
                answer: claim.into(),
                evidence: x.iter().map(|s| s.to_string()).collect(),
                roots: vec![],
                question: String::new(),
            })
        };
        assert_eq!(check_claim(&[fact])["answer"], claim.replace("60", "20"));
        assert_eq!(
            check_claim(&[fact, &fact.replace("20", "15")])["answer"],
            claim
        );
        assert_eq!(
            check_claim(&[&fact.replace("seconds", "minutes")])["answer"],
            claim
        );
        assert_eq!(
            check_claim(&[&fact.replace("MUST", "MUST NOT")])["answer"],
            claim
        );
    }

    #[test]
    fn refuses_misleading_numeric_replacements() {
        let code = "## Memory Context: run\n\n### Code (1 results)\n\n#### server.py::run (score: 1)\nKind: Function\n```\ndef run():\n    \"\"\"\n    The cache defaults to 30 seconds.\n    \"\"\"\n    return 3\n```";
        let fact = "The cache defaults to 30 seconds.";
        let claim = "The cache defaults to 60 seconds.";
        for (answer, evidence) in [
            (claim, vec![fact, "The cache defaults to 10 minutes."]),
            (
                claim,
                vec![fact, "The cache defaults to 10 seconds if enabled."],
            ),
            (claim, vec![code]),
            (
                "The port defaults to 90.",
                vec!["The port defaults to 80.", "The port defaults to zero."],
            ),
            ("The cache is not 4.", vec!["The cache is not 3."]),
            (
                "The provider supports protocol 4.",
                vec!["The provider supports protocol 3."],
            ),
            (
                "The function run returns the value 7.",
                vec![code, "The function run returns the value 5."],
            ),
        ] {
            let out = check(Draft {
                answer: answer.into(),
                evidence: evidence.into_iter().map(String::from).collect(),
                roots: vec![],
                question: String::new(),
            });
            assert_eq!(out["answer"], answer);
            assert_ne!(out["status"], "verified");
        }
    }
}
