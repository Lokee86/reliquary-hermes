use super::*;
use crate::{
    ConfiguredRuntime, EmbeddingEndpoint, EmbeddingEndpointError, EmbeddingNormalization, Gateway,
    GeneralEndpoint, GeneralEndpointError, HermesCopiedAuthor, HermesCopiedMessage,
    HermesCopiedRole, HermesCopiedSnapshot, HermesCopyScope, HostCredentialBinding,
    HostedEmbeddingInputSemantics, HostedInferenceIdentity, NativeImportPlan, NativeImportState,
    Phylactery, ProcessOptions, ProcessingState, Rel, SwitchboardEmbeddingMode,
    TrustedHostAdmission,
};
use reliquary_owner_session::{InsomniaWorkState, RelWriter};
use serde_json::{Value, json};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

const PROJECT: &str = "Lantern release uses the amber checklist.";
const PRIVATE: &str = "My preferred meeting window is afternoons.";
const OPERATOR_TOKEN: &str = "fixture-source-processing-control-operator";
const READER_TOKEN: &str = "fixture-source-processing-control-reader";
const REL_ONLY_TOKEN: &str = "fixture-source-processing-control-rel-only";

#[derive(Default)]
struct Script {
    completion_calls: AtomicUsize,
}

impl GeneralEndpoint for Script {
    fn model(&self) -> &str {
        "source-processing-fixture"
    }

    fn complete_json(
        &self,
        _: &str,
        _: &str,
        schema: &str,
        contract: &Value,
    ) -> Result<Value, GeneralEndpointError> {
        self.completion_calls.fetch_add(1, Ordering::Relaxed);
        let clause = |category, kind, text| {
            json!({
                "disposition": "retain", "authority_kind": "direct", "category": category, "type": kind,
                "lifecycle": "current", "proposition": text, "authority_source_node_id": "",
                "grounding_source_node_id": "", "reason": "direct source statement"
            })
        };
        let candidate = |category, kind, ownership, title, text| {
            json!({
                "authority_kind": "direct", "category": category, "memory_type": kind,
                "temporal_status": "current", "ownership": ownership, "title": title, "content": text,
                "source_node_id": "source-turn", "source_quote": text, "authority_source": null,
                "grounding_source": null, "routing_mentions": []
            })
        };
        Ok(match schema {
            "insomnia_authority_disposition_ledger" => json!({
                "turns": {"source-turn": [
                    clause("fact", "project", PROJECT),
                    clause("preference", "communication", PRIVATE)
                ]},
                "evidence_requests": []
            }),
            "insomnia_memory_ownership" => {
                json!({"ownership": {"g000": "project", "g001": "user"}})
            }
            "insomnia_memory_wording" => json!({"candidates": [
                candidate("fact", "project", "project", "Amber checklist", PROJECT),
                candidate("preference", "communication", "user", "Meeting window", PRIVATE)
            ]}),
            "insomnia_memory_entity_mentions" => {
                let rows = contract["properties"]["memories"]["required"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|key| {
                        (
                            key.as_str().unwrap().to_owned(),
                            json!({"entity_mentions": []}),
                        )
                    })
                    .collect::<serde_json::Map<_, _>>();
                json!({"memories": rows})
            }
            other => panic!("unexpected fixture schema {other}"),
        })
    }
}

impl EmbeddingEndpoint for Script {
    fn model(&self) -> Option<&str> {
        Some("source-processing-embedding")
    }

    fn dimensions(&self) -> u32 {
        2
    }

    fn normalization(&self) -> EmbeddingNormalization {
        EmbeddingNormalization::L2
    }

    fn supports_bounded_embedding(&self) -> bool {
        true
    }

    fn embed_bounded(
        &self,
        mode: SwitchboardEmbeddingMode,
        inputs: &[String],
        max_response_bytes: usize,
    ) -> Result<Vec<Vec<f32>>, EmbeddingEndpointError> {
        assert!(inputs.len() <= max_response_bytes / (2 * size_of::<f32>()));
        self.embed(mode, inputs)
    }

