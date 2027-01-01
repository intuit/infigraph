---
layout: default
title: Choosing evidence with LM2
---

# Choosing evidence with LM2

Use `search` to find a symbol. Use `memory_context` when the answer needs code, neighboring calls, documents or earlier decisions together. The examples describe the current checkout. If your MCP client lacks `docs` or `token_budget`, check the running server's tool schema and build.

## Choose the source

Run the CLI from the indexed project. Replace the examples with names from that project.

```sh
infigraph memory-context "How does retry_payment reach the gateway?" --sources code
infigraph memory-context "Why did we change the retry policy?" --sources sessions
infigraph memory-context "What is the retry limit?" --sources docs --token-budget 350
infigraph memory-context "Does retry_payment enforce the retry limit?" --sources code,docs --token-budget 650
```

An MCP client can send these arguments to `memory_context`.

```json
{
  "path": "/work/payments",
  "query": "Does retry_payment enforce the documented retry limit?",
  "sources": "code,docs",
  "depth": "auto",
  "token_budget": 650
}
```

The default `sources` value is `auto`. Use an explicit list when a particular source is essential. Eligible complex MCP `search` requests can route to LM2 automatically. To keep ordinary search results, pass `auto_context: false` to `search`. A direct `memory_context` call is the simplest way to test retrieval independently of routing.

## Automatic tool selection

For an indexed symbol such as `engine.py::convert`, these MCP search questions can select a graph tool directly.

| Search question | Tool |
|---|---|
| Who calls engine.py::convert? | `trace_callers` |
| What does engine.py::convert call? | `trace_callees` |
| Explain engine.py::convert | `get_doc_context` |

These routes require a qualified ID and a matching question form. A supplied limit, token budget, search filter or opt-out keeps the existing search controls. Empty results, tool errors and responses over 4 KiB fall back to regular routing. A message saying no callers were found is an indexed result. It cannot prove that no runtime callers exist.

LM2 checks some common evidence gaps automatically. For an API question that returns Markdown headings, it can verify the named sections against the current file and use their short descriptions. If a heading moved or a named section is missing, the original ranking remains available. For questions about length bounds and calculations, it can select a matching field declaration with both bounds or a named formula. These checks operate on retrieved evidence. See [automatic learning](LOCAL-LEARNING.md) for optional Claude Code answer checks.

## Remote document retrieval

Use a server built with the `remote` feature and register each repository in a group. In Neo4j mode the MCP server indexes documents in process. It uses the registered repository namespace when searching, even on a host with no local document database.

If a previous server accidentally wrote only a local document index, run `index_docs` against the registered remote project after upgrading. Existing correctly prefixed remote chunks remain readable. Remote search requires a registered repository root.

### Existing Confluence indexes

On the next authorized space sync, a repository without a scoped cursor starts a fresh fetch into its namespace. Following syncs resume incrementally. Existing global rows stay isolated. This avoids assigning a shared page to the wrong repository. A file reindex preserves scoped pages.

The existing space fetch limit of 1,000 pages still applies. Verify page counts for larger spaces. Pages supplied directly through `index_confluence_pages` need to be supplied again for the correct repository. A search alone cannot determine who owns an older unscoped page.

## How LM2 spends the budget

- **Code.** A file anchor helps distinguish same-named methods. Depth L1 concentrates on the file, L2 adds neighbors and L3 uses broader hybrid search. Ranking considers graph neighbors, repeated results and the cost of including bodies. A compact result can omit a secondary implementation.
- **Documents.** LM2 ranks local passages inside chunks. It can keep a bound with its consequence, pair a parameter with its default, and prefer an explanation of responsibility over a configuration row. For example, a row can give the heartbeat interval while a sentence explains who sets it. If the leading passage looks incomplete, retrieval can expand from 24 to 48 candidates. Up to two passages survive selection.
- **History.** An unrestricted search that explicitly asks about past decisions can retrieve matching historical evidence. Use `sources: sessions` to search active and consolidated records directly. Results include confidence and date information. Check dates and the current code before treating an old decision as current behavior.

Omit `token_budget` for adaptive code detail. The allowance varies with body sizes, graph neighbors, close ranking scores and depth. It is a soft allowance for optional detail. A positive explicit budget bounds the estimated response at roughly four bytes per token. Large entries may be skipped. Use the model tokenizer when an exact limit matters. The example budgets are illustrative.

With learning active, unanchored requests for `code`, `docs` or `code,docs` without an explicit budget remember the first response size in bytes. The same question, sources, depth, result limit and leading evidence reuse that ceiling. LM2 drops whole trailing items when needed. Shorter replies do not lower the ceiling. Changed leading evidence starts a fresh measurement. Each project scope stores up to 256 hashed entries for 30 days. The guard does not bound model output or the cost of extra agent turns. See [local learning](LOCAL-LEARNING.md) for storage and controls.

## When evidence looks incomplete

1. Compare `sources: "docs"` with `sources: "code,docs"`. Check which side of the question is missing.
2. For a code ambiguity, supply the relative `file` path and verify the exact symbol with `get_doc_context`. For JavaScript callbacks, refresh older indexes before comparing method IDs.
3. For a document, check the cited page or heading. A matching identifier alone cannot establish compliance. OCR, flattened tables and similar field names can still mislead the model.
4. If the source is missing from the store, follow the [document and Confluence upgrade guide](PDF-EXTRACTION.md). A ranking change alone takes effect with the updated MCP server.

See [session memory](LM2.md) and [how to measure answer quality](FEATURE-VALIDATION.md).
