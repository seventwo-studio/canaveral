use super::*;
use hickory_resolver::{lookup::Lookup, proto::rr::RData, TokioResolver};
use std::{collections::BTreeSet, future::Future, pin::Pin, time::Duration};

const LOOKUP_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_TXT_RECORDS: usize = 32;
const MAX_TXT_BYTES: usize = 4096;
const LOOKUP_SLOTS: usize = 8;
const PROJECT_LOOKUP_SLOTS: usize = 2;

pub type TxtLookup<'a> =
    Pin<Box<dyn Future<Output = Result<Vec<Vec<u8>>, HostnameProofResult>> + Send + 'a>>;

/// A TXT lookup returns concatenated character strings for each exact-owner
/// record, or a stable failure without any raw DNS material.
pub trait HostnameTxtResolver: Send + Sync {
    fn lookup<'a>(&'a self, absolute_name: &'a str) -> TxtLookup<'a>;
}

pub(crate) struct SystemResolver;

impl HostnameTxtResolver for SystemResolver {
    fn lookup<'a>(&'a self, absolute_name: &'a str) -> TxtLookup<'a> {
        Box::pin(async move {
            use HostnameProofResult::*;
            let mut builder = TokioResolver::builder_tokio().map_err(|_| LookupFailed)?;
            let options = builder.options_mut();
            options.timeout = LOOKUP_TIMEOUT;
            options.attempts = 1;
            options.num_concurrent_reqs = 1;
            options.cache_size = 0;
            options.preserve_intermediates = true;
            options.edns_payload_len = MAX_TXT_BYTES as u16;
            let resolver = builder.build().map_err(|_| LookupFailed)?;
            match resolver.txt_lookup(absolute_name).await {
                Ok(answers) => exact_txt(&answers),
                Err(error) if error.is_no_records_found() => Ok(Vec::new()),
                Err(hickory_resolver::net::NetError::Timeout) => Err(LookupTimedOut),
                Err(_) => Err(LookupFailed),
            }
        })
    }
}

fn exact_txt(answers: &Lookup) -> Result<Vec<Vec<u8>>, HostnameProofResult> {
    use HostnameProofResult::*;
    if answers.answers().len() > MAX_TXT_RECORDS {
        return Err(AnswerLimitExceeded);
    }
    let mut records = Vec::new();
    let mut bytes = 0;
    for answer in answers.answers() {
        if matches!(answer.data, RData::CNAME(_)) {
            return Err(InvalidAnswer);
        }
        let RData::TXT(txt) = &answer.data else {
            continue;
        };
        // Follow-up lookups must not use a TXT record owned by an alias target.
        if answer.name != *answers.query().name() {
            return Err(InvalidAnswer);
        }
        let mut record = Vec::new();
        for chunk in &txt.txt_data {
            bytes += chunk.len();
            if bytes > MAX_TXT_BYTES {
                return Err(AnswerLimitExceeded);
            }
            record.extend_from_slice(chunk);
        }
        records.push(record);
    }
    Ok(records)
}

pub(super) struct Verifier {
    node_id: Uuid,
    resolver: Arc<dyn HostnameTxtResolver>,
    in_flight: Mutex<BTreeSet<Object>>,
}

impl Verifier {
    pub(super) fn new(node_id: Uuid, resolver: Arc<dyn HostnameTxtResolver>) -> Self {
        Self {
            node_id,
            resolver,
            in_flight: Mutex::default(),
        }
    }

    fn admit(&self, route: Object) -> Result<LookupSlot<'_>, ErrorCode> {
        let project = route
            .collection
            .project()
            .ok_or(ErrorCode::InvalidRequest)?;
        let mut routes = self.in_flight.lock().expect("hostname lookup admission");
        if routes.len() >= LOOKUP_SLOTS
            || routes
                .iter()
                .filter(|other| other.collection.project() == Some(project))
                .count()
                >= PROJECT_LOOKUP_SLOTS
            || !routes.insert(route)
        {
            return Err(ErrorCode::HostnameVerificationLimited);
        }
        Ok(LookupSlot {
            verifier: self,
            route,
        })
    }
}