    fn embed(
        &self,
        _: SwitchboardEmbeddingMode,
        inputs: &[String],
    ) -> Result<Vec<Vec<f32>>, EmbeddingEndpointError> {
        Ok(inputs.iter().map(|_| vec![1.0, 0.0]).collect())
    }
}

struct Fixture {
    root: PathBuf,
    rel: Rel,
    phy: Phylactery,
}

impl Fixture {
    fn new() -> Self {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target/source-processing-control")
            .join(uuid::Uuid::new_v4().simple().to_string());
        fs::create_dir_all(&root).unwrap();
        Self {
            rel: Rel::create(root.join("work.rel")).unwrap(),
            phy: Phylactery::create(root.join("work.phy")).unwrap(),
            root,
        }
    }

    fn mount(&self) -> (OwnerId, OwnerId, Instance, Instance, Instance) {
        let gateway = Gateway::new();
        let owner = gateway.mount_rel(&self.rel, true).unwrap();
        let phy = gateway.mount_phylactery(&self.phy, true).unwrap();
        let (admission, _) = TrustedHostAdmission::new([
            HostCredentialBinding::new(
                "operator",
                OPERATOR_TOKEN,
                [
                    OwnerGrant::OperateRel(owner),
                    OwnerGrant::OperatePhylactery(phy),
                ],
            ),
            HostCredentialBinding::new("reader", READER_TOKEN, [OwnerGrant::ViewRel(owner)]),
            HostCredentialBinding::new("rel-only", REL_ONLY_TOKEN, [OwnerGrant::OperateRel(owner)]),
        ])
        .install(&gateway)
        .unwrap();
        (
            owner,
            phy,
            admission.authenticate(OPERATOR_TOKEN).unwrap(),
            admission.authenticate(READER_TOKEN).unwrap(),
            admission.authenticate(REL_ONLY_TOKEN).unwrap(),
        )
    }

    fn journal(&self) -> SourceProcessingControls {
        SourceProcessingControls::new(&self.root, "profile", "operator")
    }

    fn hold(&self, import: &str) {
        let when = std::time::SystemTime::UNIX_EPOCH
            .elapsed()
            .unwrap()
            .as_nanos()
            .try_into()
            .unwrap();
        let mut writer = RelWriter::open_path_current(self.root.join("work.rel")).unwrap();
        let mut episode = None;
        writer
            .read_session()
            .scoped_insomnia_status(Some(import), when, |work| {
                if work.state == InsomniaWorkState::Pending {
                    assert!(episode.replace(work.id).is_none());
                }
            })
            .unwrap();
        let claim = writer
            .claim_native_import_episode(import, episode.unwrap(), "fixture", when, 1000)
            .unwrap();
        writer
            .hold_native_import_claim(import, &claim, when + 1, "fixture hold".into(), None)
            .unwrap();
    }
}

fn request(
    id: &str,
    expected_revision: u64,
    action: SourceProcessingAction,
) -> SourceProcessingRequest {
    SourceProcessingRequest {
        request_id: id.into(),
        expected_revision,
        action,
    }
}

