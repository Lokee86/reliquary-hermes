use super::*;
#[cfg(feature = "profile-diagnostics")]
use crate::diagnostics;
use crate::diagnostics::{OperationReference, with_operation_reference};
use crate::{
    ContextSourceReference, CorrectMemoryRequest, EarlierMemoryContextPackage,
    MemoryAssociationAction, MemoryAssociationRequest, MemoryBodyId, MemoryContextClock,
    MemoryContextDeliveryOutcome as Delivery, MemoryContextFollowUp, MemoryDeliveryStatus,
    OwnerKind, Phylactery, RelDependencyScope,
};
use reliquary_freshness_store::{FreshnessMemoryId, FreshnessStore};
use reliquary_owner_session::{
    PhyWriter, RelSession, RelWriter,
    model::{Branch, TurnInput},
};
use std::{collections::BTreeMap, fs, path::Path, sync::Mutex};

const EARLY: i64 = 1_795_089_600_000_000_000;
const LATE: i64 = 1_795_521_600_000_000_000;
const NOW: i64 = 1_795_867_200_000_000_000;
const TOKEN: &str = "synthetic-memory-context-retrieval-credential-12345";

struct Script {
    rel: String,
    rounds: Mutex<BTreeMap<String, usize>>,
}

impl GeneralEndpoint for Script {
    fn model(&self) -> &str {
        "context-fixture"
    }

