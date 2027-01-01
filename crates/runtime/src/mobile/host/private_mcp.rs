//! A personal Bot uses an explicitly admitted workspace and a separate,
//! device-local connection document. Missing or invalid private data must
//! never select MCP servers from the ordinary conversation or the project.
use super::{mobile_mcp_preflight, MobileConfig};
use lingxi_core::host::{McpHeaders, McpTransportSpec, Platform, SecureStorage};
use mcp::{ConfigScope, McpServerConfig};
use serde::Deserialize;
use std::collections::{BTreeMap, HashSet};
use std::path::Path;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    #[serde(rename = "mcpServers")]
    servers: BTreeMap<String, Server>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Server {
    #[serde(rename = "type")]
    transport: String,
    url: String,
    #[serde(default)]
    headers: BTreeMap<String, String>,
}

fn valid_text(text: &str) -> bool {
    !text.contains("${") && !text.chars().any(char::is_control)
}

// Use literal endpoints and headers. Commands, helpers, interpolated process
// variables, automatic grants and OAuth settings are not part of this format.
fn parse(bytes: &[u8]) -> Option<Vec<McpServerConfig>> {
    if bytes.len() > 64 * 1024 {
        return None;
    }
    let doc: Document = serde_json::from_slice(bytes).ok()?;
    if doc.servers.len() > 32 {
        return None;
    }
    doc.servers
        .into_iter()
        .map(|(name, server)| {
            if name.len() > 64
                || !name
                    .as_bytes()
                    .first()
                    .is_some_and(u8::is_ascii_alphanumeric)
                || !name
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
                || name.contains("__")
                || name.ends_with('_')
                || matches!(name.as_str(), "bots" | "lingxi-local-apps")
                || mcp::normalization::is_reserved_mcp_server_name(&name)
            {
                return None;
            }
            let url = server.url;
            let (scheme, authority) = url.split_once("://")?;
            let host = authority.split(['/', '?', '#']).next()?;
            // Keep the Bot's literal HTTP policy strict. A malformed host or
            // port accepted by an older native editor is a connection error
            // for that server only. The registry's connect_time_url_error()
            // rejects it before dialing without dropping healthy siblings.
            if !valid_text(&url)
                || url.chars().any(char::is_whitespace)
                || url.contains(['\\', '#'])
                || !(scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https"))
                || host.is_empty()
                || host.contains('@')
                || url::Url::parse(&url).is_ok_and(|parsed| parsed.port() == Some(0))
            {
                return None;
            }
            let mut headers = McpHeaders::new();
            let mut seen = HashSet::new();
            for (key, value) in server.headers {
                if key.is_empty()
                    || !key
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&c))
                    || !seen.insert(key.to_ascii_lowercase())
                    || !valid_text(&value)
                {
                    return None;
                }
                headers.insert(key, value);
            }
            let spec = match server.transport.as_str() {
                "http" => McpTransportSpec::Http {
                    url,
                    headers,
                    headers_helper: None,
                    oauth: None,
                },
                "sse" => McpTransportSpec::Sse {
                    url,
                    headers,
                    headers_helper: None,
                    oauth: None,
                },
                _ => return None,
            };
            Some(McpServerConfig {
                name,
                spec,
                scope: ConfigScope::Dynamic,
                disabled: false,
                timeout_ms: None,
                discovery_cache: Some(false),
                always_load: false,
                tools: Vec::new(),
                tool_permissions: Default::default(),
                config_error: None,
                metadata: Default::default(),
            })
        })
        .collect()
}

/// The caller resolves symlinks and maps the canonical host path back to a
/// guest path. Reject parent components even for a host-supplied boot path.
pub(super) fn contains_workspace_path(root: &Path, cwd: &Path) -> bool {
    cwd.strip_prefix(root).is_ok_and(|relative| {
        relative
            .components()
            .all(|part| matches!(part, std::path::Component::Normal(_)))
    })
}

fn account<'a>(cfg: &MobileConfig, workspace: &'a Path) -> Option<&'a str> {
    if !contains_workspace_path(workspace, cfg.logical_cwd.as_deref()?) {
        return None;
    }
    let id = workspace.parent()?.file_name()?.to_str()?;
    let expected = cfg
        .brand_runtime_profile
        .projects_guest_path()
        .join(id)
        .join("workspace");
    (uuid::Uuid::parse_str(id).ok()?.to_string() == id && workspace == expected).then_some(id)
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum LoadError {
    Transient,
    Invalid,
    Unavailable,
}