#[test]
fn exact_retry_survives_both_durable_interruption_boundaries() {
    let fixture = Fixture::new();
    let (owner, phy, actor, reader, rel_only) = fixture.mount();
    let source = NativeImportPlan::from_hermes_copy(HermesCopiedSnapshot {
        scope: HermesCopyScope::new("profile".into(), "source".into()).unwrap(),
        branch_id: None,
        source_revision: None,
        messages: vec![HermesCopiedMessage {
            message_uid: "source-turn".into(),
            role: HermesCopiedRole::User,
            timestamp_ns: 100,
            content: format!("{PROJECT} {PRIVATE}"),
            author: Some(HermesCopiedAuthor {
                id: Some("operator".into()),
                is_bot: Some(false),
            }),
        }],
    })
    .unwrap()
    .bind_hermes_live_source(phy, Some("source-turn".into()))
    .unwrap();
    let staged = actor.stage_native_import(owner, source).unwrap();
    let controls = fixture.journal();
    for unauthorized in [&reader, &rel_only] {
        let controls =
            SourceProcessingControls::new(&fixture.root, "profile", unauthorized.principal());
        assert_eq!(
            controls
                .status(unauthorized, owner, false)
                .unwrap_err()
                .kind(),
            ProductErrorKind::Unauthorized
        );
        assert_eq!(
            controls
                .command(
                    unauthorized,
                    owner,
                    request("pause-denied", 0, SourceProcessingAction::Pause),
                    None,
                    |_| Ok(())
                )
                .unwrap_err()
                .kind(),
            ProductErrorKind::Unauthorized,
        );
    }
    assert!(!controls.directory.exists());
    assert_eq!(
        controls.status(&actor, owner, false).unwrap().disposition,
        SourceProcessingDisposition::Enabled
    );
    let pause = request("pause", 0, SourceProcessingAction::Pause);
    let pause_receipt = controls
        .command(&actor, owner, pause.clone(), None, |_| Ok(()))
        .unwrap();
    assert_eq!(
        pause_receipt.outcome,
        SourceProcessingOutcome::PauseAccepted
    );
    assert_eq!(
        controls.status(&actor, owner, true).unwrap().disposition,
        SourceProcessingDisposition::Pausing
    );
    let wrong_profile = SourceProcessingControls::new(&fixture.root, "other-profile", "operator");
    assert_eq!(
        wrong_profile
            .status(&actor, owner, false)
            .unwrap()
            .disposition,
        SourceProcessingDisposition::Held
    );
    assert_eq!(
        wrong_profile
            .permits_dispatch(&actor, owner, |_| Ok(()))
            .unwrap_err()
            .kind(),
        ProductErrorKind::Verification
    );
    drop((actor, reader, rel_only));

    let mut previous: Option<(SourceProcessingRequest, SourceProcessingReceipt)> = None;
    for (index, committed) in [false, true].into_iter().enumerate() {
        fixture.hold(&staged.import_id);
        let (_, _, actor, reader, rel_only) = fixture.mount();
        let controls = fixture.journal();
        let snapshot = controls.status(&actor, owner, false).unwrap();
        assert_eq!(snapshot.disposition, SourceProcessingDisposition::Paused);
        let [target] = snapshot.retry_targets.as_slice() else {
            panic!("expected an exact held target")
        };
        if let Some((old, receipt)) = &previous {
            let replay = controls
                .command(&actor, owner, old.clone(), None, |_| {
                    panic!("completed retry checks no source")
                })
                .unwrap();
            assert_eq!(&replay, receipt);
            let Some(old_target) = &receipt.target else {
                panic!("expected previous target")
            };
            assert!(target.work_revision > old_target.work_revision);
            assert_eq!(
                controls
                    .command(
                        &actor,
                        owner,
                        request(
                            "old-hold",
                            snapshot.revision,
                            SourceProcessingAction::Retry {
                                target: old_target.clone()
                            }
                        ),
                        None,
                        |_| Ok(())
                    )
                    .unwrap_err()
                    .kind(),
                ProductErrorKind::Stale
            );
        }
        let retry = request(
            &format!("retry-{index}"),
            snapshot.revision,
            SourceProcessingAction::Retry {
                target: target.clone(),
            },
        );
        assert_eq!(
            controls
                .command_with_follow_up(&actor, owner, retry.clone(), None, true, |_| {
                    panic!("admitted work must prevent a new retry")
                })
                .unwrap_err()
                .kind(),
            ProductErrorKind::Conflict
        );
        for unauthorized in [&reader, &rel_only] {
            let controls =
                SourceProcessingControls::new(&fixture.root, "profile", unauthorized.principal());
            assert_eq!(
                controls
                    .command(unauthorized, owner, retry.clone(), None, |_| {
                        panic!("denied retry must not read the source journal")
                    })
                    .unwrap_err()
                    .kind(),
                ProductErrorKind::Unauthorized
            );
        }
        assert_eq!(
            controls
                .command(&actor, owner, retry.clone(), None, |_| {
                    Err(ProductError::new(
                        ProductErrorKind::Stale,
                        "withdrawn fixture source",
                    ))
                })
                .unwrap_err()
                .kind(),
            ProductErrorKind::Stale,
        );
        let (history, destination) = controls.binding(&actor, owner).unwrap();
        let operation_ref = OperationReference::new();
        let mut checks = 0;
        let interrupted = diagnostics::with_operation_reference(operation_ref, || {
            controls.command(&actor, owner, retry.clone(), None, |_| {
                checks += 1;
                if checks == 1 {
                    return Ok(());
                }
                Err(ProductError::new(
                    ProductErrorKind::Unavailable,
                    "fixture stops after saving retry intent",
                ))
            })
        });
        assert_eq!(
            interrupted.unwrap_err().kind(),
            ProductErrorKind::Unavailable
        );
        assert_eq!(checks, 2);
        let journal = controls.load(owner, history).unwrap();
        assert_eq!(journal.revision, snapshot.revision + 1);
        assert_eq!(
            journal.pending.as_ref().unwrap().operation_ref,
            operation_ref
        );
        if committed {
            actor
                .inner
                .retry_held_import_episode_checked(
                    owner.into(),
                    history,
                    destination.map(Into::into),
                    target,
                )
                .unwrap();
        }
        drop((actor, reader, rel_only));

        let (_, _, reopened, _, _) = fixture.mount();
        let controls = fixture.journal();
        let recovering = controls.status(&reopened, owner, false).unwrap();
        assert_eq!(recovering.disposition, SourceProcessingDisposition::Held);
        assert!(
            !controls
                .permits_dispatch_read_only(&reopened, owner)
                .unwrap()
        );
        let unrelated = controls
            .command_exact(
                &reopened,
                owner,
                request(
                    "unrelated-resume",
                    recovering.revision,
                    SourceProcessingAction::Resume,
                ),
                None,
                |_| panic!("unrelated command must not authorize a pending retry"),
            )
            .unwrap_err();
        assert_eq!(unrelated.kind(), ProductErrorKind::Conflict);
        assert!(controls.load(owner, history).unwrap().pending.is_some());
        assert_eq!(
            recovering.diagnostic.unwrap().operation_reference(),
            operation_ref
        );
        assert_eq!(
            controls
                .command(&reopened, owner, pause.clone(), None, |_| {
                    panic!("an independent receipt must not settle the retry")
                })
                .unwrap(),
            pause_receipt,
        );
        if !committed {
            let recovered = controls
                .command_exact(&reopened, owner, retry.clone(), None, |_| Ok(()))
                .unwrap();
            assert_eq!(recovered.outcome, SourceProcessingOutcome::Requeued);
            assert_eq!(recovered.operation_ref, operation_ref);
        }
        assert!(
            !controls
                .permits_dispatch(&reopened, owner, |_| Ok(()))
                .unwrap()
        );
        assert!(
            controls
                .status(&reopened, owner, false)
                .unwrap()
                .retry_targets
                .is_empty()
        );
        let receipt = controls
            .command(&reopened, owner, retry.clone(), None, |_| {
                panic!("completed retry checks no source")
            })
            .unwrap();
        assert_eq!(receipt.outcome, SourceProcessingOutcome::Requeued);
        assert_eq!(receipt.revision, journal.revision);
        assert_eq!(receipt.operation_ref, operation_ref);
        assert_eq!(receipt.target.as_ref(), Some(target));
        let progress = reopened
            .processing_status(owner, Some(&staged.import_id))
            .unwrap();
        assert_eq!(
            (progress.pending, progress.held, progress.complete),
            (1, 0, 0)
        );
        previous = Some((retry, receipt));
    }
    let (retry, retry_receipt) = previous.unwrap();
    let (_, _, actor, _, _) = fixture.mount();
    let controls = fixture.journal();
    let revision = controls.status(&actor, owner, false).unwrap().revision;
    assert_eq!(
        controls
            .command(
                &actor,
                owner,
                request("resume", revision, SourceProcessingAction::Resume),
                None,
                |_| Ok(())
            )
            .unwrap()
            .outcome,
        SourceProcessingOutcome::Resumed
    );
    assert_eq!(
        controls
            .command(&actor, owner, pause, None, |_| Ok(()))
            .unwrap(),
        pause_receipt
    );
    assert!(
        controls
            .permits_dispatch(&actor, owner, |_| Ok(()))
            .unwrap()
    );

    let script = Arc::new(Script::default());
    let runtime = ConfiguredRuntime::hosted(
        script.clone(),
        script.clone(),
        HostedInferenceIdentity::new(
            "fixture",
            "source-processing-fixture",
            "fixture",
            "source-processing-embedding",
            2,
            HostedEmbeddingInputSemantics::Shared,
            EmbeddingNormalization::L2,
        )
        .unwrap(),
    )
    .unwrap();
    let options = ProcessOptions {
        import_id: Some(staged.import_id.clone()),
        destination: Some(phy),
        max_episodes: 1,
    };
    let report = actor
        .process_and_drain(owner, &runtime, options.clone())
        .unwrap();
    assert_eq!(report.state, ProcessingState::Ready, "{report:?}");
    assert_eq!(
        (
            report.insomnia.complete,
            report.insomnia.rel_memories,
            report.insomnia.phy_memories
        ),
        (1, 1, 1)
    );
    let sealed = actor
        .native_import_status(owner, &staged.import_id)
        .unwrap()
        .unwrap();
    assert_eq!(sealed.state, NativeImportState::Completed);
    assert_eq!(sealed.receipt_digest, Some(staged.receipt_digest));
    let memory_ids = |instance: &Instance| {
        (
            instance
                .inner
                .native_import_memory_ids(owner.into(), &staged.import_id)
                .unwrap(),
            instance
                .inner
                .native_import_routed_memory_ids(owner.into(), &staged.import_id, phy.into())
                .unwrap(),
        )
    };
    let expected_ids = memory_ids(&actor);
    assert_eq!((expected_ids.0.len(), expected_ids.1.len()), (1, 1));
    let completion_calls = script.completion_calls.load(Ordering::Relaxed);
    assert!(completion_calls >= 3);
    drop(actor);
    let rel_path = fixture.root.join("work.rel");
    let phy_path = fixture.root.join("work.phy");
    let sealed_bytes = (fs::read(&rel_path).unwrap(), fs::read(&phy_path).unwrap());

    let (reopened_owner, reopened_phy, reopened, _, _) = fixture.mount();
    assert_eq!((reopened_owner, reopened_phy), (owner, phy));
    assert_eq!(
        controls
            .command_with_follow_up(&reopened, owner, retry, None, true, |_| {
                panic!("completed retry checks no source after final publication")
            })
            .unwrap(),
        retry_receipt
    );
    let replay = reopened
        .process_and_drain(owner, &runtime, options)
        .unwrap();
    assert_eq!(replay.state, ProcessingState::Ready);
    assert_eq!(
        script.completion_calls.load(Ordering::Relaxed),
        completion_calls
    );
    assert_eq!(memory_ids(&reopened), expected_ids);
    assert_eq!(
        reopened
            .native_import_status(owner, &staged.import_id)
            .unwrap(),
        Some(sealed)
    );
    drop(reopened);
    assert_eq!(
        (fs::read(rel_path).unwrap(), fs::read(phy_path).unwrap()),
        sealed_bytes
    );
    let hex = |value: &[u8]| {
        value
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    };
    eprintln!(
        "REL {owner} Memory {}. PHY {phy} Memory {}. Import {} receipt {}. Retry operation {}.",
        hex(&expected_ids.0[0].0),
        hex(&expected_ids.1[0].0),
        staged.import_id,
        hex(&staged.receipt_digest),
        retry_receipt.operation_ref,
    );
}
