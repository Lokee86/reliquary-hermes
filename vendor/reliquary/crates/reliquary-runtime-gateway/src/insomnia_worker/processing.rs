use super::{Instance, OwnerId, SharedEndpoint, now_ns};
use crate::{
    GatewayError, RelInsomniaClaimInput,
    diagnostics::{self, DiagnosticCode, DiagnosticDetail},
};
use reliquary_application::processing_plan::PERSONAL_ATTRIBUTION_REQUIRED;
use reliquary_application::{
    INSOMNIA_EXTRACTOR_CONTRACT_VERSION, NativeInsomniaExtraction,
    commit_prepared_native_import_with_routed_receipts, extract_native_insomnia_with_ownership,
    resolve_import_insomnia_evidence, resolve_native_insomnia_evidence,
};
use reliquary_switchboard::{GeneralEndpoint, GeneralEndpointError, RuntimeEndpointFailure};
use serde_json::Value;
use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

pub(crate) enum ClaimOutcome {
    Settled,
    Held,
    Deferred,
    ProviderPaused(Duration),
    ProviderBlocked,
}

#[derive(Clone)]
struct ClaimEndpoint {
    endpoint: SharedEndpoint,
    failure: Arc<Mutex<Option<RuntimeEndpointFailure>>>,
}

impl GeneralEndpoint for ClaimEndpoint {
    fn model(&self) -> &str {
        self.endpoint.model()
    }

    fn complete_json(
        &self,
        prompt: &str,
        input: &str,
        name: &str,
        schema: &Value,
    ) -> Result<Value, GeneralEndpointError> {
        let result = self.endpoint.complete_json(prompt, input, name, schema);
        if let Ok(mut failure) = self.failure.lock() {
            *failure = result.as_ref().err().map(RuntimeEndpointFailure::from);
        }
        result
    }
}