async fn load(
    cfg: &MobileConfig,
    workspace: &Path,
    storage: &dyn SecureStorage,
) -> Result<Vec<McpServerConfig>, LoadError> {
    use lingxi_core::host::SecureStorageError;
    let id = account(cfg, workspace).ok_or(LoadError::Unavailable)?;
    match storage
        .retrieve_uncached(crate::mobile::BOT_MCP_SERVICE, id)
        .await
    {
        Ok(Some(secret)) => parse(secret.expose_secret_bytes()).ok_or(LoadError::Invalid),
        Ok(None) | Err(SecureStorageError::NotFound { .. }) => Ok(Vec::new()),
        Err(SecureStorageError::BackendUnavailable(_) | SecureStorageError::Io(_)) => {
            Err(LoadError::Transient)
        }
        Err(_) => Err(LoadError::Unavailable),
    }
}

pub(super) async fn configured_servers(
    cfg: &MobileConfig,
    platform: &dyn Platform,
) -> Result<Vec<McpServerConfig>, LoadError> {
    if cfg.app_agent_host || cfg.scheduler_controller {
        return Ok(Vec::new());
    }
    let storage = platform
        .secure_storage()
        .filter(|store| store.is_encrypted());
    let servers = if let Some(workspace) = &cfg.session_mcp_workspace {
        let store = storage.as_ref().ok_or(LoadError::Unavailable)?;
        load(cfg, workspace, store.as_ref()).await?
    } else {
        mcp::load_mcp_servers(
            &cfg.cwd.join(".mcp.json"),
            &cfg.lingxi_home.join("mcp-config.json"),
            &cfg.cwd,
        )
    };
    Ok(mobile_mcp_preflight(servers, storage.is_some()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn bot_mcp_one_bad_native_endpoint_does_not_drop_the_other_servers() {
        for invalid in [
            "http://127.0.0.256",
            "https://[hello]/events",
            "https://example.test:999999/mcp",
            "http://4294967296",
            "https://bad%20host.test",
        ] {
            let doc = json!({"mcpServers": {
                "broken": {"type":"sse", "url":invalid},
                "docs": {"type":"http", "url":"https://example.test/mcp"},
            }});
            let configs = parse(doc.to_string().as_bytes()).unwrap();
            assert_eq!(configs.len(), 2);
            assert_eq!(configs[0].name, "broken");
            assert!(configs[0].connect_time_url_error().is_some());
            assert_eq!(configs[1].name, "docs");
            assert!(configs[1].connect_time_url_error().is_none());
        }
    }

    #[test]
    fn bot_mcp_only_accepts_literal_http_and_sse_servers() {
        let valid = json!({"type":"http","url":"https://docs.example/mcp","headers":{"Authorization":"Bearer abc"}});
        let data = json!({"mcpServers":{"docs":valid, "retrieval":{"type":"sse","url":"https://docs.example/sse"}}});
        let servers = parse(data.to_string().as_bytes()).unwrap();
        assert_eq!(servers.len(), 2);
        assert!(
            matches!(&servers[0].spec, McpTransportSpec::Http { headers, .. } if headers["Authorization"] == "Bearer abc")
        );
        assert!(matches!(&servers[1].spec, McpTransportSpec::Sse { .. }));
        assert!(servers
            .iter()
            .all(|s| s.scope == ConfigScope::Dynamic && s.discovery_cache == Some(false)));
        for bad in [
            json!({"type":"stdio","command":"sh"}),
            json!({"type":"http","url":"https://docs.example","headersHelper":"cmd"}),
            json!({"type":"sse","url":"file:///secret"}),
            json!({"type":"http","url":"https://login:secret@example.com"}),
            json!({"type":"http","url":"https://@example.com"}),
            json!({"type":"http","url":"http://example.com:0"}),
            json!({"type":"http","url":"https://example.com#private"}),
            json!({"type":"http","url":"https://example.com","headers":{"X":"bad\r\nheader"}}),
            json!({"type":"http","url":"https://example.com","headers":{"X":"1","x":"2"}}),
            json!({"type":"http","url":"https://example.com","headers":{"X":"${TOKEN}"}}),
            json!({"type":"http","url":"https://example.com","tools":["auto"]}),
        ] {
            let mixed = json!({"mcpServers":{"good":valid, "bad":bad}});
            assert!(parse(mixed.to_string().as_bytes()).is_none());
        }
        for name in [
            "",
            "bots",
            "lingxi-local-apps",
            "workspace",
            "computer-use",
            "a__b",
            "name_",
            "_test",
            "invalid.name",
        ] {
            assert!(parse(json!({"mcpServers":{(name):valid}}).to_string().as_bytes()).is_none());
        }
        assert!(parse(&vec![b' '; 65537]).is_none());
        let servers: BTreeMap<_, _> = (0..33)
            .map(|n| (format!("docs{n}"), valid.clone()))
            .collect();
        assert!(parse(json!({"mcpServers":servers}).to_string().as_bytes()).is_none());
    }
}
