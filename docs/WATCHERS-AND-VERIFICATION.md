---
layout: default
title: Local watchers and answer verification
---

# Local watchers and answer verification

When a result looks stale or points to the wrong implementation, check three things in order. Confirm that the watcher has processed the edit, identify the module that owns the symbol, then compare the draft with the returned code.

## Check that local watching is ready

Start `watch_docs` with the indexed project path. The local MCP server waits for native filesystem monitoring to register before reporting startup. Starting it again for the same canonical project returns the existing watcher ID and keeps its debounce interval. Use `stop_watch_docs` before restarting with a different interval.

For code, `watch_project` queues events while the language registry starts. The watcher checks hidden and ignored paths relative to the project root. A hidden parent directory above the project should not exclude the whole tree. Use `get_watch_status` to inspect code watcher state and pending files.

Index updates are asynchronous. After saving a document, query a distinctive phrase with `search_docs` and check that the new text appears. After a deletion, check that the old result disappears. A watcher ID alone confirms neither operation. These startup changes apply to local projects. Remote deployments retain their own synchronization settings.

## Choose the right Python definition

A bare name such as `run_sync` may refer to functions that move work in opposite directions. When the caller tells you which module it uses, pass that name to `memory_context`.

```json
{"path":"/work/anyio","sources":"code","query":"anyio.to_thread.run_sync","limit":2,"token_budget":400}
```

Check the file and symbol in the first result. This query targets `src/anyio/to_thread.py::run_sync`. The similarly named function in `from_thread.py` serves a different purpose. A shortened path such as `to_thread.run_sync` can work when it has a unique match. A direct import such as `from anyio.to_thread import run_sync as run` supplies both the module and the original name. LM2 can also match a method to its enclosing class, as in `httpx._transports.default.HTTPTransport.handle_request`.

Qualification uses indexed paths and declaration ranges. A dynamic import or an alias alone may leave the target ambiguous. When a long function is returned as an excerpt, inspect the full symbol before drawing conclusions about omitted branches.

## Let inspection resolve a tie

1. Ask `memory_context` for an exact bare name. Allow enough results and budget for competing implementations to appear together.
2. Inspect the desired candidate using `get_doc_context` with its symbol ID in the same MCP process. Use the same indexed project.
   For Python, a fully qualified follow-up such as `anyio.to_thread.run_sync` can also select a previously tied candidate when there is one exact implementation in the results. Use the same MCP process. Repeating a bare name alone does not confirm a selection.
3. Repeat the original query and compare the first result. In active learning mode, an inspection can reorder equally ranked exact matches. If the implementation or the candidate set changes, the previous preference can lose eligibility.

A query returning only one implementation cannot teach a tie preference. Use a qualified name whenever the dependency is already known. See [learning modes and storage](LOCAL-LEARNING.md#controls-and-storage) for configuration and isolation.

## Check an answer before sending it

The agent can pass the draft and the exact evidence it saw to `infigraph verify-answer`. This example includes a Python function and a second, independent supporting sentence.

```sh
infigraph verify-answer <<'JSON'
{"answer":"The function ready returns False. The result is cached.","evidence":["## Memory Context: ready\n\n### Code (1 results)\n\n#### net.py::ready (score: 1)\nKind: Function\n```\ndef ready():\n    return True\n```","The result is cached."]}
JSON
```

The returned status is `corrected`. The first sentence now says `True`, and the second stays intact. The prose check covers limited patterns such as literal returns, Python parameter defaults and numeric quantities with units. It requires support for the whole draft and skips mixed-project prose. Unsupported or conflicting statements can leave the original text unchanged. Inspect `unknown` and `contradicted` results before delivery. The check makes no additional model call.

For a question about an empty string, include the optional `question` field alongside `answer`, `evidence` and `roots`. A separate Python check can catch a draft that claims a method makes a specific call even though an early return prevents it. This requires the named method, a matching indexed source and a direct guard. It cannot infer arbitrary runtime behavior.

The [paired agent runner](LOCAL-LEARNING.md#test-paired-retrieval) can inspect a dependency in the second project when an earlier lookup reveals one unambiguous Python module. Compare the selected tools and the total prompt and completion tokens. To check learning separately, repeat the same question with the same project paths and MCP home and look for an applied preference. Fewer tool calls alone do not demonstrate learning.


### Separate claims about multiple projects

Use a separate labeled line for each project and pass an absolute root per evidence item to `verify-answer`. For example, use `[api] The port defaults to 80.` on one line and `[web] The port defaults to 81.` on the next. Each label must uniquely identify a project directory by name. Every claim must be supported by that project's evidence. These independent checks do not establish a cross-project call.
