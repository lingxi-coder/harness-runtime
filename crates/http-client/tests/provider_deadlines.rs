//! The host watchdog, not a hidden SDK default, owns model read deadlines.
use futures::{poll, StreamExt};
use lingxi_llm_client::{HttpRequest, Transport};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[tokio::test]
async fn provider_http_keeps_reading_past_the_sdk_default_idle_limit() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (finish, waiting) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut buf = [0; 4096];
        let received = socket.read(&mut buf).await.unwrap();
        assert!(
            received > 0,
            "client must send a request before the response"
        );
        socket
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\na")
            .await
            .unwrap();
        waiting.await.unwrap();
        socket.write_all(b"b").await.unwrap();
    });
    let mut response = http_client::provider_transport()
        .unwrap()
        .send(HttpRequest {
            http1_header_layout: None,
            method: "GET".into(),
            url,
            headers: vec![],
            body: Default::default(),
            timeout: None,
        })
        .await
        .unwrap();
    assert_eq!(response.body.next().await.unwrap().unwrap(), "a");
    tokio::time::pause();
    let next = response.body.next();
    tokio::pin!(next);
    assert!(poll!(&mut next).is_pending());
    tokio::time::advance(Duration::from_secs(301)).await;
    assert!(
        poll!(&mut next).is_pending(),
        "transport preempted the host watchdog"
    );
    tokio::time::resume();
    finish.send(()).unwrap();
    assert_eq!(next.await.unwrap().unwrap(), "b");
    server.await.unwrap();
}

/// A cold proxy tunnel or TLS handshake may outlast ten seconds. Keep the
/// connection pending until the SDK limit, unless the caller expires first.
async fn stalled_provider_handshake(request_timeout: Option<Duration>, expected: Duration) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("https://{}/v1/responses", listener.local_addr().unwrap());
    let transport = http_client::provider_transport().unwrap();
    let mut task = tokio::spawn(async move {
        transport
            .send(HttpRequest {
                http1_header_layout: None,
                method: "POST".into(),
                url,
                headers: vec![],
                body: Default::default(),
                timeout: request_timeout,
            })
            .await
    });
    let (mut socket, _) = listener.accept().await.unwrap();
    // Wait for TLS ClientHello, but never send a ServerHello.
    assert_eq!(socket.read_u8().await.unwrap(), 0x16);
    tokio::time::pause();
    assert!(
        tokio::time::timeout(expected - Duration::from_secs(1), &mut task)
            .await
            .is_err(),
        "provider connection expired before its budget"
    );
    let result = tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .expect("provider handshake must stay bounded")
        .unwrap();
    assert!(matches!(
        result,
        Err(lingxi_llm_client::protocol::LlmError::TransportTimeout { .. })
    ));
}

#[tokio::test]
async fn cold_provider_connection_keeps_sdk_connect_budget() {
    stalled_provider_handshake(None, Duration::from_secs(30)).await;
}

#[tokio::test]
async fn shorter_provider_request_deadline_still_wins() {
    stalled_provider_handshake(Some(Duration::from_secs(4)), Duration::from_secs(4)).await;
}
