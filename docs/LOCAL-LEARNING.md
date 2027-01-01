---
layout: default
title: Automatic LM2 learning and local SCIP corrections
---

# Automatic LM2 learning and local SCIP corrections

LM2 can adjust repeated retrievals automatically. An agent uses its ordinary tools and needs no feedback API or graph rebuild. The MCP server sees tool requests and returned evidence. Claude Code can additionally check a completed answer through its Stop hook. Neither signal establishes user acceptance.

See [Local watchers and answer verification](WATCHERS-AND-VERIFICATION.md) for watcher startup, Python module qualifiers, learning from tied results and checking short prose.

## Enable final answer checks

Install the updated CLI and MCP server, then run `infigraph install --session-hooks` in Claude Code's environment. Run the installer again if you installed session hooks before this feature. This changes the host's hook settings. Other MCP clients keep using retrieval signals unless they have their own integration.

The Stop hook reads the current turn from the final 1 MiB of the local transcript. It checks short claims against up to eight matching Infigraph tool results in that turn. It can recognize direct quotations, some table lookups and limited rewordings. It can flag a changed number in an otherwise identical statement. A claim without support or conflicting evidence prevents confirmation. Evidence from several results can support an answer together. A route earns credit only if its own result supports the entire answer. The check uses no model calls. It does not establish that a source is correct or that the answer covers the full question.

For code answers, the hook can compare a limited set of claims with the named implementation returned by Infigraph. Examples include a literal return, a default argument used in an exception, and a guard that returns an empty list. A matching symbol name alone is insufficient. When a claim depends on an omitted branch, ambiguous source, or an unfamiliar expression, expect the hook to abstain. The hook does not execute the code.

The hook uses Tree-sitter to parse Python, JavaScript, Go and Rust snippets from the tool response. It checks a limited set of syntax patterns, including literal returns and some Python guards that raise an exception. Code that has changed on disk since retrieval does not replace the evidence the agent saw.

For example, suppose `load()` returns `read()`, and `read()` returns `42`. The hook can check “load returns 42” when the response includes both definitions. A chain can span tool responses and include up to eight same-file functions with no parameters. Each step must return the next call directly, ending in a supported literal. Missing, duplicate, cyclic or cross-file definitions prevent this same-file check from confirming the chain. When the proof requires multiple tools, no individual tool earns route credit unless it alone contains all the evidence.

### Python arguments across files and repositories

For a claim such as `pick(7, 42) returns 42`, the hook can follow positional scalar arguments through assignments and up to eight Python calls. It can select a concrete `if`, `elif`, `else` or conditional expression and check simple comparisons and integer addition, subtraction and multiplication. An unknown condition or integer overflow prevents confirmation.

Supply the canonical project path on each tool call. The working directory must match one of the projects. For an explicit import inside a function, cross-project verification requires a local editable dependency such as `-e ../vendor` in the caller's `requirements.txt`.

When a response omits a module-level import, the hook can consult the local read-only indexes and parse the corresponding source. It checks indexed file hashes and matches both function bodies against the retrieved evidence. Within one project it requires an indexed import edge. Across projects it checks the editable dependency or a supported dependency declaration in `pyproject.toml` or `setup.py` and the provider's package metadata. This identifies a declared dependency, without establishing which version is installed at runtime.

For example, with two tool responses the hook can check `flask.helpers.redirect calls werkzeug.utils.redirect`. This confirms a call site, even if only one branch makes the call. It does not establish that every invocation takes that branch. A combined proof gives no individual route learning credit.

### Node to Python

For JavaScript and JavaScript-compatible TypeScript snippets, the hook recognizes a narrow `Number(require('node:child_process').execFileSync(...))` pattern. It maps safe integer arguments passed with `String(x)` to `int(sys.argv[i])` in a literal Python command. The command must print the imported function's result and its explicit working directory must identify the retrieved Python module. The hook does not run the command. Dynamic dispatch and arbitrary subprocesses remain unsupported.

These checks use local CPU and disk reads. They add no model or retrieval tool calls.

To check this locally, ask about the return value under a specific condition. Inspect the retrieved source and the answer together. A confirmed answer can leave the next search unchanged when that search already selects the same evidence. Measure verification, route changes and token consumption separately.