struct LookupSlot<'a> {
    verifier: &'a Verifier,
    route: Object,
}

impl Drop for LookupSlot<'_> {
    fn drop(&mut self) {
        self.verifier
            .in_flight
            .lock()
            .expect("hostname lookup admission")
            .remove(&self.route);
    }
}

pub(crate) async fn inspect_txt(
    resolver: &dyn HostnameTxtResolver,
    absolute_name: &str,
    expected: &[u8],
) -> HostnameProofResult {
    use HostnameProofResult::*;
    match tokio::time::timeout(LOOKUP_TIMEOUT, resolver.lookup(absolute_name)).await {
        Err(_) => LookupTimedOut,
        Ok(Err(Matched | HostnameUnavailable)) => InvalidAnswer,
        Ok(Err(reason)) => reason,
        Ok(Ok(records))
            if records.len() > MAX_TXT_RECORDS
                || records.iter().map(Vec::len).sum::<usize>() > MAX_TXT_BYTES =>
        {
            AnswerLimitExceeded
        }
        Ok(Ok(records)) if records.iter().any(|record| record == expected) => Matched,
        Ok(Ok(_)) => TokenMissing,
    }
}

pub(super) async fn verification<S: Store>(
    state: &State<S>,
    actor: Actor,
    route: Object,
    version: Option<Version>,
    operation_id: Uuid,
) -> ApiResult<(Option<HostnameVerification>, Version)> {
    let claim = match state
        .read(
            actor,
            QueryKind::Hostname(HostnameQuery::Verification {
                route,
                operation_id: Some(operation_id),
            }),
        )
        .await
    {
        Ok(value) => value,
        Err(error) if error.0 == ErrorCode::NotFound => return Ok((None, 0)),
        Err(error) => return Err(error),
    };
    if matches!(claim.value, View::HostnameVerificationReplay) {
        return Ok((None, 0));
    }
    let View::HostnameChallenge {
        status: claim,
        cooling_down,
        ownership_epoch,
        observed_at,
    } = claim.value
    else {
        return Err(ErrorCode::Internal.into());
    };
    if version != Some(claim.generation)
        || matches!(
            claim.state,
            HostnameState::Withdrawing | HostnameState::Released
        )
    {
        return Ok((None, 0));
    }
    if cooling_down {
        return Err(ErrorCode::HostnameVerificationLimited.into());
    }
    let verifier = &state.hostname_verifier;
    let _slot = verifier.admit(route)?;
    let View::Resource(Resource::Node(local)) = state
        .read(
            Actor::Internal,
            QueryKind::LocalNode {
                node_id: verifier.node_id,
            },
        )
        .await?
        .value
    else {
        return Err(ErrorCode::Internal.into());
    };
    if !local.cluster.roles.control || local.cluster.state != NodeState::Active {
        return Err(ErrorCode::Unavailable.into());
    }
    let result = inspect_txt(
        verifier.resolver.as_ref(),
        &format!("{}.", claim.txt_name),
        claim.txt_value.as_bytes(),
    )
    .await;
    Ok((
        Some(HostnameVerification {
            generation: claim.generation,
            observed_at,
            verifier: NodeActor {
                node_id: local.id,
                incarnation: local.cluster.incarnation,
            },
            result,
        }),
        ownership_epoch,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fake(Result<Vec<Vec<u8>>, HostnameProofResult>);

    impl HostnameTxtResolver for Fake {
        fn lookup<'a>(&'a self, name: &'a str) -> TxtLookup<'a> {
            assert_eq!(name, "_canaveral.app.example.com.");
            Box::pin(std::future::ready(self.0.clone()))
        }
    }

    struct Stalled;

    impl HostnameTxtResolver for Stalled {
        fn lookup<'a>(&'a self, _name: &'a str) -> TxtLookup<'a> {
            Box::pin(std::future::pending())
        }
    }

    #[test]
    fn txt_admission_limits_routes_projects_and_total_lookups() {
        let verifier = Verifier::new(Uuid::nil(), Arc::new(Stalled));
        let route = |project, id| Object {
            collection: Collection::Permanent {
                project: ProjectScope {
                    organisation_id: Uuid::nil(),
                    project_id: Uuid::from_u128(project),
                },
                resource_kind: PermanentKind::Route,
            },
            id: Uuid::from_u128(id),
        };
        let first = verifier.admit(route(1, 1)).unwrap();
        assert_eq!(
            verifier.admit(route(1, 1)).err(),
            Some(ErrorCode::HostnameVerificationLimited)
        );
        let second = verifier.admit(route(1, 2)).unwrap();
        assert_eq!(
            verifier.admit(route(1, 3)).err(),
            Some(ErrorCode::HostnameVerificationLimited)
        );
        let other: Vec<_> = (2..=7)
            .map(|p| verifier.admit(route(p, 1)).unwrap())
            .collect();
        assert_eq!(
            verifier.admit(route(8, 1)).err(),
            Some(ErrorCode::HostnameVerificationLimited)
        );
        drop(first);
        assert!(verifier.admit(route(8, 1)).is_ok());
        drop((second, other));
        assert!(verifier.admit(route(1, 1)).is_ok());
    }

    #[test]
    fn txt_adapter_concatenates_exact_owner_strings_and_refuses_aliases() {
        use hickory_resolver::proto::{
            op::Query,
            rr::{
                rdata::{CNAME, TXT},
                Name, Record, RecordType,
            },
        };

        let owner = Name::from_ascii("_canaveral.app.example.com.").unwrap();
        let other = Name::from_ascii("other.example.com.").unwrap();
        let query = || Query::query(owner.clone(), RecordType::TXT);
        let txt = |name| {
            Record::from_rdata(
                name,
                60,
                RData::TXT(TXT::try_new([&b"first"[..], &b"second"[..]].into_iter()).unwrap()),
            )
        };
        let direct = Lookup::new_with_max_ttl(query(), [txt(owner.clone())]);
        assert_eq!(exact_txt(&direct), Ok(vec![b"firstsecond".to_vec()]));
        let foreign = Lookup::new_with_max_ttl(query(), [txt(other.clone())]);
        assert_eq!(exact_txt(&foreign), Err(HostnameProofResult::InvalidAnswer));
        let alias = Lookup::new_with_max_ttl(
            query(),
            [
                Record::from_rdata(owner.clone(), 60, RData::CNAME(CNAME(other))),
                txt(owner.clone()),
            ],
        );
        assert_eq!(exact_txt(&alias), Err(HostnameProofResult::InvalidAnswer));
        let bulk =
            Lookup::new_with_max_ttl(query(), (0..=MAX_TXT_RECORDS).map(|_| txt(owner.clone())));
        assert_eq!(
            exact_txt(&bulk),
            Err(HostnameProofResult::AnswerLimitExceeded)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn txt_verification_requires_exact_match_and_bounds_dns_answers_and_time() {
        use HostnameProofResult::*;
        for (answers, result) in [
            (Ok(vec![b"old".to_vec(), b"expected".to_vec()]), Matched),
            (Ok(vec![b"expected suffix".to_vec()]), TokenMissing),
            (Ok(vec![b"expected".to_vec(); 33]), AnswerLimitExceeded),
            (Ok(vec![vec![0; 4097]]), AnswerLimitExceeded),
            (Err(LookupFailed), LookupFailed),
            (Err(InvalidAnswer), InvalidAnswer),
        ] {
            assert_eq!(
                inspect_txt(&Fake(answers), "_canaveral.app.example.com.", b"expected").await,
                result
            );
        }
        assert_eq!(
            inspect_txt(&Stalled, "_canaveral.app.example.com.", b"expected").await,
            LookupTimedOut
        );
    }
}
