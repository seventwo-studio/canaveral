use super::PullError;
use reqwest::Certificate;
use std::sync::OnceLock;

// Load OS-owned roots directly, so SSL_CERT_FILE and SSL_CERT_DIR cannot
// select trust material for a node's registry client.
pub(super) fn system() -> Result<Vec<Certificate>, PullError> {
    static ROOTS: OnceLock<Result<Vec<Certificate>, PullError>> = OnceLock::new();
    ROOTS.get_or_init(load).clone()
}

#[cfg(target_os = "linux")]
fn load() -> Result<Vec<Certificate>, PullError> {
    for path in [
        "/etc/ssl/certs/ca-certificates.crt",
        "/etc/pki/tls/certs/ca-bundle.crt",
        "/etc/ssl/ca-bundle.pem",
        "/etc/ssl/cert.pem",
    ] {
        match std::fs::read(path) {
            Ok(pem) => {
                return checked(
                    Certificate::from_pem_bundle(&pem).map_err(|_| PullError::Transport)?,
                )
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err(PullError::Transport),
        }
    }
    Err(PullError::Transport)
}

#[cfg(target_os = "macos")]
fn load() -> Result<Vec<Certificate>, PullError> {
    use security_framework::trust_settings::{
        Domain, TrustSettings, TrustSettingsForCertificate as Trust,
    };
    // Apply the OS trust-settings precedence without the environment override
    // provided by rustls-native-certs.
    let mut anchors = std::collections::BTreeMap::new();
    for domain in [Domain::User, Domain::Admin, Domain::System] {
        let settings = TrustSettings::new(domain);
        if let Ok(certificates) = settings.iter() {
            for cert in certificates {
                anchors.entry(cert.to_der()).or_insert_with(|| {
                    settings
                        .tls_trust_settings_for_certificate(&cert)
                        .ok()
                        .is_some_and(|trust| {
                            matches!(trust, None | Some(Trust::TrustRoot | Trust::TrustAsRoot))
                        })
                });
            }
        }
    }
    let certificates = anchors
        .into_iter()
        .filter(|(_, allow)| *allow)
        .map(|(der, _)| Certificate::from_der(&der).map_err(|_| PullError::Transport))
        .collect::<Result<Vec<_>, _>>()?;
    checked(certificates)
}

fn checked(certificates: Vec<Certificate>) -> Result<Vec<Certificate>, PullError> {
    if certificates.is_empty() {
        return Err(PullError::Transport);
    }
    Ok(certificates)
}
