//! The HTTP client of a command.

use zan_cli::args::GlobalArgs;
use zan_errors::Diagnostic;

/// The settings of the HTTP client: the environment that `zan-http` reads,
/// then `--offline`, `--mirror`, `--native-tls` and `--cert`. `--cert` and
/// `ZAN_CA_BUNDLE` come before `SSL_CERT_FILE`.
pub(crate) fn config(global: &GlobalArgs) -> Result<zan_http::Config, Diagnostic> {
    let mut config = zan_http::Config::from_lookup(|name| std::env::var_os(name))
        .map_err(|e| e.to_diagnostic())?;
    config.offline = global.offline;
    config.mirrors = crate::mirror::mirrors(global)?;
    config.native_tls = global.native_tls;
    if let Some(cert) = &global.cert {
        config.cert_file = Some(cert.clone());
    }
    Ok(config)
}

/// The HTTP client for a command, with the settings of [`config`].
pub(crate) fn client(global: &GlobalArgs) -> Result<zan_http::Client, Diagnostic> {
    zan_http::Client::new(config(global)?).map_err(|e| e.to_diagnostic())
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    #[test]
    fn the_global_options_reach_the_client() {
        let cli = zan_cli::parse([
            "zan",
            "--offline",
            "--native-tls",
            "--cert",
            "corp-ca.pem",
            "toolchain",
            "list",
        ])
        .unwrap();
        let config = config(&cli.global).unwrap();
        assert!(config.offline);
        assert!(config.native_tls);
        assert_eq!(config.cert_file, Some(PathBuf::from("corp-ca.pem")));
    }

    #[test]
    fn no_options_keep_the_defaults() {
        let config = config(&GlobalArgs::default()).unwrap();
        assert!(!config.offline);
        assert!(!config.native_tls);
    }
}