    fn complete_json(
        &self,
        _: &str,
        payload: &str,
        schema: &str,
        _: &Value,
    ) -> Result<Value, GeneralEndpointError> {
        let input: Value = serde_json::from_str(payload).unwrap();
        if schema == "decision_response" {
            if input["state"]["operation"] == "refine_query_rewrite" {
                return Ok(json!({"version": 1, "query": "quasar focused"}));
            }
            if input["state"]["operation"] == "refine_query" {
                return Ok(json!({"version": 1, "approved": []}));
            }
            let candidates = input["state"]["candidates"].as_array().unwrap();
            return Ok(
                json!({"version": 1, "approved": candidates.iter().map(|row| row["memory"].clone()).collect::<Vec<_>>()}),
            );
        }
        let question = input["question"].as_str().unwrap();
        let mut rounds = self.rounds.lock().unwrap();
        let last = rounds.entry(question.to_owned()).or_default();
        let round = *last;
        *last += 1;
        let history = input["lookups"].as_array().unwrap();
        let last_status = || history.last().unwrap()["status"].as_str().unwrap();
        let evidence = || {
            history
                .iter()
                .filter_map(|lookup| lookup["evidence"].as_array())
                .flatten()
        };
        let reference = |kind: &str, text: &str| {
            evidence()
                .find(|item| item["kind"] == kind && item["data"].to_string().contains(text))
                .unwrap_or_else(|| panic!("missing {kind} evidence for {text}: {input}"))["reference"]
                .clone()
        };
        let primary = || reference("memory", &self.rel);
        let heads = |refs: Value| {
            json!({
                "action": "declare", "lookups": [], "memories": refs, "gaps": [],
                "check_current": false
            })
        };
        let lookup = |name: &str, value: Value, basis: Value| json!({"tool": name, "value": value, "time_basis": basis});
        let step = |lookups: Vec<Value>| {
            json!({
                "action": "look_up", "lookups": lookups, "memories": [], "gaps": [],
                "check_current": false
            })
        };
        let value = match (question, round) {
            ("main", 0) => step(vec![lookup(
                "search_memories",
                json!("quasar"),
                Value::Null,
            )]),
            ("main", 1) => {
                assert_eq!(
                    evidence().filter(|item| item["kind"] == "memory").count(),
                    2
                );
                step(vec![lookup(
                    "search_memories",
                    json!("  QUASAR "),
                    Value::Null,
                )])
            }
            ("main", 2) => {
                assert_eq!(last_status(), "no_new_evidence");
                heads(json!(["unoffered"]))
            }
            ("main", 3) => {
                assert_eq!(last_status(), "invalid_declaration");
                step(vec![
                    lookup(
                        "refine_memories",
                        json!("focus on the old note"),
                        Value::Null,
                    ),
                    lookup("traverse", primary(), Value::Null),
                    lookup("graph_neighbors", primary(), Value::Null),
                ])
            }
            ("main", 4) => {
                assert_eq!(
                    history[history.len() - 3]["lookup"]["action"],
                    "refine_memories"
                );
                assert_eq!(history[history.len() - 3]["status"], "no_new_evidence");
                assert_eq!(history[history.len() - 2]["lookup"]["action"], "traverse");
                assert_eq!(history[history.len() - 2]["status"], "ok");
                assert_eq!(
                    history.last().unwrap()["lookup"]["action"],
                    "graph_neighbors"
                );
                assert!(
                    history.last().unwrap()["details"]["edges"]
                        .as_array()
                        .is_some_and(|edges| edges.len() == 1)
                );
                assert!(evidence().any(|item| item["data"]["title"] == "Side note"));
                step(vec![lookup(
                    "search_archive",
                    json!("quasar after 2026-11-22"),
                    json!("source"),
                )])
            }
            ("main", 5) => {
                let mut names = evidence()
                    .filter(|item| item["kind"] == "memory")
                    .map(|item| item["reference"].clone())
                    .collect::<Vec<_>>();
                names.sort_by_key(Value::to_string);
                names.dedup();
                assert_eq!(names.len(), 3);
                assert!(
                    evidence()
                        .any(|item| item["data"].to_string().contains("accepted release rule"))
                );
                assert!(!evidence().any(|item| {
                    item["data"]
                        .to_string()
                        .contains("older recorded discussion")
                }));
                heads(json!(names))
            }
            ("main", 6) => {
                assert_eq!(schema, "memory_context_response");
                let other = evidence()
                    .find(|item| {
                        item["data"]["title"] == "Quasar flag"
                            && item["data"]["memory"]["owner_id"] != self.rel
                    })
                    .unwrap()["reference"]
                    .clone();
                json!({
                    "claims": [{
                        "text": "The marker belongs on the outbound packet.",
                        "references": [primary(), other, reference("archive", "accepted release rule")],
                    }],
                    "gaps": [],
                    "follow_up": [reference("memory", "Side note")],
                })
            }
            ("earlier", 0) => {
                assert!(evidence().any(|item| item["data"]["title"] == "Quasar flag"));
                assert!(!evidence().any(|item| item["data"]["title"] == "Side note"));
                assert_eq!(history[0]["details"]["unavailable_earlier_evidence"], 1);
                let packages = input["earlier_packages"].as_array().unwrap();
                assert_eq!(packages.len(), 1);
                let claims = packages[0]["claims"].as_array().unwrap();
                assert_eq!(claims.len(), 1);
                assert_eq!(claims[0]["position"], 1);
                assert_eq!(
                    claims[0]["text"],
                    "The marker belongs on the outbound packet."
                );
                for reference in claims[0]["references"].as_array().unwrap() {
                    assert!(evidence().any(|item| &item["reference"] == reference));
                }
                heads(json!([]))
            }
            ("earlier", 1) => {
                json!({"claims": [], "gaps": ["One source from the earlier package is unavailable."], "follow_up": []})
            }
            ("standalone", 0) => step(vec![lookup(
                "search_archive",
                json!("quasar after 2026-11-22"),
                json!("source"),
            )]),
            ("standalone", 1) => {
                reference("archive", "accepted release rule");
                heads(json!([]))
            }
            ("standalone follow-up", 0) => {
                reference("archive", "accepted release rule");
                heads(json!([]))
            }
            ("standalone", 2) | ("standalone follow-up", 1) => json!({
                "claims": [{
                    "text": "The marker belongs on the outbound packet.",
                    "references": [reference("archive", "accepted release rule")],
                }],
                "gaps": [],
                "follow_up": [],
            }),
            ("selected project", 0) => step(vec![lookup(
                "search_memories",
                json!("approved beacon"),
                Value::Null,
            )]),
            ("selected project", 1) => {
                assert!(!evidence().any(|item| item["data"].to_string().contains("Other project")));
                heads(json!([primary()]))
            }
            ("selected project", 2) => json!({
                "claims": [{ "text": "Consult the approved beacon.", "references": [primary()] }],
                "gaps": [], "follow_up": [primary()],
            }),
            _ => panic!("unexpected Context round {question} {round}: {input}"),
        };
        Ok(value)
    }
}

