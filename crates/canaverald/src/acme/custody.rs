use super::*;
use canaveral_domain::{
    AcmeEnvironment, Actor, Applied, Command, CommandV2, ErrorCode, HostnameAcmeAccountUpdate,
    HostnameCertificateLifetime, HostnameCertificateMaterial, HostnameClaim, HostnameOrderUpdate,
    HostnameQuery, HostnameWrappingKeyCheck, HostnameWrappingKeyIssue, HostnameWrappingKeyStatus,
    Mutation, Outcome, Query, QueryKind, Store, View, WrappedHostnameKey, MAX_HOSTNAME_CHAIN_BYTES,
    MAX_HOSTNAME_PRIVATE_KEY_BYTES,
};
use canaveral_store::{replication::LeaderCommandAuthority, SqliteStore};
use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, CHACHA20_POLY1305};
use uuid::Uuid;

/// Kept outside the control database and its snapshots.
pub struct WrappingKey {
    cipher: LessSafeKey,
    check_tag: [u8; 32],
}

/// A local key whose check tag matches the installation's write-once record.
pub struct CheckedWrappingKey<'a> {
    key: &'a WrappingKey,
    installation: Uuid,
}

impl WrappingKey {
    pub fn from_bytes(bytes: &Zeroizing<[u8; 32]>) -> Self {
        let cipher = LessSafeKey::new(
            UnboundKey::new(&CHACHA20_POLY1305, &bytes[..]).expect("fixed wrapping key length"),
        );
        let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, &bytes[..]);
        let tag = ring::hmac::sign(&key, b"canaveral-hostname-wrapping-key-check-v1");
        Self {
            cipher,
            check_tag: tag.as_ref().try_into().expect("fixed HMAC length"),
        }
    }

    pub async fn check(
        &self,
        store: &SqliteStore,
    ) -> Result<CheckedWrappingKey<'_>, AuthorityError> {
        self.checked(
            store.identity().installation_id,
            wrapping_key_status(store).await?,
        )
    }

    fn checked(
        &self,
        installation: Uuid,
        status: HostnameWrappingKeyStatus,
    ) -> Result<CheckedWrappingKey<'_>, AuthorityError> {
        match status.tag {
            Some(tag) if tag == self.check_tag => Ok(CheckedWrappingKey {
                key: self,
                installation,
            }),
            Some(_) => Err(AuthorityError::WrappingKeyUnavailable(
                HostnameWrappingKeyIssue::Mismatch,
            )),
            None => Err(AuthorityError::WrappingKeyUnavailable(
                status.issue.unwrap_or(HostnameWrappingKeyIssue::Missing),
            )),
        }
    }

    pub async fn check_or_register(
        &self,
        store: &SqliteStore,
        leader: LeaderCommandAuthority,
    ) -> Result<CheckedWrappingKey<'_>, AuthorityError> {
        let current = wrapping_key_status(store).await?;
        if current.tag.is_none() {
            // An installation from before the tag was stored may already
            // have sealed accounts. Prove the key can open both environments
            // before allowing it to initialise the tag.
            for environment in [AcmeEnvironment::Production, AcmeEnvironment::Staging] {
                if let Some(account) = read_account(store, environment).await? {
                    let aad = account_aad(store.identity().installation_id, environment);
                    if self.open(&aad, &account.key).is_err() {
                        let issue = HostnameWrappingKeyIssue::Mismatch;
                        if current.issue != Some(issue) {
                            commit_key_check(
                                store,
                                leader,
                                HostnameWrappingKeyCheck::Unavailable(issue),
                            )
                            .await?;
                        }
                        return Err(AuthorityError::WrappingKeyUnavailable(issue));
                    }
                }
            }
        }
        let expected_issue = current
            .tag
            .filter(|tag| *tag != self.check_tag)
            .map(|_| HostnameWrappingKeyIssue::Mismatch);
        if current.tag.is_none() || current.issue != expected_issue {
            commit_key_check(
                store,
                leader,
                HostnameWrappingKeyCheck::Present(self.check_tag),
            )
            .await?;
            return self.check(store).await;
        }
        self.checked(store.identity().installation_id, current)
    }

    fn seal(
        &self,
        identity: &[u8],
        plaintext: &[u8],
    ) -> Result<WrappedHostnameKey, AuthorityError> {
        if plaintext.is_empty() || plaintext.len() > MAX_HOSTNAME_PRIVATE_KEY_BYTES {
            return Err(AuthorityError::InvalidPrivateKey);
        }
        let mut nonce = [0; 12];
        getrandom::fill(&mut nonce).map_err(|_| AuthorityError::Unavailable)?;
        let mut ciphertext = Zeroizing::new(plaintext.to_vec());
        self.cipher
            .seal_in_place_append_tag(
                Nonce::assume_unique_for_key(nonce),
                Aad::from(identity),
                &mut *ciphertext,
            )
            .map_err(|_| AuthorityError::InvalidPrivateKey)?;
        Ok(WrappedHostnameKey {
            version: 1,
            nonce,
            ciphertext: std::mem::take(&mut *ciphertext),
        })
    }

    fn open(
        &self,
        identity: &[u8],
        wrapped: &WrappedHostnameKey,
    ) -> Result<Zeroizing<Vec<u8>>, AuthorityError> {
        if !wrapped.is_valid() {
            return Err(AuthorityError::InvalidPrivateKey);
        }
        let mut bytes = Zeroizing::new(wrapped.ciphertext.clone());
        let length = self
            .cipher
            .open_in_place(
                Nonce::assume_unique_for_key(wrapped.nonce),
                Aad::from(identity),
                &mut bytes,
            )
            .map_err(|_| AuthorityError::InvalidPrivateKey)?
            .len();
        bytes[length..].zeroize();
        bytes.truncate(length);
        Ok(bytes)
    }
}

