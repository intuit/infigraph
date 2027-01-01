# Cross-repository HTTP callers and callees

Build the CLI and MCP server from the same checkout with `cargo build -p infigraph-cli -p infigraph-mcp`. Index your Go and TypeScript or React Native projects and add them to one group. No project configuration file is required.

For local graphs, `trace_callers`, `trace_callees` and `transitive_impact` check the group automatically on demand. The first query builds an HTTP snapshot under `~/.infigraph`. Subsequent queries compare indexed file hashes, live source modification times and sizes, and optional config metadata. A changed route or method, a deletion, or a missing cache triggers a rebuild. Group index, sync and link can still force a refresh. The sync contract count is separate from the HTTP count.

This refresh covers associations between indexed symbols. Adding, moving or renaming symbols or files requires an up-to-date project index via the watcher or indexing. No background service is required for edits to routes in existing indexed functions. Keep generated snapshots out of version control. Remote Neo4j groups are excluded.

Discovery follows Go helpers forwarding patterns into Handle or HandleFunc, scoped Gorilla routers, literal TypeScript calls such as `client.call("GET /v1/matches/{match_id}")`, and supported fetch options and template builders. Generated TypeScript operation keys supply evidence. Go test files, TypeScript test and spec files and common test directories are excluded from HTTP matching.

## MCP

Use the group registry and refreshed indexes from the same home directory as the server. For the sample, call `trace_callees` with the mobile project path and symbol ID `Matches.tsx::loadMatch`. Run `trace_callers` and `transitive_impact` with the backend path and `server.go::GetMatch`. Impact follows local callers and reverse HTTP associations breadth-first inside a group. Each local or HTTP edge costs one depth level. A visited set keyed by repository and symbol prevents cycles. For a mobile function calling a gateway whose handler calls a downstream API using `client.Call("GET /items")`, a depth of two reaches the mobile function from the downstream handler. If the gateway uses a local helper, allow another level. Callers and callees remain direct neighbors. These inferred results supplement local graph queries. They are not persisted as native CALLS_SERVICE edges.

## Inspect source evidence

Run the following from the checkout with the same home directory as the group registry.

```sh
target/debug/infigraph-api sample > result.json
target/debug/infigraph-api sample --callees 'mobile:Matches.tsx::loadMatch'
target/debug/infigraph-api sample --callers 'go-api:server.go::GetMatch'
```

Each invocation builds a local, read-only view from indexed symbols and the current sources. Each link carries the repo-qualified caller and handler, HTTP keys, source files, call and registration lines, and optional operation ID. The two filters traverse that view in opposite directions.

Matching requires the same verb. It prefers exact keys, then shared operation IDs, then matching path shapes. Conflicting IDs between the two sites block the link. Multiple best candidates are reported as ambiguous. A shared ID can associate renamed endpoints for review. A path drift warning means the request may fail at runtime. Unused means no matching call was observed in analyzed sources. Contract parameter checks compare declared names with path placeholders. Bodies, query schemas and runtime argument values are outside these checks.

Unresolved API version prefixes can yield relative paths. Verify these against deployment settings. Unsupported dynamic expressions may be skipped. Bare Go handler names are scoped to their package directory. Qualified names require a unique matching function or method in the repository. Handlers wrapped in `.APILocal(...)` are excluded from remote HTTP matches. The client resolves by name within the source file. A TypeScript declaration can supply the indexed ID when a mixin implementation has no separate symbol. Use the recorded call line to locate the implementation. No frameworks or services are started.

## Optional overrides

For nonstandard names, a project can still supply `.infigraph-api.json`. These settings describe helper conventions. Individual HTTP calls and endpoints need no manual entries.

Go example

```json
{"helpers":["route","adm"],"contracts":["contract.ts"]}
```

React Native example

```json
{"clients":["client.call"],"contracts":["contract.ts"]}
```

The helper names are exact callee expressions. The route key is the first argument and the handler is second. The client key is the first argument. Additional arguments are allowed. Generated TypeScript contracts are optional. Set `contracts` to a list of relative files whose object or type entries look like `"GET /v1/matches/{match_id}": {id: "MAT-06"; params: ["match_id"]}`. Contract files contribute declarations only. Indexing ignores test calls in `_test.go`, `.test.*`, `.spec.*`, and common test directories when constructing the overlay.

For scoped Go routers, `routers` maps a full Handle expression to its URL prefix. For example `{"routers":{"api.BaseRoutes.Emojis.Handle":"/api/v4/emoji"}}` supports a chained Methods call with one verb. For fetch-style clients, add `{"clients":["this.doFetch"],"builders":{"this.getEmojisRoute":"/api/v4/emoji"},"query_builders":["buildQueryString"]}`. The method must be literal in the options object. Explicit builder prefixes can supplement inference. Each simple interpolated identifier represents one path segment.
