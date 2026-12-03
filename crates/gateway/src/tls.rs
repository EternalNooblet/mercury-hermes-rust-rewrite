//! TLS termination for the gateway listener.
//!
//! Remote mode serves HTTPS and WSS directly; the gateway does not rely on a
//! plaintext loopback listener behind a proxy.

use anyhow::{Context, Result};
use axum_server::tls_rustls::RustlsConfig;
use std::path::PathBuf;

#[derive(Clone, Debug)]
pub struct TlsConfig {
    pub cert: PathBuf,
    pub key: PathBuf,
}

pub(crate) async fn config(config: &TlsConfig) -> Result<RustlsConfig> {
    RustlsConfig::from_pem_file(&config.cert, &config.key)
        .await
        .with_context(|| {
            format!(
                "Could not load TLS certificate {} and key {}",
                config.cert.display(),
                config.key.display()
            )
        })
}
