# @intuit/infigraph

npm wrapper for [infigraph](https://github.com/intuit/infigraph) — code intelligence graph with AST parsing, semantic search, knowledge graph, and MCP server.

## Install

```bash
npm install -g @intuit/infigraph
```

This downloads the pre-built native binary for your platform. Direct release archive downloads require GitHub CLI attestation verification.

## Usage

```bash
# Index a project
infigraph index

# Start MCP server
infigraph-mcp
```

## MCP Configuration

Register only the agent you want.


```bash
infigraph install --agent codex
infigraph uninstall  # unregister
```

## Corporate Network

If behind a corporate firewall, set `INFIGRAPH_MIRROR` to your internal artifact mirror:

```bash
INFIGRAPH_MIRROR=https://artifact.example.com/infigraph npm install -g @intuit/infigraph
```

## Migration from Terragraph

Review existing Terragraph settings and data before migrating manually.

## Supported Platforms

| Platform | Architecture |
|----------|-------------|
| macOS | arm64 (Apple Silicon), x64 (Intel) |
| Windows | x64 |

## License

Apache-2.0