For example, an agent might answer a question using a short policy passage. When the hook confirms it, a later unrestricted search with the same query can select document retrieval. The server compares a fresh result to the confirmed fingerprint and the regular result. An explicit scope, limit, budget, filter or opt-out keeps the original search controls. Changed or larger alternatives lose eligibility. Comparing alternatives can add one retrieval.

The CLI and MCP need the same home directory and project namespace. The server keeps up to 128 route records per scope. Confirmation requires a recent matching result within 30 minutes. Confirmed routes expire after 30 days. The hook does not store the transcript or answer in the learning records. The host retains its own transcript.

### Payload mappings

Given two project roots and both function bodies, the verifier can check a claim like `send(3,9) maps to receive.order_id=9 via POST /orders`. It follows a safe integer into a single field in a JavaScript or JavaScript-compatible TypeScript request and checks the corresponding Python handler. Supported patterns include `axios.post` or `client.post` with `@app.post`, `client.callTool` with `@mcp.tool`, and a single KafkaJS JSON message with `@broker.subscriber`. For those last two use `via MCP lookup` or `via Kafka orders` with the actual tool or topic. Include the decorator in the evidence. This checks static field compatibility only. Service identity, delivery, runtime validation and downstream transformations need separate evidence.

For a Python endpoint, LM2 can include a single decorator in the source block when it agrees with the indexed metadata and the declaration in the checkout. Stacked decorators are outside this check. A matched route or topic alone cannot establish field compatibility.

## Remote retrieval

For a registered remote project, use its checkout path with `memory_context` or `get_doc_context`. The MCP server resolves the graph namespace for that repository, then uses paths relative to the checkout for local source. Keep the checkout at the revision you indexed. Remote graph storage alone does not supply the source files used in these checks.

After upgrading the Python extraction rules, run `infigraph index` in each existing Python project using its usual backend settings. Incremental indexing refreshes Python files whose extraction fingerprint changed. Until then, source verification can abstain on an old fingerprint and the graph can omit nested handlers. No index deletion is needed.

To check isolation, index two group members that define the same symbol with different bodies. Ask for that symbol in each project. Each result should contain only the selected project's body. Change one member, index it again and repeat both queries. Use a qualified Python name when a module contains an ambiguous symbol.

## Check a draft before delivery

An agent that controls the final response can pipe JSON lines into `infigraph verify-answer`. Each line has an `answer`, one to eight `evidence` strings, and optionally a matching array of absolute project `roots`. Use trusted project paths and the exact tool outputs seen by the agent.

```sh
echo '{"answer":"The port defaults to 81.","evidence":["The port defaults to 80."]}' | infigraph verify-answer
```

Use the returned `answer` for delivery. A `corrected` result requires a verified replacement. Supported cases include boolean returns, numeric values, Python defaults and short claims about quantities with units. Other statuses are `verified`, `contradicted` and `unknown`. The latter two preserve the draft for the caller to qualify or withhold. This command makes no model calls. The existing Stop hook can learn from the completed answer but cannot edit a message already delivered.

## Test paired retrieval

For a single symbol, LM2 favors exact matches, recognizes named CommonJS function exports and may show a line-labeled excerpt when the function exceeds an explicit budget. Treat excerpts as incomplete. For a short delegating function, LM2 may use space occupied by lower-ranked code for a missing implementation in the same project. The MCP budget estimates tokens from bytes, so enforce a strict model limit with the model's tokenizer.

With two disposable indexed projects and an authenticated local llama-server, run the bounded agent from the checkout. It selects a project and a query for up to three lookups. It can follow a qualified Python dependency using `get_doc_context`. It applies draft verification automatically.

```sh
python3 scripts/benchmark_pairs.py /tmp/client /tmp/provider 'Where is the request handled?' \
  --mcp target/debug/infigraph-mcp --cli target/debug/infigraph \
  --port 8080 --key /path/to/local/key --budget 3000
```

Use `--baseline` with the earlier binaries to bypass draft correction. Use `--learn` to submit the observed turn to the Stop hook. Tool calls can update local learning state, so use separate copies of the same starting indexes. Compare the returned total prompt and completion usage, including tool selection. Run the candidate with the baseline's measured total as its budget. The script reports an error if usage exceeds that limit.

## How LM2 adapts

