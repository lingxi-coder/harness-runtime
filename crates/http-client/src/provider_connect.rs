//! Recover a stalled provider connection before Hyper is given a socket.
//! A connector sees only a destination, never the model request or its body.

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use tower::{BoxError, Service, ServiceExt};

const BACKUP_AFTER: Duration = Duration::from_secs(2);

#[derive(Clone)]
pub(super) struct ProviderConnect<S>(pub(super) S);

fn interrupted_handshake(error: &BoxError) -> bool {
    let mut cause: Option<&(dyn std::error::Error + 'static)> = Some(error.as_ref());
    while let Some(err) = cause {
        if let Some(io) = err.downcast_ref::<io::Error>() {
            return matches!(
                io.kind(),
                io::ErrorKind::ConnectionReset
                    | io::ErrorKind::ConnectionAborted
                    | io::ErrorKind::BrokenPipe
                    | io::ErrorKind::UnexpectedEof
                    | io::ErrorKind::TimedOut
            );
        }
        cause = err.source();
    }
    false
}

impl<S, D> Service<D> for ProviderConnect<S>
where
    S: Service<D, Error = BoxError> + Clone + Send + 'static,
    S::Future: Send + 'static,
    S::Response: Send + 'static,
    D: Clone + Send + 'static,
{
    type Response = S::Response;
    type Error = BoxError;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, BoxError>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), BoxError>> {
        self.0.poll_ready(cx)
    }

    fn call(&mut self, destination: D) -> Self::Future {
        let spare = self.0.clone();
        let first = self.0.call(destination.clone());
        Box::pin(async move {
            tokio::pin!(first);
            // The outer connection deadline covers both attempts. A known
            // certificate, policy or authentication failure is not a retry.
            match tokio::time::timeout(BACKUP_AFTER, &mut first).await {
                Ok(Err(error)) if interrupted_handshake(&error) => {
                    tracing::info!("provider connection interrupted; opening one fresh connection");
                    return spare.oneshot(destination).await;
                }
                Ok(result) => return result,
                Err(_) => {}
            }
            // Do not abandon a slow, viable handshake. No spawned task can
            // outlive the request, and only the winning socket leaves here.
            tracing::info!("provider connection pending; opening one parallel connection");
            let second = spare.oneshot(destination);
            tokio::pin!(second);
            tokio::select! {
                biased;
                result = &mut first => match result {
                    Err(error) if interrupted_handshake(&error) => second.await,
                    other => other,
                },
                result = &mut second => match result {
                    Ok(conn) => {
                        tracing::info!("provider parallel connection ready first");
                        Ok(conn)
                    }
                    Err(_) => first.await,
                },
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tower::service_fn;

    #[tokio::test(start_paused = true)]
    async fn transient_disconnect_gets_one_retry_but_not_policy_errors() {
        for (kind, attempts) in [
            (io::ErrorKind::ConnectionReset, 2),
            (io::ErrorKind::UnexpectedEof, 2),
            (io::ErrorKind::InvalidData, 1),
            (io::ErrorKind::PermissionDenied, 1),
            (io::ErrorKind::InvalidInput, 1),
        ] {
            let count = Arc::new(AtomicUsize::new(0));
            let calls = count.clone();
            let connector = ProviderConnect(service_fn(move |()| {
                calls.fetch_add(1, Ordering::SeqCst);
                async move { Err::<(), BoxError>(io::Error::from(kind).into()) }
            }));
            assert!(connector.oneshot(()).await.is_err());
            assert_eq!(count.load(Ordering::SeqCst), attempts);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn slow_first_connection_can_still_win_if_backup_fails() {
        let calls = Arc::new(AtomicUsize::new(0));
        let count = calls.clone();
        let connector = ProviderConnect(service_fn(move |()| {
            let index = count.fetch_add(1, Ordering::SeqCst);
            async move {
                if index > 0 {
                    return Err::<_, BoxError>(
                        io::Error::from(io::ErrorKind::ConnectionReset).into(),
                    );
                }
                tokio::time::sleep(Duration::from_secs(12)).await;
                Ok(index)
            }
        }));
        assert_eq!(connector.oneshot(()).await.unwrap(), 0);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn cancellation_drops_all_pending_connections() {
        for (seconds, attempts) in [(1, 1), (5, 2)] {
            let owner = Arc::new(());
            let held = owner.clone();
            let count = Arc::new(AtomicUsize::new(0));
            let calls = count.clone();
            let connector = ProviderConnect(service_fn(move |()| {
                calls.fetch_add(1, Ordering::SeqCst);
                let guard = held.clone();
                async move {
                    std::future::pending::<()>().await;
                    Ok::<_, BoxError>(guard)
                }
            }));
            assert!(
                tokio::time::timeout(Duration::from_secs(seconds), connector.oneshot(()))
                    .await
                    .is_err()
            );
            assert_eq!(count.load(Ordering::SeqCst), attempts);
            assert_eq!(Arc::strong_count(&owner), 1);
        }
    }

    #[tokio::test]
    async fn stalled_tls_is_replaced_before_the_only_post_and_slow_response_is_not_replayed() {
        use lingxi_llm_client::{HttpRequest, Transport};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio_rustls::{
            rustls::{pki_types::PrivateKeyDer, ServerConfig},
            TlsAcceptor,
        };
        let ca_key = rcgen::KeyPair::generate().unwrap();
        let mut params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
        params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        let ca = params.self_signed(&ca_key).unwrap();
        let key = rcgen::KeyPair::generate().unwrap();
        let cert = rcgen::CertificateParams::new(vec!["127.0.0.1".to_string()])
            .unwrap()
            .signed_by(&key, &ca, &ca_key)
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let capath = dir.path().join("ca.pem");
        std::fs::write(&capath, ca.pem()).unwrap();

        let transport = crate::build_provider_transport(
            None,
            crate::tls_config::TlsSettings {
                extra_ca_certs: Some(capath),
                ..Default::default()
            },
        )
        .unwrap();
        let acceptor = TlsAcceptor::from(Arc::new(
            ServerConfig::builder()
                .with_no_client_auth()
                .with_single_cert(
                    vec![cert.der().clone()],
                    PrivateKeyDer::try_from(key.serialize_der()).unwrap(),
                )
                .unwrap(),
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("https://{}/v1/responses", listener.local_addr().unwrap());

        let server = async {
            let (mut stalled, _) = listener.accept().await.unwrap();
            assert_eq!(stalled.read_u8().await.unwrap(), 0x16);
            let (next, _) = listener.accept().await.unwrap();
            let mut tls = acceptor.accept(next).await.unwrap();
            let mut buf = Vec::new();
            while !buf.ends_with(b"\r\n\r\n") {
                assert!(buf.len() < 16384);
                buf.push(tls.read_u8().await.unwrap());
            }
            assert!(buf.starts_with(b"POST /v1/responses "));
            let mut body = [0; 4];
            tls.read_exact(&mut body).await.unwrap();
            assert_eq!(&body, b"test");
            // The losing handshake must close even while the provider is thinking.
            stalled.read_to_end(&mut Vec::new()).await.unwrap();
            assert!(tokio::time::timeout(
                BACKUP_AFTER + Duration::from_millis(100),
                listener.accept()
            )
            .await
            .is_err());
            tls.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await
                .unwrap();
        };
        let response = transport.send(HttpRequest {
            http1_header_layout: None,
            method: "POST".into(),
            url,
            headers: vec![],
            body: b"test".to_vec().into(),
            timeout: None,
        });
        let ((), result) = tokio::time::timeout(Duration::from_secs(9), async {
            tokio::join!(server, response)
        })
        .await
        .expect("stalled TLS must recover within the original deadline");
        assert_eq!(result.unwrap().status, 200);
    }
}
