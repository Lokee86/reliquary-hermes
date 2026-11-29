use reliquary_memory::{
    EgoContextOptions, EgoIdentityDraft, EgoIdentityPolicy, EgoPinPatch, EgoPinPriority, EgoScope,
    Gateway, HostCredentialBinding, OwnerGrant, OwnerKind, Phylactery, Rel, RelDependencyScope,
    TrustedHostAdmission,
};
use std::{fs, path::PathBuf, sync::Barrier};

#[test]
fn shared_private_owner_preserves_agent_experience_and_selected_project_context() {
    let fixture = Fixture::new();
    let phy_path = fixture.0.join("shared.phy");
    let phy = Phylactery::create(&phy_path).unwrap().owner_id();
    let (project_one, project_two) = {
        let setup = Gateway::new();
        let projects = ["first", "second"].map(|name| {
            setup
                .mount_rel(
                    &Rel::create(fixture.0.join(format!("{name}.rel"))).unwrap(),
                    true,
                )
                .unwrap()
        });
        let token = "trusted-shared-project-fixture-000";
        let (auth, _control) = TrustedHostAdmission::new([HostCredentialBinding::new(
            "project-editor",
            token,
            projects.map(OwnerGrant::OperateRel),
        )])
        .install(&setup)
        .unwrap();
        let operator = auth.authenticate(token).unwrap();
        for (owner, pin) in projects.into_iter().zip([
            "Knowledge for the first project",
            "Knowledge for the second project",
        ]) {
            operator
                .pin_anchor(EgoScope::Rel(owner), pin.into(), None)
                .unwrap();
        }
        (projects[0], projects[1])
    };
    let mount_profile = |name: &str, project_grants: &[reliquary_memory::OwnerId]| {
        let gateway = Gateway::new();
        let rel = gateway
            .mount_rel(
                &Rel::create(fixture.0.join(format!("{name}.rel"))).unwrap(),
                true,
            )
            .unwrap();
        assert_eq!(
            gateway
                .mount_shared_phylactery_path(&phy_path, true, Some(phy))
                .unwrap(),
            phy
        );
        for (file, owner) in [("first.rel", project_one), ("second.rel", project_two)] {
            gateway
                .mount_owner_path(&fixture.0.join(file), OwnerKind::Rel, false, Some(owner))
                .unwrap();
        }
        let token = format!("shared-phy-local-fixture-credential-{name}");
        let (auth, control) = TrustedHostAdmission::new([HostCredentialBinding::new(
            name,
            &token,
            [
                OwnerGrant::OperateRel(rel),
                OwnerGrant::ManageRel(rel),
                OwnerGrant::OperatePhylactery(phy),
            ]
            .into_iter()
            .chain(project_grants.iter().copied().map(OwnerGrant::ViewRel)),
        )])
        .install(&gateway)
        .unwrap();
        (rel, auth.authenticate(&token).unwrap(), control)
    };
    let (a, first, _a_control) = mount_profile("agent-a", &[project_one, project_two]);
    let (b, second, _b_control) = mount_profile("agent-b", &[project_one, project_two]);
    let (ordinary, assistant, _ordinary_control) = mount_profile("assistant", &[]);
    let identity = assistant
        .create_ego_identity(phy, "Local identity".into(), "Ordinary personality".into())
        .unwrap();
    assistant
        .select_ego_identity(phy, 0, Some((identity.id, identity.revision)))
        .unwrap();
    for (agent, rel, pin) in [
        (&first, a, "Experience from agent A"),
        (&second, b, "Experience from agent B"),
    ] {
        agent
            .workspace_management(rel)
            .unwrap()
            .replace_rel_dependencies(0, &[project_one, project_two])
            .unwrap();
        agent
            .pin_anchor(EgoScope::Rel(rel), pin.into(), None)
            .unwrap();
    }
    let barrier = Barrier::new(2);
    std::thread::scope(|thread| {
        for (agent, pin) in [
            (&first, "Personal pin from A"),
            (&second, "Personal pin from B"),
        ] {
            let barrier = &barrier;
            thread.spawn(move || {
                barrier.wait();
                agent
                    .pin_anchor(EgoScope::Phy(phy), pin.into(), None)
                    .unwrap();
            });
        }
    });
    for (agent, rel, own, foreign) in [
        (&first, a, "agent A", "agent B"),
        (&second, b, "agent B", "agent A"),
    ] {
        let context = |dependencies| {
            agent
                .ego_context_with_options(
                    Some(rel),
                    phy,
                    "",
                    None,
                    EgoContextOptions {
                        budget: 1024,
                        identity: EgoIdentityPolicy::Exclude,
                        dependencies,
                    },
                    |contents| {
                        assert!(!contents.contains(&identity.text));
                        contents.len()
                    },
                )
                .unwrap()
        };
        let selected = context(RelDependencyScope::Project(project_one));
        assert_eq!(selected.identity, None);
        assert!(selected.standing_context.contains(own));
        assert!(!selected.standing_context.contains(foreign));
        assert!(selected.standing_context.contains("Personal pin from A"));
        assert!(selected.standing_context.contains("Personal pin from B"));
        assert!(
            selected
                .standing_context
                .contains("Knowledge for the first project")
        );
        assert!(
            !selected
                .standing_context
                .contains("Knowledge for the second project")
        );
        assert_eq!(selected.token_count, selected.standing_context.len());
        let changed = context(RelDependencyScope::Project(project_two));
        assert!(changed.standing_context.contains(own));
        assert!(
            !changed
                .standing_context
                .contains("Knowledge for the first project")
        );
        assert!(
            changed
                .standing_context
                .contains("Knowledge for the second project")
        );
        let unscoped = context(RelDependencyScope::PrimaryOnly);
        assert!(unscoped.standing_context.contains(own));
        assert!(!unscoped.standing_context.contains("project"));
    }
    assert!(first.ego_pins(EgoScope::Rel(b)).is_err());
    assert!(
        first
            .pin_anchor(EgoScope::Rel(project_one), "Project write".into(), None)
            .is_err()
    );
    assert!(
        assistant
            .scoped_rel_dependencies(ordinary, RelDependencyScope::Project(project_one))
            .is_err()
    );
    assert_eq!(
        assistant
            .ego_context(Some(ordinary), phy, "", None, 1024, str::len)
            .unwrap()
            .identity,
        Some(identity.text)
    );
}

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join(".test-tmp")
            .join(format!("ego-controls-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn mounted_controls_keep_pins_addressable_and_bind_approval_to_exact_identity() {
    let fixture = Fixture::new();
    let gateway = Gateway::new();
    let rel = gateway
        .mount_rel(&Rel::create(fixture.0.join("work.rel")).unwrap(), true)
        .unwrap();
    let phy_path = fixture.0.join("person.phy");
    let phy = gateway
        .mount_phylactery(&Phylactery::create(&phy_path).unwrap(), true)
        .unwrap();
    const EDIT: &str = "ego-edit-fixture-local-authority-0001";
    const VIEW: &str = "ego-view-fixture-local-authority-0001";
    let (auth, control) = TrustedHostAdmission::new([
        HostCredentialBinding::new(
            "editor",
            EDIT,
            [
                OwnerGrant::OperateRel(rel),
                OwnerGrant::OperatePhylactery(phy),
            ],
        ),
        HostCredentialBinding::new(
            "viewer",
            VIEW,
            [OwnerGrant::ViewRel(rel), OwnerGrant::ViewPhylactery(phy)],
        ),
    ])
    .install(&gateway)
    .unwrap();
    let editor = auth.authenticate(EDIT).unwrap();
    let viewer = auth.authenticate(VIEW).unwrap();
    let rel_scope = EgoScope::Rel(rel);
    let phy_scope = EgoScope::Phy(phy);
    let lower = editor
        .pin_anchor(
            rel_scope,
            "Keep a local changelog.".into(),
            Some(EgoPinPriority::Low),
        )
        .unwrap();
    let higher = editor
        .pin_anchor(
            phy_scope,
            "Use metric units.".into(),
            Some(EgoPinPriority::High),
        )
        .unwrap();
    let input = viewer
        .ego_context(Some(rel), phy, "", None, 40, str::len)
        .unwrap();
    assert!(input.standing_context.contains(&higher.text));
    assert!(!input.standing_context.contains(&lower.text));
    assert_eq!(viewer.ego_pins(rel_scope).unwrap(), [lower.clone()]);
    let patch = EgoPinPatch {
        text: None,
        priority: Some(EgoPinPriority::Normal),
    };
    assert!(
        viewer
            .modify_anchor(rel_scope, lower.id, lower.revision, patch.clone())
            .is_err()
    );
    let edited = editor
        .modify_anchor(rel_scope, lower.id, lower.revision, patch.clone())
        .unwrap();
    assert_eq!(edited.text, lower.text);
    assert_eq!(edited.priority, EgoPinPriority::Normal);
    assert!(
        editor
            .modify_anchor(rel_scope, lower.id, lower.revision, patch)
            .is_err()
    );

    let old = editor
        .create_ego_identity(phy, "Editorial".into(), "Use plain language.".into())
        .unwrap();
    editor
        .select_ego_identity(phy, 0, Some((old.id, old.revision)))
        .unwrap();
    let standard = viewer
        .ego_context(Some(rel), phy, "", None, 40, str::len)
        .unwrap();
    assert_eq!(standard.identity.as_deref(), Some(old.text.as_str()));
    assert!(standard.standing_context.is_empty());
    let agent = viewer
        .ego_context_with_options(
            Some(rel),
            phy,
            "",
            None,
            EgoContextOptions {
                budget: 40,
                identity: EgoIdentityPolicy::Exclude,
                dependencies: RelDependencyScope::All,
            },
            |text| {
                assert!(!text.contains(&old.text));
                text.len()
            },
        )
        .unwrap();
    assert_eq!(agent.identity, None);
    assert_eq!(agent.token_count, agent.standing_context.len());
    assert!(agent.standing_context.contains(&higher.text));
    let draft = EgoIdentityDraft {
        id: old.id,
        revision: old.revision,
        name: old.name.clone(),
        text: "Explain tradeoffs plainly.".into(),
    };
    let prepared = editor.prepare_ego_identity(phy, draft.clone()).unwrap();
    let for_other_credential = editor.prepare_ego_identity(phy, draft).unwrap();
    assert!(
        viewer
            .approve_ego_identity(phy, for_other_credential)
            .is_err()
    );
    assert_eq!(
        viewer
            .ego_context(Some(rel), phy, "", None, 200, str::len)
            .unwrap()
            .identity,
        Some(old.text)
    );
    let changed = editor.approve_ego_identity(phy, prepared).unwrap();
    assert_eq!(
        viewer
            .ego_context(Some(rel), phy, "", None, 200, str::len)
            .unwrap()
            .identity,
        Some(changed.text)
    );
    assert!(control.quiesce_writable_phylactery(&viewer, phy).is_err());
    let (other_admission, _) = TrustedHostAdmission::new([HostCredentialBinding::new(
        "alternate editor",
        "ego-edit-fixture-separate-authorization-0002",
        [OwnerGrant::OperatePhylactery(phy)],
    )])
    .install(&gateway)
    .unwrap();
    let outsider = other_admission
        .authenticate("ego-edit-fixture-separate-authorization-0002")
        .unwrap();
    assert!(control.quiesce_writable_phylactery(&outsider, phy).is_err());
    control.quiesce_writable_phylactery(&editor, phy).unwrap();
    assert_eq!(viewer.ego_pins(rel_scope).unwrap(), [edited]);
    assert!(viewer.ego_pins(phy_scope).is_err());
    assert_eq!(
        gateway
            .mount_owner_path(&phy_path, OwnerKind::Phylactery, true, Some(phy))
            .unwrap(),
        phy
    );
    assert_eq!(viewer.ego_pins(phy_scope).unwrap(), [higher]);
    control.revoke(VIEW).unwrap();
    assert!(
        viewer
            .ego_context(Some(rel), phy, "", None, 200, str::len)
            .is_err()
    );
}
