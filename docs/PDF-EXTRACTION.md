# Document extraction and LM2 document context

By default every recognized repository document goes through Docling during indexing. Markdown, Word, PowerPoint, Excel, HTML, AsciiDoc, RTF and EPUB use Docling readers. RTF requires LibreOffice Writer. TXT, RST, Org, XML, XSL, XSD, SVG and PLIST use Docling's HTML reader with escaped preformatted text. This keeps literal source searchable without interpreting those formats or rendering SVG. Binary plists and non-UTF-8 literal files can fall back to native extraction.

For PDFs, automatic mode validates the physical page count with Docling and keeps native text on ordinary pages. OCR and structured table extraction run selectively. Select `docling` for structured conversion on every supported page. The mode variable retains its historical PDF name. Every mode except `native` routes non-PDF files through Docling. These settings apply to file indexing, including files discovered through links. Confluence sync parses page links and layout first, then sends Markdown through the same document worker as MCP page submissions.

## Choose a mode

Set `INFIGRAPH_PDF_MODE` for the indexing process, including any MCP server or watcher that indexes documents. Keep the setting consistent between processes. The CLI and MCP server share the document index.

| Mode | Work at index time |
|---|---|
| `native` | Use Rust extraction only. EPUB requires Docling. |
| `ocr` | Try local RapidOCR on image-bearing pages with fewer than 48 alphanumeric characters of native text. |
| `auto` (default) | Apply the OCR rule and ask Docling to reconstruct likely tables. A page needs at least three rows with numeric or hexadecimal keys, tabs or repeated spacing. Keep the current text when no table is detected. |
| `docling` | Request structured conversion on each page. Useful for tables missed by automatic detection. Check reading order on multi-column pages. |

## Provision an indexing host

Run `sh scripts/setup-pdf.sh` once with uv available on a Unix indexing host. The script installs Python dependencies and downloads models. Review their licenses before redistribution. The default paths are `~/.local/share/infigraph-pdf/venv/bin/python` and `~/.local/share/infigraph-pdf/models`. Windows uses `venv/Scripts/python.exe`. Set `INFIGRAPH_PDF_PYTHON` and `INFIGRAPH_PDF_MODELS` to existing absolute paths for a custom installation. Keep these locations outside indexed checkouts.

## Upgrade an existing index

Deploy matching CLI and MCP binaries. Remove any explicit native override to use automatic selection. The change takes effect during document indexing. Existing query results continue to use the stored chunks until then.

- For one repository, run `infigraph index-docs` in its registered root or use the MCP `index_docs` tool. For a group, run `infigraph group build NAME`. The document phase now checks hashes even when Git HEAD has not changed.
- The first pass converts existing native documents of every supported type. Subsequent passes skip matching fingerprints. The normal scan can also index changed files and remove deleted documents. No database reset is needed.
- Existing Docling indexes pick up passage ranking changes when the updated MCP server starts. Those changes alone do not require another extraction pass.
- For Confluence, run `index_confluence` for the space without a page ID filter. A missing or changed extraction fingerprint triggers a fresh fetch. The current fetch limit is 1,000 pages. Verify coverage separately for larger spaces. A conversion error leaves the previous sync cursor in place. Pages supplied only through `index_confluence_pages` need to be sent again by their source.
- Remote deployments require a remote-enabled build, a registered repository namespace, and the worker on the indexing host. Each namespace is processed separately. Both remote CLI document index commands use incremental writes. Refresh embeddings with the normal configured vector backend. In the custom service, select a released binary containing these changes when building the image. Its startup group build performs the migration.
- A conversion error keeps a previously indexed file searchable at its last successful version. A new file retains available text. The indexer logs the failure and retries on the next pass. Inspect warnings because a successful command alone does not guarantee every document converted. To revert, select `native` and run the same incremental command.

The worker runs locally, with remote inference disabled and the Hugging Face client in offline mode. The indexer launches one Python process lazily per indexing pass and serializes requests. Keep the environment and model directory available on machines that perform indexing. Queries do not need them.

Change `INFIGRAPH_PDF_REVISION` when replacing model files or packages. The cache includes file bytes, extraction mode, page format version and, in worker modes, worker source and revision. Worker inputs are limited to 64 MiB and PDF enrichment covers the first 512 pages, with a 90-second response timeout per operation and a 1 MiB response limit. A request beyond these limits follows the same failure policy. A timeout does not impose a memory ceiling. Isolate the worker appropriately for untrusted files.

## Ask for evidence

```sh
infigraph memory-context "Which retry limit applies to exports?" --sources docs --token-budget 350
infigraph memory-context "Does retry_payment follow the retry policy?" --sources code,docs --token-budget 650
```

For MCP, call `memory_context` with the same `sources` string and `token_budget`. Index the code as well for mixed queries. Existing default sources are unchanged. LM2 uses the hybrid document index and selects up to two matching passages. For structured tables it favors matching rows with header labels. PDF citations refer to the physical page in the indexed file, which may differ from a printed page number. Headings, excerpts and code share the existing estimated budget of four bytes per token. For a hard model-token limit apply the target tokenizer in the client.

When an excerpt mentions a distinctive identifier that matches a single retrieved symbol, LM2 can show its ID alongside the document location. These links are computed per query and reflect textual evidence. They do not establish that an implementation complies with a policy. Check the underlying source for ambiguous names, equations, multi-page tables and OCR-sensitive identifiers.
