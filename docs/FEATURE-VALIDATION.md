---
layout: default
title: Verifying learning and retrieval
---

# Verify learning and retrieval

A corrected call edge and a better model answer are separate outcomes. Test graph behavior directly before evaluating generated text.

## Current local correction replay

From the source checkout, run the focused regression test.

```sh
cargo test -p infigraph-core --test resolve_calls replay_scip_correction_during_local_indexing
```

The fixture starts with competing implementations and imports a SCIP correction. It checks the corrected edge on local indexing, then changes the import, introduces ambiguity and removes the original target. Ineligible corrections must stop overriding resolution. See [local learning](LOCAL-LEARNING.md) for how to inspect a real project.

## Current LM2 document retrieval

```sh
cargo test -p infigraph-mcp --lib memory_context::documents
cargo test -p infigraph-mcp --test document_context -- --test-threads=1
cargo check -p infigraph-mcp --features remote
```

The first two commands check passage selection and the MCP budget path. The last checks compilation. To validate a remote deployment, separately query two registered namespaces with same-named documents and different values. Verify the results and citations remain isolated.

### Compare changes on real documents

1. Freeze the document snapshots, questions and reference facts. Split by document or repository so validation and held-out questions do not share sources.
2. Index each snapshot once. Run the old and candidate servers against separate copies with the same source filters, query, depth and budget. Save the actual passages and citations.
3. Use the same model, prompt, seed and generation limits. Score reference facts and record whether each fact is supported by the returned evidence. A correct guess cannot demonstrate retrieval success.
4. Compare per-question input and output tokens from model usage. Count new misses, corrections, regressions and cost increases separately. For agent tests include retries and every tool turn.
5. Keep the held-out sources untouched until the change is frozen. If a failure informs a fix, move that example to validation and reserve fresh sources.

### Example from the 98-question local replay

| Set | Reference facts before | After | Model tokens before | After |
|---|---:|---:|---:|---:|
| Original 78 questions | 151/156 | 156/156 | 21,399 | 20,854 |
| 10 validation questions | 15/20 | 20/20 | 2,776 | 2,324 |
| 10 held-out questions | 14/20 | 14/20 | 2,892 | 2,892 |

This replay used Qwen3-8B Q4_K_M and two manually graded facts per answer. Each question used one retrieval and one generation. Counts exclude indexing and autonomous agent loops. The public Apache Kafka Confluence pages were replayed from snapshots through space sync. No individual token count increased. Held-out evidence was unchanged, so this sample shows no gain on unseen documents. The table measures answer agreement. Some correct answers lacked support in the retrieved text.

## Test automatic feedback

Run the learning tests and the document integration test above.

```sh
cargo test -p infigraph-mcp --lib memory_context::learning
```

Use disposable MCP homes with identical graph snapshots. Run a control with `INFIGRAPH_LM2_LEARNING=off`. Run the default twice with the same home and project path, restarting MCP between passes. Keep other caches and session state equivalent. Compare returned evidence, actual model usage, and the `requests`, `inspected`, `applied` and `revoked` counters described in [automatic learning](LOCAL-LEARNING.md).

- For code, choose a question where the first result is a weaker match than a later function. Inspect the function with `get_doc_context` before restarting. Include a control that skips inspection. Confirm only the inspected candidate moves up on replay.
- For documents, ask for the two members of an enum in a document with a longer discussion and a matching declaration. Check that the repeat answer cites the declaration. Include conflicting sources and verify LM2 keeps the regular result.
- Replace the declaration or edit the inspected function, update the index and repeat the query. Confirm the old evidence cannot be replayed. Repeat in a second project and verify separate state.
- Distinguish a lack of eligible trials from an improvement. Score final answers independently and report familiar and unseen sources separately. Inspect any increase in prompt or completion tokens.

See [LM2 retrieval](LM2-RETRIEVAL.md) for source selection and [group dependencies](GROUP-DEPENDENCIES.md) for traversal tests.