impl CheckedWrappingKey<'_> {
    /// The caller commits this update before using the key to sign the CSR.
    /// Each attempt generates a distinct leaf key.
    pub fn prepare_finalise(
        &self,
        claim: &HostnameClaim,
        attempt_id: Uuid,
    ) -> Result<HostnameOrderUpdate, AuthorityError> {
        let (_, der) = Key::generate_pkcs8().map_err(|_| AuthorityError::InvalidPrivateKey)?;
        let key = Zeroizing::new(der);
        Ok(HostnameOrderUpdate::DispatchFinalise {
            key: self.key.seal(
                &certificate_aad(
                    self.installation,
                    claim.route,
                    &claim.hostname,
                    claim.generation,
                    attempt_id,
                ),
                key.secret_pkcs8_der(),
            )?,
        })
    }

    /// Recover the same leaf key after a restart or uncertain finalisation.
    pub fn certificate_request(
        &self,
        claim: &HostnameClaim,
        order: &canaveral_domain::HostnameOrder,
    ) -> Result<CertificateRequest, AuthorityError> {
        let pkcs8 = self.key.open(
            &certificate_aad(
                self.installation,
                claim.route,
                &claim.hostname,
                claim.generation,
                order.attempt_id,
            ),
            order
                .pending_key
                .as_ref()
                .ok_or(AuthorityError::InvalidPrivateKey)?,
        )?;
        let key = rcgen::KeyPair::try_from(pkcs8.as_slice())
            .map_err(|_| AuthorityError::InvalidPrivateKey)?;
        CertificateRequest::new(&claim.hostname, &key)
    }

    /// Check the exact hostname, key and certificate lifetime before committing.
    pub fn store_certificate(
        &self,
        claim: &HostnameClaim,
        order: &canaveral_domain::HostnameOrder,
        chain_pem: String,
    ) -> Result<HostnameOrderUpdate, AuthorityError> {
        let pkcs8 = self.key.open(
            &certificate_aad(
                self.installation,
                claim.route,
                &claim.hostname,
                claim.generation,
                order.attempt_id,
            ),
            order
                .pending_key
                .as_ref()
                .ok_or(AuthorityError::InvalidPrivateKey)?,
        )?;
        let lifetime = certificate_metadata(&chain_pem, &claim.hostname, &pkcs8)?;
        Ok(HostnameOrderUpdate::StoreCertificate {
            lifetime,
            chain_pem,
        })
    }

    /// Decryption is called only after the control store authorizes delivery.
    pub fn open_certificate(
        &self,
        route: canaveral_domain::Object,
        hostname: &str,
        generation: u64,
        material: &HostnameCertificateMaterial,
    ) -> Result<Zeroizing<Vec<u8>>, AuthorityError> {
        let pkcs8 = self.key.open(
            &certificate_aad(
                self.installation,
                route,
                hostname,
                generation,
                material.certificate.attempt_id,
            ),
            &material.key,
        )?;
        if certificate_metadata(&material.chain_pem, hostname, &pkcs8)?
            != material.certificate.lifetime
        {
            return Err(AuthorityError::InvalidCertificate);
        }
        Ok(pkcs8)
    }

    /// Commit the encrypted account key before submitting registration. A lost
    /// reply is recovered by registering again with that same committed key.
    pub async fn account(
        &self,
        store: &SqliteStore,
        directory: Directory,
        terms_accepted: bool,
    ) -> Result<AcmeAuthority, AuthorityError> {
        let unavailable = AuthorityError::Unavailable;
        if self.installation != store.identity().installation_id {
            return Err(unavailable);
        }
        let environment = match directory {
            Directory::Production => AcmeEnvironment::Production,
            Directory::Staging => AcmeEnvironment::Staging,
        };
        let leader = store
            .leader_command_authority()
            .await
            .map_err(|_| unavailable)?;
        let aad = account_aad(self.installation, environment);
        let write = async |expected_revision, update| {
            let committed = store
                .propose_leader_command(
                    leader,
                    Command::V2(CommandV2 {
                        actor: Actor::Internal,
                        at: 0,
                        operation: None,
                        if_match: None,
                        mutation: Mutation::UpdateHostnameAcmeAccount {
                            environment,
                            expected_revision,
                            update,
                        },
                    }),
                )
                .await
                .map_err(|_| unavailable)?;
            match committed.outcome {
                Outcome::V1(Applied::Empty) => Ok(()),
                Outcome::V1(Applied::Rejected(ErrorCode::VersionConflict)) => {
                    Err(AuthorityError::Uncertain)
                }
                _ => Err(unavailable),
            }
        };
        let (key, revision) = match read_account(store, environment).await? {
            Some(account) => {
                let key = AccountKey::from_pkcs8(self.key.open(&aad, &account.key)?)?;
                if let Some(account_id) = account.account_id {
                    return AcmeAuthority::restore(directory, &account_id, &key).await;
                }
                (key, account.revision)
            }
            None if terms_accepted => {
                let key = AccountKey::generate()?;
                write(
                    0,
                    HostnameAcmeAccountUpdate::Prepare {
                        key: self.key.seal(&aad, key.pkcs8())?,
                    },
                )
                .await?;
                (key, 1)
            }
            None => return Err(AuthorityError::TermsNotAccepted),
        };
        if store.leader_command_authority().await.ok() != Some(leader) {
            return Err(unavailable);
        }
        let authority = AcmeAuthority::register(directory, key, terms_accepted).await?;
        write(
            revision,
            HostnameAcmeAccountUpdate::Registered {
                account_id: authority.account_id().into(),
            },
        )
        .await?;
        Ok(authority)
    }
}