1. **Observe.** Searches routed through LM2 and direct `memory_context` calls can record gaps. These include empty results, weak identifier matches and competing definitions. Tool errors are counted separately.
2. **Compare.** For code, LM2 looks for a function or method with a body and a stronger identifier match. It can also compare tied top results for an exact bare symbol name. For documents, it looks for a shorter definition from the same file. Supported patterns include required fields, MIME and encoding requirements, two-member enums and default callbacks.
3. **Confirm.** A code preference needs a successful `get_doc_context` inspection of that candidate in the same process within three minutes. A document candidate needs a repeat match. A paraphrase can reuse a confirmed match when it independently selects the same evidence.
4. **Apply and revoke.** LM2 can reorder code or substitute a shorter passage on subsequent requests. If a candidate disappears or its evidence fingerprint changes, the old preference loses eligibility. A contrary inspection can revoke a code preference. Byte length is a cost estimate. Actual answer quality and model tokens require [separate measurement](FEATURE-VALIDATION.md).
5. **Isolate.** Each MCP home stores up to 256 trials per canonical project path. Neo4j mode also requires a registered repository namespace. State stays on the MCP host. Separate replicas with different home directories learn independently.

For example, when an agent only calls search once per question, code preferences cannot acquire inspection evidence. Repeating those searches alone will leave code ranking unchanged. LM2 leaves model weights and caller budgets unchanged.

## Controls and storage

The default is active. Set `INFIGRAPH_LM2_LEARNING=observe` on the MCP process to collect trials without applying them, or `INFIGRAPH_LM2_LEARNING=off` to bypass learning. Restart the process after changing the environment. Observations can survive a mode switch.

State lives in `~/.infigraph/lm2-v1/<scope hash>/state.json`. This file holds hashes, counters and trial metadata. Existing session and usage logs have their own retention rules. Trials expire after 30 days of inactivity on the next evaluation. A corrupt state file or lock conflict skips the adjustment. To reset all LM2 trials for an MCP home, stop the processes using that home and move the `lm2-v1` directory aside.

## Compiler-backed call corrections

Infigraph can remember a compiler-backed correction to a call edge and reuse it during local indexing. **No learning API call is needed for replay.** A SCIP import supplies the evidence. A successful search, a chat reply or an agent choosing a result does not create a correction.

## What happens automatically?

| Event | Effect |
|---|---|
| Import a SCIP index | Infigraph compares the compiler's target with the static resolver's target. Eligible disagreements become project-local corrections. |
| Import corroborating or conflicting evidence | Agreement can raise confidence. A conflict lowers confidence below the replay threshold. |
| Reindex locally | Full and incremental resolution check stored corrections for files being processed. An unchanged file can be skipped by an incremental run. |
| Change the caller, remove the target or make the call ambiguous | The old correction no longer qualifies. Ordinary resolution still runs. |
| Query a namespaced remote graph | The local correction store does not participate. |
| Save a session | The decision can be retrieved later through [LM2](LM2-RETRIEVAL.md). This does not train the ranker. |

## Supply the initial evidence

For example, with an indexed local Go project and `scip-go` installed, run these commands from its root.

```sh
scip-go --cwd .
infigraph scip-import --index index.scip
```

The MCP equivalent of the second command is `scip_import`. Pass the project root as `path` and the generated file as `index`. The host can also opt into automatic CLI indexer setup with `INFIGRAPH_AUTO_SCIP=1`. This can download or run external tools. Confirm that generation and import actually finish for your language.

Use a SCIP file generated from the same source revision as the graph. When the caller changes, generate fresh evidence. There is no need to maintain a mapping of calls by hand.

## Check a correction

Suppose two modules define `choose`. A static analysis picks the wrong one. A SCIP import resolves a unique call in `caller.py` to the correct module. On the next local resolution pass, Infigraph checks the caller's content fingerprint, confidence, call ambiguity and the target file and symbol.

1. Use `search` to get the exact caller symbol ID. Record its `trace_callees` result before import.
2. Import SCIP and check the target again. Verify the reverse edge with `trace_callers`.
3. In a disposable checkout, rerun local indexing and confirm the same target survives. Change the import and check that the old target no longer overrides it.

The project stores patterns in `.infigraph/learned/patterns.json`. A nonzero count only shows that patterns were recorded. Older entries without `source_hash` cannot replay until a fresh SCIP import confirms them. Do not add fingerprints by hand.
