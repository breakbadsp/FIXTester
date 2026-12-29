//! Optional pure-Rust TLS (`rustls` + `ring`) listener for the embedded Web UI.
//!
//! Includes handshake timeouts, HTTP/1.1 header read timeouts (Slowloris defense),
//! transient `accept()` error resilience, and a concurrent connection cap.

use std::fs::File;
use std::io::BufReader;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use hyper_util::rt::TokioIo;
use hyper_util::server::conn::auto::Builder as HttpBuilder;
use hyper_util::service::TowerToHyperService;
use rustls::ServerConfig;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use tokio_rustls::TlsAcceptor;

use crate::{Result, invalid, logging};

const MAX_CONCURRENT_TLS_CONNS: usize = 256;
const TLS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(15);

pub fn load_tls_acceptor(cert_path: &Path, key_path: &Path) -> Result<TlsAcceptor> {
    let certs = load_certs(cert_path)?;
    let key = load_private_key(key_path)?;
    let mut config = ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|err| invalid(format!("Invalid TLS certificate or key: {err}")))?;
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(TlsAcceptor::from(Arc::new(config)))
}

fn load_certs(path: &Path) -> Result<Vec<CertificateDer<'static>>> {
    let file = File::open(path)?;
    let mut reader = BufReader::new(file);
    let certs: Vec<_> = rustls_pemfile::certs(&mut reader).collect::<std::io::Result<Vec<_>>>()?;
    if certs.is_empty() {
        return Err(invalid("No PEM certificates found in --tls-cert file."));
    }
    Ok(certs)
}

fn load_private_key(path: &Path) -> Result<PrivateKeyDer<'static>> {
    let file = File::open(path)?;
    let mut reader = BufReader::new(file);
    rustls_pemfile::private_key(&mut reader)?
        .ok_or_else(|| invalid("No private key found in --tls-key file."))
}

pub async fn serve_tls(
    listener: TcpListener,
    acceptor: TlsAcceptor,
    app: Router,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) -> Result<()> {
    let limiter = Arc::new(Semaphore::new(MAX_CONCURRENT_TLS_CONNS));
    loop {
        let stream = tokio::select! {
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    break;
                }
                continue;
            }
            accepted = listener.accept() => {
                match accepted {
                    Ok((stream, _)) => stream,
                    Err(err) => {
                        tracing::warn!(target: logging::WEB, "Cannot accept a TLS connection: {err}");
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        continue;
                    }
                }
            }
        };
        let Ok(permit) = Arc::clone(&limiter).try_acquire_owned() else {
            tracing::debug!(target: logging::WEB, "TLS connection dropped: the limit is reached");
            drop(stream);
            continue;
        };
        let acceptor = acceptor.clone();
        let service = TowerToHyperService::new(app.clone());
        tokio::spawn(async move {
            let _permit = permit;
            let Ok(Ok(tls_stream)) =
                tokio::time::timeout(TLS_HANDSHAKE_TIMEOUT, acceptor.accept(stream)).await
            else {
                tracing::debug!(target: logging::WEB, "A TLS handshake failed or timed out");
                return;
            };
            let io = TokioIo::new(tls_stream);
            let mut builder = HttpBuilder::new(hyper_util::rt::TokioExecutor::new());
            builder.http1().header_read_timeout(HEADER_READ_TIMEOUT);
            let _ = builder.serve_connection(io, service).await;
        });
    }
    Ok(())
}