async fn read_hostname(store: &SqliteStore, query: HostnameQuery) -> Result<View, AuthorityError> {
    Ok(store
        .read(Query {
            actor: Actor::Internal,
            at: 0,
            kind: QueryKind::Hostname(query),
        })
        .await
        .map_err(|_| AuthorityError::Unavailable)?
        .map_err(|_| AuthorityError::Unavailable)?
        .value)
}

async fn read_account(
    store: &SqliteStore,
    environment: AcmeEnvironment,
) -> Result<Option<Box<canaveral_domain::HostnameAcmeAccount>>, AuthorityError> {
    match read_hostname(store, HostnameQuery::AcmeAccount { environment }).await? {
        View::HostnameAcmeAccount(account) => Ok(account),
        _ => Err(AuthorityError::Unavailable),
    }
}

async fn wrapping_key_status(
    store: &SqliteStore,
) -> Result<HostnameWrappingKeyStatus, AuthorityError> {
    match read_hostname(store, HostnameQuery::WrappingKey).await? {
        View::HostnameWrappingKey(status) => Ok(status),
        _ => Err(AuthorityError::Unavailable),
    }
}

pub(super) async fn report_missing_wrapping_key(
    store: &SqliteStore,
    leader: LeaderCommandAuthority,
) -> Result<(), AuthorityError> {
    let issue = HostnameWrappingKeyIssue::Missing;
    if wrapping_key_status(store).await?.issue != Some(issue) {
        commit_key_check(store, leader, HostnameWrappingKeyCheck::Unavailable(issue)).await?;
    }
    Ok(())
}

