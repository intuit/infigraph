//! Package-scoped MCP transport identities. No HTTP requests are sent.
use super::{read, Set};
use serde_json::Value;
use std::{path::Path, sync::LazyLock};

pub(super) fn normalize(raw: &str) -> Option<String> {
    let raw = raw.trim();
    let (scheme, rest) = raw.split_once("://")?;
    if !(scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https"))
        || rest.starts_with('/')
        || rest.contains(['\\', '{', '}', '<', '>', '$'])
        || rest.chars().any(char::is_whitespace)
    {
        return None;
    }
    // request_url only invokes the URL parser. Keep query strings, fragments and credentials out of graph results.
    let parsed = ureq::get(raw).request_url().ok()?;
    let url = parsed.as_url();
    if !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    Some(format!(
        "{}{}",
        url.origin().ascii_serialization(),
        url.path().trim_end_matches('/')
    ))
}

fn alias(name: &str) -> &str {
    let name = name.rsplit('/').next().unwrap_or(name);
    name.strip_suffix("-mcp").unwrap_or(name)
}

pub(super) fn endpoints(root: &Path, file: &str, src: &str) -> Set<String> {
    let mut urls = Set::new();
    let Some(parent) = Path::new(file).parent() else {
        return urls;
    };
    for dir in parent.ancestors() {
        if let Some(json) = read(root, &dir.join("server.json"))
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        {
            if let Some(remotes) = json["remotes"].as_array() {
                for remote in remotes {
                    if matches!(remote["type"].as_str(), Some("streamable-http" | "sse")) {
                        urls.extend(remote["url"].as_str().and_then(normalize));
                    }
                }
            }
        }
        if !urls.is_empty() {
            return urls;
        }
        let mut names = Vec::new();
        if let Some(data) = read(root, &dir.join("package.json")) {
            if let Ok(pkg) = serde_json::from_str::<Value>(&data) {
                for field in ["name", "mcpName"] {
                    if let Some(name) = pkg[field].as_str() {
                        names.push(alias(name).to_owned());
                    }
                }
            }
        } else if let Some(data) = read(root, &dir.join("pyproject.toml")) {
            if let Ok(pkg) = data.parse::<toml::Value>() {
                if let Some(name) = pkg
                    .get("project")
                    .and_then(|p| p.get("name"))
                    .and_then(|v| v.as_str())
                {
                    names.push(alias(name).to_owned());
                }
            }
        } else if dir.as_os_str().is_empty() {
            if let Some(name) = root.file_name().and_then(|v| v.to_str()) {
                names.push(alias(name).to_owned());
            }
        } else {
            continue;
        }
        // Only accept a documented client entry naming this package. Other packages in a monorepo can expose the same tool.
        if let Some(docs) = read(root, &dir.join("README.md")) {
            // Accept an environment-table default only if the inspector example confirms it.
            for line in docs.lines() {
                let mut cells = line.split('|').map(|s| s.trim().trim_matches('`'));
                if cells.next() == Some("") && cells.next() == Some("MCP_SERVER_URL") {
                    if let Some(url) = cells.next().and_then(normalize) {
                        if docs.lines().any(|l| {
                            l.trim()
                                .strip_prefix("npx @modelcontextprotocol/inspector ")
                                .and_then(normalize)
                                .as_ref()
                                == Some(&url)
                        }) {
                            urls.insert(url);
                        }
                    }
                }
            }
            for snippet in docs.split("```json").skip(1) {
                let Some((json, _)) = snippet.split_once("```") else {
                    continue;
                };
                let Ok(config) = serde_json::from_str::<Value>(json) else {
                    continue;
                };
                if let Some(servers) = config["mcpServers"].as_object() {
                    for (name, server) in servers {
                        if names.iter().any(|n| n.eq_ignore_ascii_case(alias(name))) {
                            urls.extend(
                                server
                                    .get("url")
                                    .or_else(|| server.get("serverUrl"))
                                    .and_then(Value::as_str)
                                    .and_then(normalize),
                            );
                        }
                    }
                }
            }
        }
        break;
    }
    static DECL: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r#"(?m)^[ \t]*(?:export\s+)?(?:const\s+)?MCP_(?:SERVER|HTTP|SSE)_(?:URL|ENDPOINT)\s*=\s*['"](https?://[^'"\s]+)['"][ \t]*;?[ \t]*$"#).unwrap()
    });
    urls.extend(DECL.captures_iter(src).filter_map(|m| normalize(&m[1])));
    urls
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn transport_url_is_exact_and_safe() {
        assert_eq!(
            normalize("HTTPS://Host.EXAMPLE:443/My/mcp/?api_key=secret#fragment").as_deref(),
            Some("https://host.example/My/mcp")
        );
        assert_eq!(
            normalize("http://[::1]:8080/sse/").as_deref(),
            Some("http://[::1]:8080/sse")
        );
        for bad in [
            "https://alice:secret@host/mcp",
            "https://${host}/mcp",
            "file:///mcp",
            "https:///mcp",
        ] {
            assert!(normalize(bad).is_none());
        }
    }
    #[test]
    fn registry_overrides_unrelated_examples() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        std::fs::write(root.join("server.json"),r#"{"remotes":[{"type":"sse","url":"https://a.example/sse"},{"type":"streamable-http","url":"https://a.example/mcp"}]}"#).unwrap();
        let urls = endpoints(
            &root,
            "src/server.py",
            "MCP_SERVER_URL = 'https://unrelated.example/mcp'",
        );
        assert_eq!(
            urls,
            Set::from([
                "https://a.example/sse".into(),
                "https://a.example/mcp".into()
            ])
        );
    }
}
