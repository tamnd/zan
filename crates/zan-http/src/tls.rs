//! The root certificates.
//!
//! macOS and Windows use the certificate store of the operating system
//! through `rustls-platform-verifier`. Linux uses the bundled Mozilla roots,
//! because many containers have no certificate store. `--native-tls` makes
//! Linux use the store of the system too. `--cert` or `SSL_CERT_FILE` adds
//! the certificates in a PEM file in both cases.

use std::fs;

use reqwest::{Certificate, ClientBuilder};

use crate::config::Config;
use crate::error::{Error, ErrorKind};

pub(crate) fn configure(builder: ClientBuilder, config: &Config) -> Result<ClientBuilder, Error> {
    let mut extra = Vec::new();
    if let Some(path) = &config.cert_file {
        let setting = || {
            Error::new(
                ErrorKind::Setting {
                    name: "--cert, ZAN_CA_BUNDLE or SSL_CERT_FILE",
                    value: path.display().to_string(),
                    want: "a readable PEM file with at least one certificate",
                },
                String::new(),
            )
        };
        let pem = fs::read(path).map_err(|e| setting().with_source(e))?;
        extra = Certificate::from_pem_bundle(&pem).map_err(|e| setting().with_source(e))?;
        if extra.is_empty() {
            return Err(setting());
        }
    }
    if config.native_tls || !cfg!(target_os = "linux") {
        return Ok(builder.tls_certs_merge(extra));
    }
    let mut roots =
        Vec::with_capacity(webpki_root_certs::TLS_SERVER_ROOT_CERTS.len() + extra.len());
    for der in webpki_root_certs::TLS_SERVER_ROOT_CERTS {
        let cert = Certificate::from_der(der.as_ref())
            .map_err(|e| Error::new(ErrorKind::Setup, String::new()).with_source(e))?;
        roots.push(cert);
    }
    roots.extend(extra);
    Ok(builder.tls_certs_only(roots))
}
