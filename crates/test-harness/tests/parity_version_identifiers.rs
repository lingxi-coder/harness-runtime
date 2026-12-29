//! The shell and WebFetch share the host baseline. The LSP handshake
//! follows its own captured protocol revision (see client_request_response_test).
//! Verify the version advertised to a real JSON-RPC peer so comments or
//! a second, unused constant cannot satisfy this check.

/// The advertised version is a deliberate act, not a default — claude-code tells
/// servers and child processes what it is, so it may only be raised once the
/// behaviour behind it matches. Update this WITH the constant's doc block, which
/// records why each raise happened.
#[test]
fn the_advertised_version_is_the_one_the_last_sweep_verified() {
    assert_eq!(lingxi_core::host::CLAUDE_CODE_VERSION, "2.1.267");
}

#[test]
fn the_ai_agent_stamp_follows_the_oracle_template() {
    let derived = format!(
        "claude-code_{}_agent",
        lingxi_core::host::CLAUDE_CODE_VERSION.replace('.', "-")
    );
    assert_eq!(derived, "claude-code_2-1-267_agent");
}

#[test]
fn the_web_fetch_user_agent_follows_the_oracle_template() {
    let derived = format!(
        "Claude-User (claude-code/{}; +https://support.anthropic.com/)",
        lingxi_core::host::CLAUDE_CODE_VERSION
    );
    assert_eq!(
        derived,
        "Claude-User (claude-code/2.1.267; +https://support.anthropic.com/)"
    );
}

#[tokio::test]
async fn lsp_advertises_the_version_verified_for_its_handshake() {
    use jsonrpc::{Connection, InboundHandler, Request, Response};
    use serde_json::{json, Value};
    use std::sync::{Arc, OnceLock};

    #[derive(Default)]
    struct Peer(OnceLock<Value>);

    #[async_trait::async_trait]
    impl InboundHandler for Peer {
        async fn handle(&self, request: Request) -> Response {
            let params = request.params.unwrap().into_json();
            self.0.set(serde_json::from_str(&params).unwrap()).unwrap();
            Response::success(request.id, &json!({"capabilities": {}}))
        }
    }

    let (client_io, server_io) = tokio::io::duplex(65536);
    let (reader, writer) = tokio::io::split(server_io);
    let server = Connection::new_lsp(reader, writer);
    let peer = Arc::new(Peer::default());
    server.register_handler("initialize", peer.clone()).await;
    let (reader, writer) = tokio::io::split(client_io);
    let client = lsp::LspClient::new("probe".into(), Connection::new_lsp(reader, writer));
    client
        .initialize("file:///tmp/workspace", &Default::default())
        .await
        .unwrap();
    assert_eq!(peer.0.get().unwrap()["clientInfo"]["version"], "2.1.358");
}

/// The LSP handshake follows its captured wire fixture. Keep its version in
/// the shared host policy alongside the general web and agent baseline.
#[test]
fn no_version_facing_identifier_keeps_its_own_copy() {
    let version = lingxi_core::host::CLAUDE_CODE_VERSION;
    let dashed = version.replace('.', "-");
    assert!(format!("claude-code_{dashed}_agent").contains(&dashed));
    assert!(
        format!("Claude-User (claude-code/{version}; +https://support.anthropic.com/)")
            .contains(version)
    );

    let sources = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("engine root")
        .to_path_buf();
    assert_eq!(lingxi_core::host::CLAUDE_CODE_LSP_VERSION, "2.1.358");
    let lsp_client =
        std::fs::read_to_string(sources.join("lsp/src/client.rs")).expect("read lsp client");
    assert!(
        lsp_client.contains(r#""version": lingxi_core::host::CLAUDE_CODE_LSP_VERSION"#),
        "the LSP clientInfo version must derive from the shared constant, not a literal"
    );
}