pub(crate) fn process_claim(
    instance: &Instance,
    owner: OwnerId,
    endpoint: &SharedEndpoint,
    phy: Option<OwnerId>,
    mut claim: RelInsomniaClaimInput,
    import_id: Option<&str>,
    ownership: Option<&SharedEndpoint>,
) -> Result<ClaimOutcome, GatewayError> {
    let started = Instant::now();
    let operation = if claim.work.retention.is_some() {
        "create_memory"
    } else {
        "insomnia"
    };
    let phy = if claim
        .work
        .retention
        .as_ref()
        .is_some_and(|request| request.phy.is_none())
    {
        None
    } else {
        phy
    };
    let destination = phy.map(OwnerId::as_bytes);
    let hold = |claim: &RelInsomniaClaimInput, reason: &str, payload: Option<Vec<u8>>| {
        if let Some(import_id) = import_id {
            instance.with_rel_writer(owner, |writer| {
                writer.hold_native_import_claim(import_id, claim, now_ns(), reason.into(), payload)
            })??;
        } else {
            instance.hold_insomnia_claim_with_payload(
                owner,
                claim,
                now_ns(),
                reason.into(),
                payload,
            )?;
        }
        diagnostics::report_deferred(
            operation,
            "processing",
            &DiagnosticDetail::new(DiagnosticCode::ProcessingHeld),
            started.elapsed(),
            None,
        );
        Ok(ClaimOutcome::Held)
    };
    let defer = |claim: &RelInsomniaClaimInput, detail: DiagnosticDetail, payload| {
        let seconds = 1u64 << claim.work.attempt_count.saturating_sub(1).min(6);
        let delay = Duration::from_secs(seconds).max(detail.retry_delay().unwrap_or_default());
        let now = now_ns();
        let retry = now.saturating_add(i64::try_from(delay.as_nanos()).unwrap_or(i64::MAX));
        instance.with_rel_writer(owner, |writer| {
            writer.defer_insomnia_claim(
                import_id,
                claim,
                now,
                retry,
                detail.summary().into(),
                payload,
            )
        })??;
        diagnostics::report_deferred(
            operation,
            "processing",
            &detail.delay(delay),
            started.elapsed(),
            None,
        );
        Ok(if detail.pauses_provider() {
            ClaimOutcome::ProviderPaused(delay)
        } else {
            ClaimOutcome::Deferred
        })
    };
    if claim
        .work
        .retention
        .as_ref()
        .is_some_and(|retention| retention.phy != destination)
    {
        return hold(
            &claim,
            "explicit Memory destination changed",
            claim.work.held_payload.clone(),
        );
    }
    let failure = Arc::new(Mutex::new(None));
    let observe = |endpoint: SharedEndpoint| ClaimEndpoint {
        endpoint,
        failure: failure.clone(),
    };
    let extraction = match claim.work.held_payload.as_deref() {
        Some(payload) if import_id.is_some() => {
            NativeInsomniaExtraction::reopen_import_checkpoint(&claim, destination, payload)
        }
        Some(payload) => NativeInsomniaExtraction::reopen_checkpoint(&claim, destination, payload),
        None => extract_native_insomnia_with_ownership(
            observe(endpoint.clone()),
            &claim,
            destination,
            (import_id.is_some() || destination.is_some())
                .then(|| observe(ownership.unwrap_or(endpoint).clone())),
            |requests| {
                if let Some(id) = import_id {
                    instance
                        .with_rel_writer(owner, |writer| {
                            writer
                                .validate_native_import_claim(id, &claim, now_ns())
                                .map_err(|_| {
                                    "import evidence claim is no longer valid".to_owned()
                                })?;
                            resolve_import_insomnia_evidence(
                                writer.read_session(),
                                id,
                                &claim,
                                requests,
                            )
                        })
                        .map_err(|error| error.to_string())?
                } else {
                    instance
                        .with_writable_reliquary(owner, |rel| {
                            resolve_native_insomnia_evidence(rel, &claim, requests)
                        })
                        .map_err(|error| error.to_string())?
                }
            },
        ),
    };
    let extraction = match extraction {
        Ok(value) => value,
        Err(_) if claim.work.held_payload.is_none() => {
            let detail = failure
                .lock()
                .ok()
                .and_then(|failure| *failure)
                .map_or_else(
                    || DiagnosticDetail::new(DiagnosticCode::InferenceInvalidResponse),
                    DiagnosticDetail::inference,
                );
            if detail.is_processing_retry() {
                return defer(&claim, detail, None);
            }
            if detail.blocks_provider() {
                hold(&claim, detail.summary(), None)?;
                return Ok(ClaimOutcome::ProviderBlocked);
            }
            return hold(&claim, detail.summary(), None);
        }
        Err(_) => {
            return hold(
                &claim,
                "Insomnia cannot validate the saved extraction checkpoint",
                claim.work.held_payload.clone(),
            );
        }
    };
    if import_id.is_some() && extraction.model() != endpoint.model() {
        return hold(
            &claim,
            "Insomnia checkpoint uses a different configured model",
            claim.work.held_payload.clone(),
        );
    }
    let payload = match extraction.checkpoint(&claim) {
        Ok(payload) => payload,
        Err(_) => return hold(&claim, "Insomnia checkpoint exceeds its bounds", None),
    };
    let model = extraction.model().to_owned();
    let prepared =
        match instance.with_writable_reliquary(owner, |rel| extraction.prepare(rel, &claim)) {
            Ok(Ok(prepared)) => prepared,
            Ok(Err(_)) => return hold(&claim, "Insomnia source validation failed", Some(payload)),
            Err(error) => return Err(error),
        };
    if !prepared.rejected().is_empty() && prepared.candidates().is_empty() {
        return defer(
            &claim,
            DiagnosticDetail::new(DiagnosticCode::InferenceInvalidResponse),
            None,
        );
    }
    let needs_phy = prepared.user_memories().next().is_some();
    if prepared.user_memories().any(|candidate| {
        !claim.turns.iter().any(|turn| {
            turn.node_id == candidate.source_node_id
                && turn.role == "user"
                && turn.principal_id.as_deref() == Some(instance.principal())
        })
    }) {
        return hold(&claim, PERSONAL_ATTRIBUTION_REQUIRED, Some(payload));
    }
    if needs_phy && phy.is_none() {
        return hold(
            &claim,
            "Insomnia requires an authorized PHY destination",
            Some(payload),
        );
    }
    // The exact extraction survives an expired lease or process interruption.
    let checkpoint = match import_id {
        Some(id) => instance
            .with_rel_writer(owner, |writer| {
                writer.checkpoint_native_import_claim(id, &claim, now_ns(), payload.clone())
            })?
            .map_err(GatewayError::from),
        None => instance.checkpoint_insomnia_claim(owner, &claim, now_ns(), payload.clone()),
    };
    claim.work = match checkpoint {
        Ok(work) => work,
        Err(error) => {
            if crate::live_status::work_failure(&error).is_processing_retry() {
                return defer(
                    &claim,
                    DiagnosticDetail::new(DiagnosticCode::StaleCut),
                    Some(payload),
                );
            }
            if hold(
                &claim,
                "Insomnia claim expired before publication",
                Some(payload),
            )
            .is_ok()
            {
                return Ok(ClaimOutcome::Held);
            }
            return Err(error);
        }
    };
    let published = publish(
        instance,
        owner,
        phy.filter(|_| needs_phy),
        &claim,
        import_id,
        &prepared,
        &model,
    );
    if let Err(error) = published {
        // Retrying a transient publication must reuse the exact saved proposal.
        let detail = crate::live_status::work_failure(&error);
        if detail.is_processing_retry() {
            return defer(&claim, detail, claim.work.held_payload.clone());
        }
        if hold(
            &claim,
            "Insomnia publication requires reconciliation",
            claim.work.held_payload.clone(),
        )
        .is_ok()
        {
            return Ok(ClaimOutcome::Held);
        }
        return Err(error);
    }
    diagnostics::report_completed(operation, "settlement", started.elapsed());
    Ok(ClaimOutcome::Settled)
}

fn publish(
    instance: &Instance,
    owner: OwnerId,
    phy: Option<OwnerId>,
    claim: &RelInsomniaClaimInput,
    import_id: Option<&str>,
    prepared: &reliquary_application::PreparedIngest,
    model: &str,
) -> Result<(), GatewayError> {
    let version = INSOMNIA_EXTRACTOR_CONTRACT_VERSION;
    if let Some(phy) = phy {
        instance.commit_scoped_routed_insomnia_claim(
            owner, phy, claim, prepared, model, version, now_ns, import_id,
        )?;
    } else if let Some(id) = import_id {
        instance.with_rel_writer(owner, |writer| {
            let now = now_ns();
            writer.validate_native_import_claim(id, claim, now)?;
            commit_prepared_native_import_with_routed_receipts(
                writer,
                id,
                prepared,
                &claim.work,
                model,
                version,
                now,
                &[],
            )
            .map_err(|error| GatewayError::RoutedMemory(error.to_string()))
        })??;
    } else {
        instance.commit_prepared_insomnia_claim(
            owner,
            claim,
            prepared,
            model,
            version,
            now_ns(),
        )?;
    }
    Ok(())
}