async fn commit_key_check(
    store: &SqliteStore,
    leader: LeaderCommandAuthority,
    check: HostnameWrappingKeyCheck,
) -> Result<(), AuthorityError> {
    let receipt = store
        .propose_leader_command(
            leader,
            Command::V2(CommandV2 {
                actor: Actor::Internal,
                at: 0,
                operation: None,
                if_match: None,
                mutation: Mutation::CheckHostnameWrappingKey { check },
            }),
        )
        .await
        .map_err(|_| AuthorityError::Unavailable)?;
    match receipt.outcome {
        Outcome::V1(Applied::Empty) => Ok(()),
        _ => Err(AuthorityError::Unavailable),
    }
}

fn certificate_aad(
    installation: Uuid,
    route: canaveral_domain::Object,
    hostname: &str,
    generation: u64,
    attempt: Uuid,
) -> Vec<u8> {
    serde_json::to_vec(&(
        "canaveral-hostname-leaf-v1",
        installation,
        route,
        hostname,
        generation,
        attempt,
    ))
    .expect("record identity")
}

fn account_aad(installation: Uuid, environment: AcmeEnvironment) -> Vec<u8> {
    serde_json::to_vec(&("canaveral-acme-account-v1", installation, environment))
        .expect("record identity")
}

fn certificate_metadata(
    chain: &str,
    hostname: &str,
    pkcs8: &[u8],
) -> Result<HostnameCertificateLifetime, AuthorityError> {
    use x509_parser::{parse_x509_certificate, pem::parse_x509_pem};
    let invalid = AuthorityError::InvalidCertificate;
    if chain.len() > MAX_HOSTNAME_CHAIN_BYTES {
        return Err(invalid);
    }
    check_chain(chain, hostname)?;
    let (_, leaf) = parse_x509_pem(chain.trim_start().as_bytes()).map_err(|_| invalid)?;
    let (_, cert) = parse_x509_certificate(&leaf.contents).map_err(|_| invalid)?;
    let key = rcgen::KeyPair::try_from(pkcs8).map_err(|_| AuthorityError::InvalidPrivateKey)?;
    use rcgen::PublicKeyData as _;
    if cert.public_key().raw != key.subject_public_key_info() {
        return Err(invalid);
    }
    Ok(HostnameCertificateLifetime {
        not_before: cert
            .validity()
            .not_before
            .timestamp()
            .try_into()
            .map_err(|_| invalid)?,
        expires_at: cert
            .validity()
            .not_after
            .timestamp()
            .try_into()
            .map_err(|_| invalid)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::{engine::general_purpose::STANDARD, Engine};
    use canaveral_domain::{Collection, HostnameCertificate, Object, PermanentKind, ProjectScope};

    #[test]
    fn wrapping_binds_the_installation_account_or_exact_certificate_record() {
        let wrapping = WrappingKey::from_bytes(&Zeroizing::new([2; 32]));
        let wrong = WrappingKey::from_bytes(&Zeroizing::new([3; 32]));
        let installation = Uuid::from_u128(1);
        let scope = ProjectScope {
            organisation_id: Uuid::from_u128(2),
            project_id: Uuid::from_u128(3),
        };
        let route = Object {
            id: Uuid::from_u128(4),
            collection: Collection::Permanent {
                project: scope,
                resource_kind: PermanentKind::Route,
            },
        };
        let other_route = Object {
            collection: Collection::Permanent {
                project: ProjectScope {
                    project_id: Uuid::from_u128(5),
                    ..scope
                },
                resource_kind: PermanentKind::Route,
            },
            ..route
        };
        let attempt = Uuid::from_u128(6);
        let host = "app.example.com";
        let leaf = rcgen::KeyPair::generate().unwrap();
        let private = Zeroizing::new(leaf.serialize_der());
        let aad = certificate_aad(installation, route, host, 1, attempt);
        let key = wrapping.seal(&aad, &private).unwrap();
        let chain = rcgen::CertificateParams::new(vec![host.into()])
            .unwrap()
            .self_signed(&leaf)
            .unwrap()
            .pem();
        let unmatched = Zeroizing::new(rcgen::KeyPair::generate().unwrap().serialize_der());
        assert_eq!(
            certificate_metadata(&chain, host, &unmatched),
            Err(AuthorityError::InvalidCertificate)
        );
        let lifetime = certificate_metadata(&chain, host, &private).unwrap();
        let material = HostnameCertificateMaterial {
            certificate: HostnameCertificate {
                lifetime,
                attempt_id: attempt,
            },
            key,
            chain_pem: chain,
        };
        let checked = CheckedWrappingKey {
            key: &wrapping,
            installation,
        };
        let opened = checked.open_certificate(route, host, 1, &material).unwrap();
        assert!(opened.as_slice() == private.as_slice());
        for (wrapping, installation, route, host, generation) in [
            (&wrapping, installation, other_route, host, 1),
            (&wrapping, installation, route, "other.example.com", 1),
            (&wrapping, installation, route, host, 2),
            (&wrapping, Uuid::from_u128(8), route, host, 1),
            (&wrong, installation, route, host, 1),
        ] {
            assert!(matches!(
                (CheckedWrappingKey {
                    key: wrapping,
                    installation
                })
                .open_certificate(route, host, generation, &material),
                Err(AuthorityError::InvalidPrivateKey)
            ));
        }
        let mut moved = material.clone();
        moved.certificate.attempt_id = Uuid::from_u128(7);
        assert!(matches!(
            checked.open_certificate(route, host, 1, &moved),
            Err(AuthorityError::InvalidPrivateKey)
        ));
        let mut tampered = material.clone();
        tampered.key.ciphertext[0] ^= 1;
        assert!(matches!(
            checked.open_certificate(route, host, 1, &tampered),
            Err(AuthorityError::InvalidPrivateKey)
        ));

        let account_key = AccountKey::generate().unwrap();
        let account_id = account_aad(installation, AcmeEnvironment::Production);
        let account_wrapped = wrapping.seal(&account_id, account_key.pkcs8()).unwrap();
        assert!(wrapping.open(&account_id, &account_wrapped).is_ok());
        assert!(matches!(
            wrapping.open(
                &account_aad(installation, AcmeEnvironment::Staging),
                &account_wrapped
            ),
            Err(AuthorityError::InvalidPrivateKey)
        ));
        assert!(matches!(
            wrapping.open(&aad, &account_wrapped),
            Err(AuthorityError::InvalidPrivateKey)
        ));
        let output = [
            format!("{material:?}"),
            serde_json::to_string(&canaveral_domain::Record::HostnameCertificateMaterial(
                Box::new(material),
            ))
            .unwrap(),
            format!("{account_wrapped:?}"),
            serde_json::to_string(&account_wrapped).unwrap(),
        ];
        for secret in [private.as_slice(), account_key.pkcs8()] {
            let array = serde_json::to_string(secret).unwrap();
            let base64 = STANDARD.encode(secret);
            let debug = format!("{secret:?}");
            assert!(output.iter().all(|text| !text.contains(&array)
                && !text.contains(&base64)
                && !text.contains(&debug)));
        }
    }
}
