---
layout: default
title: Cross-repository dependencies
---

# Trace HTTP, MCP and Kafka dependencies

Use a repository group when the caller and provider live in different projects. Infigraph can infer associations from indexed symbols and available source. A group does not require a hand-maintained list of endpoints, tools or topics.

## Set up a local group

From the parent of two already indexed checkouts named `client` and `server`, run the following once for a new group.

```sh
infigraph group create workspace
infigraph group add workspace client
infigraph group add workspace server
infigraph group deps workspace
```

Use the same registry and home directory for the CLI and MCP server. Add any intermediary repository to the group before checking multi-hop impact. Use `infigraph group index workspace` to refresh project indexes after source changes. The MCP equivalent of the summary is `group_deps` with `group_name` set to `workspace`.

## What counts as evidence?

| Kind | Client or publisher | Provider or consumer | Common reason for a missing link |
|---|---|---|---|
| HTTP | TypeScript client calls with a method and path | Go route registration, supported forwarding helpers or static Flask endpoints | Conflicting operation IDs, verb mismatch or ambiguous handlers |
| MCP | Python `call_tool`, JavaScript or TypeScript `callTool`, supported JSON-RPC wrappers | Indexed tool registration with an exact tool name | Two providers expose the name and the transport cannot disambiguate them |
| Kafka | A supported Python or KafkaJS producer publishes a static topic | A supported Python or KafkaJS consumer subscribes to that topic | The topic is built at runtime or known broker sets are disjoint |

For Go helper examples, optional project overrides and test exclusions, see [HTTP route linking](GROUP-API-LINKS.md).

### TypeScript fetch and Flask

For a call such as ``fetch(`${apiUrl}/items`, {method: "POST"})``, the overlay matches `POST /items` to a handler decorated with `@app.post("/items")`. The initial variable can be `apiUrl`, `api_url`, `baseUrl` or `base_url`, ignoring case. Treat it as an origin only. If it includes a path prefix at runtime, verify the deployed route separately.

The Python detector recognizes direct Flask imports and verb decorators on a Flask app or on a Blueprint with an unprefixed registration in the same scope. It skips dynamic routes, Flask path converters and ambiguous handlers. Run `infigraph index` in the affected provider to expose handlers nested inside an app factory. The changed Python extraction query invalidates older Python entries automatically during indexing. Use `group deps` or MCP `group_deps` to check associations. A matching method and path alone cannot verify payload fields.

### MCP server identity

A client can use several servers. Infigraph follows supported client connections and session streams at the call site. It can follow supported cross-file configuration references. For stdio it uses command and package evidence. For HTTP or SSE it compares scheme, host, port and path with declared endpoints. Query strings, fragments and trailing slashes do not distinguish providers.

If two servers register `lookup`, check which transport the calling client uses. A runtime override can differ from the checked-in default. Infigraph does not start the server or contact the endpoint to disambiguate it. A JSON-RPC call alone cannot establish an MCP dependency.

Older JS and TS indexes may need a one-time `infigraph index --full` in the affected repository to expose inline MCP callbacks or handler factories. An anonymous callback can otherwise appear under the enclosing function.

### Kafka fan-out

The detector recognizes supported Python `confluent_kafka` and `kafka-python` calls plus JavaScript and TypeScript using KafkaJS. For KafkaJS, use a named `Kafka` import or destructured CommonJS require, a module-level `const` client created with `new Kafka(...)`, and a module-level `const` producer or consumer. The detector follows `send({topic: ...})` and `subscribe({topic: ...})` with a single literal topic or a module-level string constant. It skips runtime topic expressions and subscriptions using an array of topics.

The link points to the enclosing named function when available. An anonymous JavaScript callback can instead point to its indexed producer or consumer variable. A top-level Python `consumer = KafkaConsumer(...)` links to that variable. Treat these as evidence of a shared topic. They do not establish which fields were sent or read.

Consider a publisher in Orders, two subscribers in Audit and Relay, and another subscription in Delivery.

```text
Orders.publish  -- orders.v1 --> Audit.start
Orders.publish  -- orders.v1 --> Relay.relay
Relay.relay     -- ship.v1   --> Delivery.deliver
```

Expect three inferred links. A subscription is attached to its enclosing symbol. The graph cannot determine actual delivery, partition assignment or which consumer group member receives a message. This example needs no live broker.

## Verify both directions

1. Find each symbol with `search` in its own checkout. Use the exact returned ID and project path.
2. Call `trace_callees` on the publisher or client. Check the target repository, function and operation.
3. Call `trace_callers` on the provider or subscriber. Check the reverse association.
4. Call `transitive_impact` on the provider with `depth` set to 2 or 3. In the example, Delivery reaches Relay and then Orders. An intervening local helper adds a hop.

For the example, the arguments to `transitive_impact` would look like this if the indexed ID is `events.py::deliver`.

```json
{"path":"/work/delivery","symbol_id":"events.py::deliver","depth":2}
```

## Refresh and troubleshooting

Local queries can refresh inferred links on demand. If a symbol was added, moved or renamed, first update the project graph with indexing or a running watcher. Generated snapshots are disposable. Do not edit them to add or delete dependencies. An inferred association can appear in traversal results without a persisted `CALLS_SERVICE` edge.

For a negative test, change Audit's subscription to a different topic in a test checkout. Refresh the group and confirm that only the Audit association disappears. Check for stale indexes, multiple matching providers and missing source checkouts before adding overrides.

Remote deployments need the relevant repository namespaces and accessible source for source-based detection. See [remote repository setup](REMOTE-MULTI-REPO.md) and [webhook refresh](WEBHOOK-REINDEX.md). The local Kafka example does not establish remote support for every detector.
