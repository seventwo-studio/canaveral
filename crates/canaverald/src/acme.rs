//! ACME I/O for the certificate order driver. The caller owns committed
//! intent, wrapping keys, challenge acknowledgements and retry scheduling.

use canaveral_domain::canonical_hostname;
use instant_acme::{
    Account, AuthorizationStatus, ChallengeType, Identifier, Key, LetsEncrypt, NewOrder, Order,
    OrderStatus,
};
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use std::fmt;
use std::future::Future;
use std::time::Duration;
use zeroize::{Zeroize, Zeroizing};

mod challenge_control;
mod custody;
mod worker;
pub use custody::{CheckedWrappingKey, WrappingKey};
pub use worker::run_hostname_orders;
mod transport;
pub use challenge_control::validate_published_challenge;

const OPERATION_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_LOCATOR_BYTES: usize = 2048;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Directory {
    #[default]
    Production,
    Staging,
}

impl Directory {
    pub fn from_url(url: &str) -> Result<Self, AuthorityError> {
        match url {
            url if url == Self::Production.url() => Ok(Self::Production),
            url if url == Self::Staging.url() => Ok(Self::Staging),
            _ => Err(AuthorityError::DirectoryDenied),
        }
    }

    pub fn url(self) -> &'static str {
        match self {
            Self::Production => LetsEncrypt::Production.url(),
            Self::Staging => LetsEncrypt::Staging.url(),
        }
    }

    fn allows(self, uri: &hyper::Uri) -> bool {
        let directory = self
            .url()
            .parse::<hyper::Uri>()
            .expect("built-in ACME directory");
        uri.scheme() == directory.scheme() && uri.authority() == directory.authority()
    }

    fn check_locator(self, locator: &str) -> Result<(), AuthorityError> {
        if locator.len() > MAX_LOCATOR_BYTES
            || !locator
                .parse::<hyper::Uri>()
                .is_ok_and(|uri| self.allows(&uri))
        {
            return Err(AuthorityError::InvalidLocator);
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AuthorityError {
    DirectoryDenied,
    TermsNotAccepted,
    InvalidAccountKey,
    InvalidPrivateKey,
    InvalidLocator,
    InvalidHostname,
    InvalidAuthorization,
    InvalidChallenge,
    ChallengeNotAcknowledged,
    ChallengeTimedOut,
    InvalidCsr,
    InvalidCertificate,
    Rejected,
    WrappingKeyUnavailable(canaveral_domain::HostnameWrappingKeyIssue),
    Unavailable,
    /// An effect may have reached the authority. Reconcile before retrying.
    Uncertain,
}

impl fmt::Display for AuthorityError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::DirectoryDenied => "ACME directory is outside the configured trust policy",
            Self::TermsNotAccepted => "ACME terms must be accepted before registration",
            Self::InvalidAccountKey => "ACME account key is invalid",
            Self::InvalidPrivateKey => "ACME certificate key is invalid",
            Self::InvalidLocator => "ACME resource URL is invalid",
            Self::InvalidHostname => "ACME requires an exact canonical hostname",
            Self::InvalidAuthorization => "ACME authorization does not cover the exact hostname",
            Self::InvalidChallenge => "ACME HTTP-01 challenge is invalid",
            Self::ChallengeNotAcknowledged => {
                "ACME challenge has not been acknowledged by all advertised nodes"
            }
            Self::ChallengeTimedOut => "ACME challenge acknowledgement timed out",
            Self::InvalidCsr => "ACME certificate request is invalid",
            Self::InvalidCertificate => "ACME certificate chain is invalid",
            Self::Rejected => "ACME operation was rejected",
            Self::WrappingKeyUnavailable(canaveral_domain::HostnameWrappingKeyIssue::Missing) => {
                "hostname wrapping key is missing"
            }
            Self::WrappingKeyUnavailable(canaveral_domain::HostnameWrappingKeyIssue::Mismatch) => {
                "hostname wrapping key does not match the installation"
            }
            Self::Unavailable => "ACME authority is unavailable",
            Self::Uncertain => "ACME operation outcome is uncertain",
        })
    }
}

