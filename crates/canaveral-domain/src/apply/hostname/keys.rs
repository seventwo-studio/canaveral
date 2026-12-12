use super::*;

pub(super) fn wrapping_key(reader: &impl Reader) -> StorageResult<HostnameWrappingKeyStatus> {
    match reader.get(&RecordKey::HostnameWrappingKey)? {
        None => Ok(HostnameWrappingKeyStatus::default()),
        Some(Record::HostnameWrappingKey(status)) => Ok(status),
        _ => Err(StoreError::Corrupt),
    }
}

pub(super) fn check_wrapping_key(
    reader: &impl Reader,
    check: HostnameWrappingKeyCheck,
) -> Decision<Plan> {
    let mut status = wrapping_key(reader)?;
    status.issue = match check {
        HostnameWrappingKeyCheck::Present(tag) if status.tag.is_none() => {
            status.tag = Some(tag);
            None
        }
        HostnameWrappingKeyCheck::Present(tag) if status.tag == Some(tag) => None,
        HostnameWrappingKeyCheck::Present(_) => Some(HostnameWrappingKeyIssue::Mismatch),
        HostnameWrappingKeyCheck::Unavailable(issue) => Some(issue),
    };
    let mut plan = Plan::new(Applied::Empty);
    plan.put(
        RecordKey::HostnameWrappingKey,
        Record::HostnameWrappingKey(status),
    );
    Ok(plan)
}

pub(super) fn account(
    reader: &impl Reader,
    environment: AcmeEnvironment,
) -> StorageResult<Option<HostnameAcmeAccount>> {
    match reader.get(&RecordKey::HostnameAcmeAccount(environment))? {
        None => Ok(None),
        Some(Record::HostnameAcmeAccount(account)) => Ok(Some(*account)),
        _ => Err(StoreError::Corrupt),
    }
}

pub(super) fn update_account(
    reader: &impl Reader,
    environment: AcmeEnvironment,
    expected_revision: Version,
    update: &HostnameAcmeAccountUpdate,
) -> Decision<Plan> {
    let current = account(reader, environment)?;
    mutation::expect_version(
        current.as_ref().map_or(0, |row| row.revision),
        Some(expected_revision),
    )?;
    let account = match (current, update) {
        (None, HostnameAcmeAccountUpdate::Prepare { key }) if key.is_valid() => {
            HostnameAcmeAccount {
                revision: 1,
                key: key.clone(),
                account_id: None,
            }
        }
        (Some(mut account), HostnameAcmeAccountUpdate::Registered { account_id })
            if account.account_id.is_none() && order::valid_locator(account_id) =>
        {
            account.revision = account.revision.checked_add(1).ok_or(StoreError::Corrupt)?;
            account.account_id = Some(account_id.clone());
            account
        }
        _ => return Err(ErrorCode::HostnameOrderTransition.into()),
    };
    let mut plan = Plan::new(Applied::Empty);
    plan.put(
        RecordKey::HostnameAcmeAccount(environment),
        Record::HostnameAcmeAccount(Box::new(account)),
    );
    Ok(plan)
}

pub(super) fn material_key(claim: &HostnameClaim) -> RecordKey {
    RecordKey::HostnameCertificateMaterial(claim.route, claim.generation)
}

pub(super) fn ingress_certificate(
    reader: &impl Reader,
    identity: Identity,
    route: Object,
    generation: Version,
    identity_revision: Version,
) -> Decision<View> {
    let Identity::Node(actor) = identity else {
        return Err(ErrorCode::Forbidden.into());
    };
    let now = maintenance::clock(reader)?.at;
    let host = mutation::current_node(reader, actor)?;
    let claim = claim(reader, route)?
        .filter(|claim| claim.generation == generation)
        .ok_or(ErrorCode::NotFound)?;
    if host.cluster.identity.revision != identity_revision
        || challenge::addresses_for(reader, &claim, &host, &[443])?.is_none()
        || !claim.nodes.iter().any(|binding| {
            binding.node == actor && binding.grant_deadline.is_some_and(|until| now < until)
        })
    {
        return Err(ErrorCode::NotFound.into());
    }
    let Some(Record::HostnameCertificateMaterial(material)) = reader.get(&material_key(&claim))?
    else {
        return Err(ErrorCode::NotFound.into());
    };
    let lifetime = material.certificate.lifetime;
    if now < lifetime.not_before || now >= lifetime.expires_at {
        return Err(ErrorCode::NotFound.into());
    }
    Ok(View::HostnameIngressCertificate {
        hostname: claim.hostname,
        material,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::MemoryTransaction;

    #[test]
    fn account_registration_preserves_the_committed_key_across_retries() {
        let mut tx = MemoryTransaction::default();
        let environment = AcmeEnvironment::Staging;
        let key = WrappedHostnameKey {
            version: 1,
            nonce: [1; 12],
            ciphertext: vec![2; 48],
        };
        let prepare = HostnameAcmeAccountUpdate::Prepare { key: key.clone() };
        let registration = HostnameAcmeAccountUpdate::Registered {
            account_id: "https://example.com/account/1".into(),
        };
        let write =
            |tx: &mut MemoryTransaction, expected_revision, update: &HostnameAcmeAccountUpdate| {
                let Ok(plan) = update_account(tx, environment, expected_revision, update) else {
                    panic!("unexpected account update refusal");
                };
                for (record_key, value) in plan.writes {
                    tx.put(record_key, value).unwrap();
                }
            };
        write(&mut tx, 0, &prepare);
        assert!(matches!(
            update_account(&tx, environment, 0, &prepare),
            Err(Failure::Rejected(ErrorCode::VersionConflict))
        ));
        assert_eq!(account(&tx, AcmeEnvironment::Production).unwrap(), None);
        write(&mut tx, 1, &registration);
        let account = account(&tx, environment).unwrap().unwrap();
        assert_eq!(account.revision, 2);
        assert_eq!(account.key, key);
        assert_eq!(
            account.account_id.as_deref(),
            Some("https://example.com/account/1")
        );
        assert!(matches!(
            update_account(&tx, environment, 2, &prepare),
            Err(Failure::Rejected(ErrorCode::HostnameOrderTransition))
        ));
    }
}
