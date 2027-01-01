use anyhow::Result;
use infigraph_mcp::tools::memory_context::tool_memory_context;
use serde_json::json;

#[test]
fn explicit_docs_include_the_matching_policy_and_respect_the_total_budget() -> Result<()> {
    let root = tempfile::tempdir()?;
    std::fs::write(
        root.path().join("policy.md"),
        format!(
            "{}\n\nUse retry_payment with a ceiling of seven attempts.",
            "Unrelated paragraph. ".repeat(60)
        ),
    )?;
    let mut index = infigraph_docs::DocIndex::open(root.path())?;
    index.init()?;
    index.index()?;
    drop(index);
    let args =
        json!({"path":root.path(),"sources":"docs","query":"retry_payment","token_budget":150});
    let out = tool_memory_context(&args)?;
    assert!(
        out.contains("policy.md") && out.contains("seven attempts"),
        "{out}"
    );
    assert!(!out.contains("### Code") && out.len() <= 600);
    std::fs::write(
        root.path().join("billing.py"),
        "def retry_payment():\n    return 7\n",
    )?;
    infigraph_mcp::tools::helpers::open_prism(&args)?.index()?;
    let automatic = json!({"path":root.path(),"query":"What does the policy say about retry_payment?", "token_budget":150});
    let out = tool_memory_context(&automatic)?;
    assert!(out.contains("seven attempts") && out.len() <= 600, "{out}");
    let mut mixed = args;
    mixed["sources"] = "code,docs".into();
    mixed["token_budget"] = 300.into();
    let out = tool_memory_context(&mixed)?;
    assert!(
        out.contains("return 7")
            && out.contains("→ billing.py::retry_payment")
            && out.len() <= 1200,
        "{out}"
    );
    let request = json!({"params":{"name":"search","arguments":{
        "path":root.path(),"query":"Does retry_payment in the code match the retry policy?",
        "token_budget":300
    }}});
    let response = infigraph_mcp::handle_tools_call(&json!(1), &request);
    let out = response["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        out.contains("return 7") && out.contains("seven attempts"),
        "{out}"
    );
    assert!(!out.contains("### Sessions") && out.len() <= 1200);
    Ok(())
}