#[test]
fn availability_notice_names_connected_rel_matches_without_recording_use() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join(".test-tmp")
        .join(format!("availability-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&dir).unwrap();
    let gateway = Gateway::new();
    let phy = gateway
        .mount_phylactery(&Phylactery::create(dir.join("private.phy")).unwrap(), false)
        .unwrap();
    let [primary, project, parent, unrelated, denied, empty] = [
        "general",
        "project",
        "parent",
        "unrelated",
        "denied",
        "empty",
    ]
    .map(|name| {
        let rel = Rel::create(dir.join(format!("{name}.rel"))).unwrap();
        gateway.mount_rel(&rel, true).unwrap()
    });
    let editor_token = "synthetic-memory-notice-editor-token";
    let (admission, _) = TrustedHostAdmission::new([
        HostCredentialBinding::new(
            "editor",
            editor_token,
            [primary, project, parent, unrelated, denied, empty].map(OwnerGrant::ManageRel),
        ),
        HostCredentialBinding::new(
            "reader",
            TOKEN,
            [
                OwnerGrant::ViewRel(primary),
                OwnerGrant::ViewRel(project),
                OwnerGrant::ViewRel(parent),
                OwnerGrant::ViewRel(unrelated),
                OwnerGrant::ViewRel(empty),
                OwnerGrant::ViewPhylactery(phy),
            ],
        ),
    ])
    .install(&gateway)
    .unwrap();
    let editor = admission.authenticate(editor_token).unwrap();
    for (owner, count) in [
        (primary, 12),
        (project, 1),
        (parent, 1),
        (unrelated, 1),
        (denied, 1),
    ] {
        let manage = editor.workspace_management(owner).unwrap();
        for index in 0..count {
            let (title, text) = if owner == primary {
                ("Quasar beacon", "Quasar beacon setting")
            } else {
                ("Beacon note", "Keep the beacon set.")
            };
            manage
                .create_memory(
                    format!("{title} {index}"),
                    text.into(),
                    "fact".into(),
                    "note".into(),
                    EARLY + index,
                )
                .unwrap();
        }
    }
    editor
        .workspace_management(project)
        .unwrap()
        .replace_rel_dependencies(0, &[parent, denied])
        .unwrap();
    let original_length = fs::metadata(dir.join("general.rel")).unwrap().len();
    let reader = admission.authenticate(TOKEN).unwrap();
    let runtime = ConfiguredRuntime::hosted(
        Arc::new(Script {
            rel: primary.to_string(),
            rounds: Mutex::new(BTreeMap::new()),
        }),
        Arc::new(TestEmbedding),
        HostedInferenceIdentity::new(
            "test",
            "context-fixture",
            "test",
            "embedding-test",
            2,
            HostedEmbeddingInputSemantics::Shared,
            EmbeddingNormalization::L2,
        )
        .unwrap(),
    )
    .unwrap();
    let labels = BTreeMap::from([
        (primary, "General.rel".into()),
        (project, "Project.rel".into()),
        (empty, "Empty.rel".into()),
    ]);
    let notice = |prompt| {
        reader
            .memory_context_availability_notice(
                primary,
                ActivePhyRecall::new(phy),
                &labels,
                "notice",
                prompt,
                &runtime,
            )
            .unwrap()
    };
    let mut expected = [
        "General.rel".to_owned(),
        "Project.rel".to_owned(),
        parent.to_string(),
    ];
    expected.sort_unstable();
    assert_eq!(
        notice("quasar beacon"),
        Some(format!(
            "{MEMORY_CONTEXT_NOTICE} The matching RELs are {}.",
            json!(expected)
        ))
    );
    assert_eq!(notice("unmatchedterm"), None);
    assert_eq!(
        fs::metadata(dir.join("general.rel")).unwrap().len(),
        original_length
    );
}

#[test]
fn context_project_evidence_remains_exact_read_only_and_bound_to_selection() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join(".test-tmp")
        .join(format!("context-project-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&dir).unwrap();
    let gateway = Gateway::new();
    let phy = gateway
        .mount_phylactery(&Phylactery::create(dir.join("private.phy")).unwrap(), false)
        .unwrap();
    let primary = gateway
        .mount_rel(&Rel::create(dir.join("agent.rel")).unwrap(), true)
        .unwrap();
    let project_files = ["selected", "other"].map(|name| dir.join(format!("{name}.rel")));
    let [selected, other] = project_files.each_ref().map(|path| {
        let rel = Rel::create(path).unwrap();
        {
            let setup = Gateway::new();
            let id = setup.mount_rel(&rel, true).unwrap();
            let (auth, _control) = TrustedHostAdmission::new([HostCredentialBinding::new(
                "project-editor",
                TOKEN,
                [OwnerGrant::ManageRel(id)],
            )])
            .install(&setup)
            .unwrap();
            let title = if path.ends_with("selected.rel") {
                "Selected project"
            } else {
                "Other project"
            };
            auth.authenticate(TOKEN)
                .unwrap()
                .workspace_management(id)
                .unwrap()
                .create_memory(
                    title.into(),
                    "Use the approved beacon.".into(),
                    "fact".into(),
                    "note".into(),
                    EARLY,
                )
                .unwrap();
        }
        gateway.mount_rel(&rel, false).unwrap()
    });
    if let Some(destination) = std::env::var_os("RELIQUARY_TEST_PROJECT_CONTEXT_FIXTURE_DIR") {
        let destination = std::path::PathBuf::from(destination);
        fs::create_dir(&destination).unwrap();
        fs::copy(&project_files[0], destination.join("shared.rel")).unwrap();
    }
    let (admission, _control) = TrustedHostAdmission::new([HostCredentialBinding::new(
        "agent",
        TOKEN,
        [
            OwnerGrant::ManageRel(primary),
            OwnerGrant::OperateRel(primary),
            OwnerGrant::ViewRel(selected),
            OwnerGrant::ViewRel(other),
            OwnerGrant::ViewPhylactery(phy),
        ],
    )])
    .install(&gateway)
    .unwrap();
    let instance = admission.authenticate(TOKEN).unwrap();
    let management = instance.workspace_management(primary).unwrap();
    management
        .replace_rel_dependencies(0, &[selected, other])
        .unwrap();
    let current = fs::read(&project_files[0]).unwrap();
    let runtime = ConfiguredRuntime::hosted(
        Arc::new(Script {
            rel: selected.to_string(),
            rounds: Mutex::new(BTreeMap::new()),
        }),
        Arc::new(TestEmbedding),
        HostedInferenceIdentity::new(
            "test",
            "context-fixture",
            "test",
            "embedding-test",
            2,
            HostedEmbeddingInputSemantics::Shared,
            EmbeddingNormalization::L2,
        )
        .unwrap(),
    )
    .unwrap();
    let mut direct = instance
        .begin_scoped_chat_retrieval_with_dependencies(
            primary,
            ActivePhyRecall::new(phy),
            "direct",
            RelDependencyScope::Project(selected),
        )
        .unwrap();
    let result = direct
        .query_memory_limited("approved beacon", &runtime, 2)
        .unwrap();
    let preview = result.preview.unwrap();
    assert_eq!(preview.memories.len(), 1);
    let direct_memory = preview.memories[0].reference();
    assert_eq!(direct_memory.owner_id, selected.to_string());
    direct
        .validate_scoped_memory_result(&result.result_id, std::slice::from_ref(&direct_memory), &[])
        .unwrap();
    direct
        .accept_scoped_memory_result(&result.result_id, std::slice::from_ref(&direct_memory), &[])
        .unwrap();
    let confirmed = Arc::new(Mutex::new(None));
    let router = admission.connect_memory_context_host({
        let confirmed = confirmed.clone();
        move |_| {
            Ok(confirmed
                .lock()
                .unwrap()
                .clone()
                .unwrap_or(MemoryDeliveryStatus::Unknown))
        }
    });
    let mut turn = instance
        .begin_memory_context_turn_with_dependencies(
            primary,
            None,
            "conversation",
            "first",
            RelDependencyScope::Project(selected),
        )
        .unwrap();
    let id = turn
        .retrieve(
            "selected project",
            &[],
            MemoryContextClock {
                request_time_ns: NOW,
                calendar_zone: "UTC",
            },
            &runtime,
            &router,
            || true,
        )
        .unwrap();
    let result = turn.projection(&id).unwrap();
    let body: Value = serde_json::from_str(&result.content).unwrap();
    let reference = body["evidence"][0]["reference"].as_str().unwrap();
    assert_eq!(
        body["evidence"][0]["memory"]["owner_id"],
        selected.to_string()
    );
    let delivery = turn.prepare_delivery(&[result], &router).unwrap().operation;
    *confirmed.lock().unwrap() = Some(MemoryDeliveryStatus::Confirmed(delivery.clone()));
    assert_eq!(
        turn.resolve_delivery(&delivery.stable_id, &router).unwrap(),
        Delivery::Confirmed {
            recorded_memory_use: false
        }
    );
    let exact = turn
        .exact(MemoryContextFollowUp::Memory, reference)
        .unwrap();
    let exact: Value = serde_json::from_str(&turn.projection(&exact).unwrap().content).unwrap();
    assert_eq!(exact["data"]["title"], "Selected project");
    assert_eq!(exact["data"]["content"], "Use the approved beacon.");
    assert_eq!(fs::read(&project_files[0]).unwrap(), current);

    management.replace_rel_dependencies(1, &[other]).unwrap();
    assert!(turn.projection(&id).is_err());
    assert!(direct.query_memory("approved beacon", &runtime).is_err());
    assert!(
        turn.exact(MemoryContextFollowUp::Memory, reference)
            .is_err()
    );
    assert!(
        instance
            .begin_memory_context_turn_with_dependencies(
                primary,
                None,
                "conversation",
                "next",
                RelDependencyScope::Project(selected),
            )
            .is_err()
    );
}

fn mount(rel: &Rel, phy: &Phylactery) -> (Gateway, crate::HostAdmissionAdapter, Instance) {
    let gateway = Gateway::new();
    let owner = gateway.mount_rel(rel, true).unwrap();
    let private = gateway.mount_phylactery(phy, false).unwrap();
    let (admission, _) = TrustedHostAdmission::new([HostCredentialBinding::new(
        "context-fixture",
        TOKEN,
        [
            OwnerGrant::OperateRel(owner),
            OwnerGrant::ManageRel(owner),
            OwnerGrant::ViewPhylactery(private),
        ],
    )])
    .install(&gateway)
    .unwrap();
    let instance = admission.authenticate(TOKEN).unwrap();
    (gateway, admission, instance)
}

fn seed(rel_path: &Path, phy_path: &Path) -> (Rel, Phylactery, MemoryId, MemoryId) {
    let rel = Rel::create(rel_path).unwrap();
    let phy = Phylactery::create(phy_path).unwrap();
    let (gateway, admission, instance) = mount(&rel, &phy);
    let owner = rel.owner_id();
    let work = instance.workspace_management(owner).unwrap();
    let primary = work
        .create_memory(
            "Quasar flag".into(),
            "Quasar sets the packet bit for outgoing updates.".into(),
            "fact".into(),
            "note".into(),
            EARLY,
        )
        .unwrap();
    let secondary = work
        .create_memory(
            "Side note".into(),
            "A supporting link for later inspection.".into(),
            "fact".into(),
            "note".into(),
            EARLY,
        )
        .unwrap();
    let decode = |id: &str| {
        MemoryId(std::array::from_fn(|i| {
            u8::from_str_radix(&id[2 * i..2 * i + 2], 16).unwrap()
        }))
    };
    let (first, link) = (decode(&primary.id), decode(&secondary.id));
    work.change_memory_association(
        instance
            .semantic_graph_inspection_cut(owner, OwnerKind::Rel)
            .unwrap(),
        MemoryAssociationRequest {
            request_id: "link-context-fixture".into(),
            source_id: first,
            target_id: link,
            source_revision: primary.revision,
            target_revision: secondary.revision,
            expected_edge_id: None,
            expected_edge_revision: None,
            action: MemoryAssociationAction::Link,
        },
    )
    .unwrap();
    drop((work, instance, admission, gateway));
    {
        let mut file = reliquary_container::Container::open_writer_as(
            rel_path,
            reliquary_container::FileKind::Reliquary,
        )
        .unwrap();
        let mut store = FreshnessStore::open(&file).unwrap();
        for id in [first, link] {
            store
                .create_birth(&mut file, FreshnessMemoryId(id.0), 0, true)
                .unwrap();
        }
    }
    {
        let mut writer = RelWriter::open_path_current(rel_path).unwrap();
        for index in 0..11 {
            let id = format!("source-{index}");
            let previous = (index > 0).then(|| format!("source-{}", index - 1));
            let (created, text) = if index == 10 {
                (
                    LATE,
                    "The accepted release rule is to set the Quasar bit on outgoing packets.",
                )
            } else {
                (
                    EARLY + index,
                    "An older recorded discussion about the Quasar launch.",
                )
            };
            writer
                .accept_turn_and_advance_branch(
                    TurnInput {
                        id: id.clone(),
                        conversation_id: "history".into(),
                        parent_id: previous,
                        role: "user".into(),
                        principal_id: None,
                        timestamp_ns: created,
                        content: text.into(),
                        attachments: vec![],
                        project_attachments: vec![],
                    },
                    Branch {
                        id: "main".into(),
                        conversation_id: "history".into(),
                        leaf_node_id: id,
                        canonical: true,
                    },
                )
                .unwrap();
        }
        let memory = writer
            .read_session()
            .memory_history(first)
            .unwrap()
            .unwrap()
            .revisions
            .pop()
            .unwrap();
        let mut private = PhyWriter::open_path_current(phy_path).unwrap();
        private
            .import_accepted_memory_revision(1, EARLY, &memory)
            .unwrap();
    }
    (rel, phy, first, link)
}

#[test]
fn context_package_gates_followups_and_recovers_one_rel_award() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join(".test-tmp")
        .join(format!("memory-context-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&dir).unwrap();
    #[cfg(feature = "profile-diagnostics")]
    let diagnostic_log = diagnostics::install_profile_log(&dir).unwrap();
    let rel_path = dir.join("test.rel");
    let phy_path = dir.join("test.phy");
    let (rel, phy, first, link) = seed(&rel_path, &phy_path);
    if let Some(fixture) = std::env::var_os("RELIQUARY_TEST_MEMORY_CONTEXT_FIXTURE_DIR") {
        let fixture = std::path::PathBuf::from(fixture);
        fs::create_dir(&fixture).unwrap();
        fs::copy(&rel_path, fixture.join("fixture.rel")).unwrap();
        fs::copy(&phy_path, fixture.join("fixture.phy")).unwrap();
    }
    let owner = rel.owner_id();
    let active = ActivePhyRecall::new(phy.owner_id());
    let before_phy = fs::read(&phy_path).unwrap();
    let (gateway, admission, instance) = mount(&rel, &phy);
    let runtime = ConfiguredRuntime::hosted(
        Arc::new(Script {
            rel: owner.to_string(),
            rounds: Mutex::new(BTreeMap::new()),
        }),
        Arc::new(TestEmbedding),
        HostedInferenceIdentity::new(
            "test",
            "context-fixture",
            "test",
            "embedding-test",
            2,
            HostedEmbeddingInputSemantics::Shared,
            EmbeddingNormalization::L2,
        )
        .unwrap(),
    )
    .unwrap();
    instance
        .publish_archive_vectors(owner, &runtime, None)
        .unwrap()
        .unwrap();
    // The standalone route can read a known source before any Context call,
    // then reuse checked evidence from a prior package without a delivery receipt.
    drop((instance, admission, gateway));
    let before_inspection = fs::read(&rel_path).unwrap();
    let (gateway, admission, instance) = mount(&rel, &phy);
    let mut inspection = instance
        .begin_context_inspection(owner, Some(active.clone()), RelDependencyScope::All)
        .unwrap();
    let archive = ContextSourceReference::Archive {
        owner_id: owner,
        conversation: "history".into(),
        start_node: "source-10".into(),
        end_node: "source-10".into(),
        generation: None,
        archive_version: None,
        start_byte: Some(4),
        end_byte: Some(25),
    };
    let exact = inspection
        .exact(MemoryContextFollowUp::Archive, &archive)
        .unwrap();
    assert_eq!(
        exact["result"]["data"][0]["content"],
        "accepted release rule"
    );
    let clock = || MemoryContextClock {
        request_time_ns: NOW,
        calendar_zone: "UTC",
    };
    let initial = inspection
        .retrieve("standalone", &[], 0, clock(), &runtime, || true)
        .unwrap();
    let citation = &initial.claims[0].references[0];
    let evidence = initial.evidence[citation].clone();
    let follow_up = inspection
        .retrieve(
            "standalone follow-up",
            &[evidence],
            0,
            clock(),
            &runtime,
            || true,
        )
        .unwrap();
    assert_eq!(follow_up.claims[0].text, initial.claims[0].text);
    drop((inspection, instance, admission, gateway));
    assert_eq!(fs::read(&rel_path).unwrap(), before_inspection);
    assert_eq!(fs::read(&phy_path).unwrap(), before_phy);
    let (gateway, admission, instance) = mount(&rel, &phy);

    let status = Arc::new(Mutex::new(BTreeMap::new()));
    let connect = |admission: &crate::HostAdmissionAdapter| {
        let status = status.clone();
        admission.connect_memory_context_host(move |operation| {
            Ok(status
                .lock()
                .unwrap()
                .get(operation)
                .cloned()
                .unwrap_or(MemoryDeliveryStatus::Unknown))
        })
    };
    let router = connect(&admission);
    let mut turn = instance
        .begin_memory_context_turn(Some(owner), Some(active.clone()), "conversation", "first")
        .unwrap();
    let live = turn.live_status_reader();
    let other_turn = instance
        .begin_memory_context_turn(Some(owner), Some(active.clone()), "conversation", "second")
        .unwrap();
    let other_live = other_turn.live_status_reader();
    let before = fs::metadata(&rel_path).unwrap().len();
    let score = |id| {
        instance
            .workspace_management(owner)
            .unwrap()
            .memory(id)
            .unwrap()
            .freshness
            .unwrap()
    };
    assert_eq!(score(first), 99);
    let clock = || MemoryContextClock {
        request_time_ns: NOW,
        calendar_zone: "UTC",
    };
    let id = turn
        .retrieve("main", &[], clock(), &runtime, &router, || true)
        .unwrap();
    let projection = turn.projection(&id).unwrap();
    let package: Value = serde_json::from_str(&projection.content).unwrap();
    let reference = package["claims"][0]["references"][0].as_str().unwrap();
    assert_eq!(
        turn.exact(MemoryContextFollowUp::Memory, reference)
            .unwrap_err()
            .kind(),
        ProductErrorKind::Unauthorized
    );
    let first_delivery = turn.prepare_delivery(&[projection], &router).unwrap();
    let operation = first_delivery.operation;
    assert!(first_delivery.opens_exact_tools);
    let diagnostic_reference = OperationReference::new();
    let waiting = live.snapshot().unwrap();
    assert_eq!(waiting.items[0].state, crate::LiveState::Waiting);
    assert_eq!(
        waiting.items[0].waiting_on,
        Some(crate::LiveWaitReason::Delivery)
    );
    assert!(other_live.snapshot().unwrap().items.is_empty());
    assert!(
        instance
            .live_status(owner, OwnerKind::Rel)
            .unwrap()
            .items
            .is_empty()
    );
    drop(other_turn);
    assert_eq!(
        other_live.snapshot().unwrap_err().kind(),
        ProductErrorKind::Stale
    );
    assert_eq!(
        with_operation_reference(diagnostic_reference, || {
            turn.resolve_delivery(&operation.stable_id, &router)
                .unwrap()
        }),
        Delivery::Pending
    );
    assert!(!turn.has_exact_tools());
    let pending = &live.snapshot().unwrap().items[0];
    assert_eq!(pending.state, crate::LiveState::Waiting);
    assert_eq!(pending.operation_ref, Some(diagnostic_reference));
    assert_eq!(
        pending.diagnostic.unwrap().code(),
        crate::diagnostics::DiagnosticCode::DeliveryUnconfirmed
    );
    assert_eq!(score(first), 99);
    assert_eq!(fs::metadata(&rel_path).unwrap().len(), before);
    status.lock().unwrap().insert(
        operation.stable_id.clone(),
        MemoryDeliveryStatus::Confirmed(operation.clone()),
    );
    assert_eq!(
        with_operation_reference(diagnostic_reference, || {
            turn.resolve_delivery(&operation.stable_id, &router)
                .unwrap()
        }),
        Delivery::Confirmed {
            recorded_memory_use: true
        }
    );
    assert!(turn.has_exact_tools());
    assert_eq!(
        live.snapshot().unwrap().items[0].state,
        crate::LiveState::Complete
    );
    assert_eq!(score(first), 100);
    assert_eq!(score(link), 99);
    let exact = turn
        .exact(MemoryContextFollowUp::Memory, reference)
        .unwrap();
    let exact = turn
        .prepare_delivery(&[turn.projection(&exact).unwrap()], &router)
        .unwrap()
        .operation;
    status.lock().unwrap().insert(
        exact.stable_id.clone(),
        MemoryDeliveryStatus::Confirmed(exact.clone()),
    );
    assert_eq!(
        turn.resolve_delivery(&exact.stable_id, &router).unwrap(),
        Delivery::Confirmed {
            recorded_memory_use: false
        }
    );

    {
        let work = instance.workspace_management(owner).unwrap();
        let side_note = work.memory(link).unwrap();
        let body = MemoryBodyId(std::array::from_fn(|i| {
            u8::from_str_radix(&side_note.body_id[2 * i..2 * i + 2], 16).unwrap()
        }));
        work.correct_memory_at_cut(
            instance
                .semantic_graph_inspection_cut(owner, OwnerKind::Rel)
                .unwrap(),
            CorrectMemoryRequest {
                request_id: "replace-context-side-note".into(),
                memory_id: link,
                expected_revision: side_note.revision,
                expected_body_id: body,
                title: "Replacement note".into(),
                content: "This supersedes the earlier note.".into(),
                created_at_ns: NOW,
            },
        )
        .unwrap();
    }

    let mut next = instance
        .begin_memory_context_turn(Some(owner), Some(active.clone()), "conversation", "next")
        .unwrap();
    assert_eq!(
        next.exact(MemoryContextFollowUp::Memory, reference)
            .unwrap_err()
            .kind(),
        ProductErrorKind::Unauthorized
    );
    let earlier = EarlierMemoryContextPackage {
        package_id: id,
        delivery_id: operation.stable_id.clone(),
    };
    let later = next
        .retrieve("earlier", &[earlier], clock(), &runtime, &router, || true)
        .unwrap();
    let later = next.projection(&later).unwrap();
    let package: Value = serde_json::from_str(&later.content).unwrap();
    assert_eq!(
        package["gaps"],
        json!(["One source from the earlier package is unavailable."])
    );
    let rejected = next.prepare_delivery(&[later], &router).unwrap().operation;
    status
        .lock()
        .unwrap()
        .insert(rejected.stable_id.clone(), MemoryDeliveryStatus::Rejected);
    assert_eq!(
        next.resolve_delivery(&rejected.stable_id, &router).unwrap(),
        Delivery::Rejected
    );
    assert!(!next.has_exact_tools());

    drop((turn, next, instance, admission, gateway));
    let stopped = fs::read(&rel_path).unwrap();
    assert_eq!(fs::read(&phy_path).unwrap(), before_phy);
    {
        let (gateway, admission, instance) = mount(&rel, &phy);
        let router = connect(&admission);
        let mut resumed = instance
            .begin_memory_context_turn(Some(owner), Some(active), "conversation", "first")
            .unwrap();
        assert_eq!(
            resumed
                .resolve_delivery(&operation.stable_id, &router)
                .unwrap(),
            Delivery::Confirmed {
                recorded_memory_use: false
            }
        );
        assert!(resumed.has_exact_tools());
        drop((resumed, instance, admission, gateway));
    }
    assert_eq!(fs::read(&rel_path).unwrap(), stopped);
    let session = RelSession::open_path_current(&rel_path).unwrap();
    assert_eq!(
        session
            .accepted_external_use(&operation.stable_id)
            .unwrap()
            .sources,
        vec![FreshnessMemoryId(first.0)]
    );
    assert!(session.accepted_external_use(&exact.stable_id).is_none());
    drop(session);
    #[cfg(feature = "profile-diagnostics")]
    {
        drop(diagnostic_log);
        let log = fs::read_to_string(dir.join("diagnostics.jsonl")).unwrap();
        let reference = diagnostic_reference.to_string();
        let outcomes: Vec<Value> = log
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .filter(|row| row["operation_ref"] == reference)
            .collect();
        assert_eq!(outcomes.len(), 2);
        assert_eq!(outcomes[0]["phase"], "delivery");
        assert_eq!(outcomes[0]["outcome"], "deferred");
        assert_eq!(outcomes[0]["code"], "delivery_unconfirmed");
        assert_eq!(outcomes[0]["action"], "reconcile");
        assert_eq!(outcomes[1]["outcome"], "completed");
    }
    fs::remove_dir_all(dir).unwrap();
}

#[path = "tests/local_performance.rs"]
mod local_performance;