impl std::error::Error for AuthorityError {}

/// Private PKCS#8 material intended for the wrapping layer. It has no
/// serialization, formatting or cloning implementation.
pub struct AccountKey(Zeroizing<Vec<u8>>);

impl AccountKey {
    pub fn generate() -> Result<Self, AuthorityError> {
        let (_, mut der) = Key::generate_pkcs8().map_err(|_| AuthorityError::InvalidAccountKey)?;
        let key = Self(Zeroizing::new(der.secret_pkcs8_der().to_vec()));
        der.zeroize();
        Ok(key)
    }

    pub fn from_pkcs8(bytes: Zeroizing<Vec<u8>>) -> Result<Self, AuthorityError> {
        let key = Self(bytes);
        Key::from_pkcs8_der(PrivatePkcs8KeyDer::from(key.pkcs8()))
            .map_err(|_| AuthorityError::InvalidAccountKey)?;
        Ok(key)
    }

    /// Borrow explicitly for authenticated encryption or account setup.
    pub fn pkcs8(&self) -> &[u8] {
        &self.0
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Phase {
    Pending,
    Ready,
    Processing,
    Valid,
    Invalid,
}

impl From<OrderStatus> for Phase {
    fn from(value: OrderStatus) -> Self {
        match value {
            OrderStatus::Pending => Self::Pending,
            OrderStatus::Ready => Self::Ready,
            OrderStatus::Processing => Self::Processing,
            OrderStatus::Valid => Self::Valid,
            OrderStatus::Invalid => Self::Invalid,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OrderLocator(String);

impl OrderLocator {
    pub fn from_stored(directory: Directory, url: String) -> Result<Self, AuthorityError> {
        directory.check_locator(&url)?;
        Ok(Self(url))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

pub use canaveral_domain::HostnameChallengeResponse as Http01;

pub struct Observation {
    pub phase: Phase,
    pub challenge: Option<Http01>,
}

/// A CSR generated for a single exact name. The private key stays with the
/// caller so it can be sealed before any finalisation request.
pub struct CertificateRequest {
    hostname: String,
    der: Vec<u8>,
}

impl CertificateRequest {
    pub fn new(hostname: &str, key: &rcgen::KeyPair) -> Result<Self, AuthorityError> {
        exact_hostname(hostname)?;
        let mut params = rcgen::CertificateParams::new(vec![hostname.to_owned()])
            .map_err(|_| AuthorityError::InvalidCsr)?;
        params.distinguished_name = rcgen::DistinguishedName::new();
        let csr = params
            .serialize_request(key)
            .map_err(|_| AuthorityError::InvalidCsr)?;
        Ok(Self {
            hostname: hostname.into(),
            der: csr.der().to_vec(),
        })
    }

    pub fn as_der(&self) -> &[u8] {
        &self.der
    }
}

pub trait OrderAuthority: Send + Sync {
    fn new_order(
        &self,
        hostname: &str,
    ) -> impl Future<Output = Result<OrderLocator, AuthorityError>> + Send;
    fn inspect(
        &self,
        order: &OrderLocator,
        hostname: &str,
    ) -> impl Future<Output = Result<Observation, AuthorityError>> + Send;
    /// Await authorization immediately before sending validation to the CA.
    fn validate(
        &self,
        order: &OrderLocator,
        hostname: &str,
        challenge: &Http01,
        authorize: impl Future<Output = Result<(), AuthorityError>> + Send,
    ) -> impl Future<Output = Result<(), AuthorityError>> + Send;
    fn finalise(
        &self,
        order: &OrderLocator,
        request: &CertificateRequest,
        authorize: impl Future<Output = Result<(), AuthorityError>> + Send,
    ) -> impl Future<Output = Result<Phase, AuthorityError>> + Send;
    fn download(
        &self,
        order: &OrderLocator,
        hostname: &str,
    ) -> impl Future<Output = Result<Option<String>, AuthorityError>> + Send;
}

pub struct AcmeAuthority {
    directory: Directory,
    account: Account,
}

impl AcmeAuthority {
    /// Register using the caller's previously sealed key. Retrying registration
    /// with the same key recovers the account for that key.
    pub async fn register(
        directory: Directory,
        key: AccountKey,
        agree_to_terms: bool,
    ) -> Result<Self, AuthorityError> {
        Self::register_with_http(
            directory,
            key,
            agree_to_terms,
            Box::new(transport::Client::new(directory)?),
        )
        .await
    }

    async fn register_with_http(
        directory: Directory,
        mut key: AccountKey,
        agree_to_terms: bool,
        http: Box<dyn instant_acme::HttpClient>,
    ) -> Result<Self, AuthorityError> {
        if !agree_to_terms {
            return Err(AuthorityError::TermsNotAccepted);
        }
        let signing_key = Key::from_pkcs8_der(PrivatePkcs8KeyDer::from(key.pkcs8()))
            .map_err(|_| AuthorityError::InvalidAccountKey)?;
        // Transfer the existing buffer into instant-acme instead of copying
        // it. Its owned credentials do not expose mutable DER to wipe.
        let pkcs8 = PrivatePkcs8KeyDer::from(std::mem::take(&mut *key.0));
        let registration = Account::builder_with_http(http).create_from_key(
            (signing_key, PrivateKeyDer::Pkcs8(pkcs8)),
            directory.url().into(),
        );
        let (account, _) = bounded(registration, AuthorityError::Uncertain).await?;
        directory.check_locator(account.id())?;
        Ok(Self { directory, account })
    }

    pub async fn restore(
        directory: Directory,
        account_id: &str,
        key: &AccountKey,
    ) -> Result<Self, AuthorityError> {
        Self::restore_with_http(
            directory,
            account_id,
            key,
            Box::new(transport::Client::new(directory)?),
        )
        .await
    }

    async fn restore_with_http(
        directory: Directory,
        account_id: &str,
        key: &AccountKey,
        http: Box<dyn instant_acme::HttpClient>,
    ) -> Result<Self, AuthorityError> {
        directory.check_locator(account_id)?;
        let restored = Account::builder_with_http(http).from_parts(
            account_id.into(),
            PrivatePkcs8KeyDer::from(key.pkcs8()),
            directory.url().into(),
        );
        let account = bounded(restored, AuthorityError::Unavailable).await?;
        Ok(Self { directory, account })
    }

    pub fn account_id(&self) -> &str {
        self.account.id()
    }

    async fn open(&self, locator: &OrderLocator, hostname: &str) -> Result<Order, AuthorityError> {
        exact_hostname(hostname)?;
        self.directory.check_locator(locator.as_str())?;
        let mut order = bounded(
            self.account.order(locator.0.clone()),
            AuthorityError::Unavailable,
        )
        .await?;
        if order.state().authorizations.len() != 1 {
            return Err(AuthorityError::InvalidAuthorization);
        }
        let mut auths = order.authorizations();
        let authorization = bounded(
            async { auths.next().await.transpose() },
            AuthorityError::Unavailable,
        )
        .await?
        .ok_or(AuthorityError::InvalidAuthorization)?;
        let identifier = authorization.identifier();
        if identifier.wildcard || identifier.identifier != &Identifier::Dns(hostname.into()) {
            return Err(AuthorityError::InvalidAuthorization);
        }
        Ok(order)
    }
}

impl OrderAuthority for AcmeAuthority {
    async fn new_order(&self, hostname: &str) -> Result<OrderLocator, AuthorityError> {
        exact_hostname(hostname)?;
        let identifiers = [Identifier::Dns(hostname.into())];
        let request = NewOrder::new(&identifiers);
        // Keep the locator even if later authorization retrieval fails.
        let order = order_post(self.account.new_order(&request), definitive_create_refusal).await?;
        OrderLocator::from_stored(self.directory, order.url().into())
            .map_err(|_| AuthorityError::Uncertain)
    }

    async fn inspect(
        &self,
        locator: &OrderLocator,
        hostname: &str,
    ) -> Result<Observation, AuthorityError> {
        let mut order = self.open(locator, hostname).await?;
        let phase = order.state().status.into();
        let challenge = if phase == Phase::Pending {
            let mut auths = order.authorizations();
            let mut authorization = bounded(
                async { auths.next().await.transpose() },
                AuthorityError::Unavailable,
            )
            .await?
            .ok_or(AuthorityError::InvalidAuthorization)?;
            match authorization.status {
                AuthorizationStatus::Valid => None,
                AuthorizationStatus::Pending => {
                    let handle = authorization
                        .challenge(ChallengeType::Http01)
                        .ok_or(AuthorityError::InvalidChallenge)?;
                    Some(
                        Http01::new(
                            handle.token.clone(),
                            handle.key_authorization().as_str().into(),
                        )
                        .ok_or(AuthorityError::InvalidChallenge)?,
                    )
                }
                _ => return Err(AuthorityError::Rejected),
            }
        } else {
            None
        };
        Ok(Observation { phase, challenge })
    }

    async fn validate(
        &self,
        locator: &OrderLocator,
        hostname: &str,
        challenge: &Http01,
        authorize: impl Future<Output = Result<(), AuthorityError>> + Send,
    ) -> Result<(), AuthorityError> {
        let mut order = self.open(locator, hostname).await?;
        if order.state().status == OrderStatus::Invalid {
            return Err(AuthorityError::Rejected);
        }
        if order.state().status != OrderStatus::Pending {
            return authorize.await;
        }
        let mut auths = order.authorizations();
        let mut authorization = bounded(
            async { auths.next().await.transpose() },
            AuthorityError::Unavailable,
        )
        .await?
        .ok_or(AuthorityError::InvalidAuthorization)?;
        match authorization.status {
            AuthorizationStatus::Valid => return authorize.await,
            AuthorizationStatus::Pending => {}
            _ => return Err(AuthorityError::Rejected),
        }
        let mut handle = authorization
            .challenge(ChallengeType::Http01)
            .ok_or(AuthorityError::InvalidChallenge)?;
        if handle.token != challenge.token()
            || handle.key_authorization().as_str() != challenge.key_authorization()
        {
            return Err(AuthorityError::InvalidChallenge);
        }
        use instant_acme::ChallengeStatus;
        match handle.status {
            ChallengeStatus::Invalid => Err(AuthorityError::Rejected),
            ChallengeStatus::Valid | ChallengeStatus::Processing => authorize.await,
            ChallengeStatus::Pending => {
                authorize.await?;
                order_post(handle.set_ready(), definitive_order_refusal).await
            }
        }
    }

    async fn finalise(
        &self,
        locator: &OrderLocator,
        request: &CertificateRequest,
        authorize: impl Future<Output = Result<(), AuthorityError>> + Send,
    ) -> Result<Phase, AuthorityError> {
        // Always query the existing order before sending a CSR, including after
        // a lost reply. Pending is not ready. Processing and valid need no POST.
        let mut order = self.open(locator, &request.hostname).await?;
        match order.state().status {
            OrderStatus::Ready => {
                authorize.await?;
                order_post(
                    order.finalize_csr(request.as_der()),
                    definitive_order_refusal,
                )
                .await?;
                Ok(order.state().status.into())
            }
            OrderStatus::Invalid => Err(AuthorityError::Rejected),
            phase => Ok(phase.into()),
        }
    }

    async fn download(
        &self,
        locator: &OrderLocator,
        hostname: &str,
    ) -> Result<Option<String>, AuthorityError> {
        let mut order = self.open(locator, hostname).await?;
        match order.state().status {
            OrderStatus::Invalid => Err(AuthorityError::Rejected),
            OrderStatus::Valid => {
                let certificate = bounded(order.certificate(), AuthorityError::Unavailable)
                    .await?
                    .ok_or(AuthorityError::InvalidCertificate)?;
                check_chain(&certificate, hostname)?;
                Ok(Some(certificate))
            }
            _ => Ok(None),
        }
    }
}

fn exact_hostname(hostname: &str) -> Result<(), AuthorityError> {
    if canonical_hostname(hostname).as_deref() != Ok(hostname) {
        return Err(AuthorityError::InvalidHostname);
    }
    Ok(())
}

fn definitive_create_refusal(kind: Option<&str>) -> bool {
    matches!(
        kind.and_then(|kind| kind.strip_prefix("urn:ietf:params:acme:error:")),
        Some(
            "rejectedIdentifier"
                | "unsupportedIdentifier"
                | "rateLimited"
                | "unauthorized"
                | "accountDoesNotExist"
        )
    )
}

fn definitive_order_refusal(kind: Option<&str>) -> bool {
    definitive_create_refusal(kind)
        || matches!(
            kind.and_then(|kind| kind.strip_prefix("urn:ietf:params:acme:error:")),
            Some("badCSR" | "incorrectResponse" | "malformed")
        )
}

async fn order_post<T>(
    future: impl Future<Output = Result<T, instant_acme::Error>>,
    definitive: impl FnOnce(Option<&str>) -> bool,
) -> Result<T, AuthorityError> {
    match tokio::time::timeout(OPERATION_TIMEOUT, future).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(instant_acme::Error::Api(problem))) if definitive(problem.r#type.as_deref()) => {
            Err(AuthorityError::Rejected)
        }
        _ => Err(AuthorityError::Uncertain),
    }
}

fn rejected(error: AuthorityError) -> bool {
    matches!(
        error,
        AuthorityError::Rejected
            | AuthorityError::InvalidAuthorization
            | AuthorityError::InvalidChallenge
            | AuthorityError::InvalidCertificate
    )
}

async fn bounded<T>(
    future: impl Future<Output = Result<T, instant_acme::Error>>,
    failure: AuthorityError,
) -> Result<T, AuthorityError> {
    tokio::time::timeout(OPERATION_TIMEOUT, future)
        .await
        .map_err(|_| failure)?
        .map_err(|_| failure)
}

fn check_chain(mut chain: &str, hostname: &str) -> Result<(), AuthorityError> {
    use x509_parser::{extensions::GeneralName, parse_x509_certificate, pem::parse_x509_pem};
    let invalid = AuthorityError::InvalidCertificate;
    let mut leaf = true;
    while !chain.trim_start().is_empty() {
        chain = chain.trim_start();
        if !chain.starts_with("-----BEGIN CERTIFICATE-----") {
            return Err(invalid);
        }
        let (rest, pem) = parse_x509_pem(chain.as_bytes()).map_err(|_| invalid)?;
        if pem.label != "CERTIFICATE" {
            return Err(invalid);
        }
        let (remaining, certificate) =
            parse_x509_certificate(&pem.contents).map_err(|_| invalid)?;
        if !remaining.is_empty() {
            return Err(invalid);
        }
        if leaf {
            let san = certificate
                .subject_alternative_name()
                .map_err(|_| invalid)?
                .ok_or(invalid)?;
            if san.value.general_names.as_slice() != [GeneralName::DNSName(hostname)] {
                return Err(invalid);
            }
            leaf = false;
        }
        chain = std::str::from_utf8(rest).map_err(|_| invalid)?;
    }
    if leaf {
        Err(invalid)
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests;
