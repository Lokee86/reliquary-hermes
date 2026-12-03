//! Run one isolated owner-open measurement on a disposable file.
//! Build with `cargo build --locked --offline --release --example local_performance_open --features profile-diagnostics`.
//!
//! Usage:
//! `local_performance_open [--hold-for-sample] <rel|phy> <read|seed|append> <owner-path> <new-diagnostics-dir> <expected-owner-id|-> [<memory-id> <memory-revision> <conversation-id> <node-id>]`
//!
//! Use separate processes and fresh diagnostics directories. Use the normal
//! writer mount with `seed` to measure REL admission and publish a checkpoint
//! during clean quiescence. The `append` action commits a bounded write and
//! exits without quiescing so the next `seed` must replay its suffix against
//! the same physical file. The read-only mount uses a full replay.
//!
//! The optional selectors request one exact retained Memory revision and one
//! exact Archive turn from the mounted REL. Reports contain no corpus text or
//! selector strings. With `--hold-for-sample`, the process first flushes a
//! `MOUNTED` line and waits for a newline on stdin after the timed mount.

use reliquary_memory::{
    CreateMemoryRequest, Gateway, HostCredentialBinding, InspectionItem, InspectionQuery, MemoryId,
    OwnerGrant, OwnerId, OwnerInfo, OwnerKind, TrustedHostAdmission, WorkspaceManagement,
    diagnostics,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    env,
    ffi::{OsStr, OsString},
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    process,
    time::Instant,
};
use uuid::Uuid;

type Result<T> = std::result::Result<T, &'static str>;

const USAGE: &str = "usage: local_performance_open [--hold-for-sample] <rel|phy> <read|seed|append> <owner-path> <new-diagnostics-dir> <expected-owner-id|-> [<memory-id> <memory-revision> <conversation-id> <node-id>]";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Read,
    Seed,
    Append,
}

struct Command {
    hold_for_sample: bool,
    kind: OwnerKind,
    mode: Mode,
    path: PathBuf,
    diagnostics_dir: PathBuf,
    expected: Option<OwnerId>,
    witness: Option<Witness>,
}

struct Witness {
    memory_id: MemoryId,
    memory_revision: u64,
    conversation: String,
    node: String,
}

fn utf8(arg: &OsStr) -> Result<&str> {
    arg.to_str().ok_or(USAGE)
}

fn parse_memory_id(value: &str) -> Result<MemoryId> {
    if value.len() != 64 || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err("invalid witness Memory ID");
    }
    let mut bytes = [0; 32];
    for (index, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&value[index * 2..][..2], 16)
            .map_err(|_| "invalid witness Memory ID")?;
    }
    Ok(MemoryId(bytes))
}

impl Command {
    fn parse(args: &[OsString]) -> Result<Self> {
        let (hold_for_sample, args) = match args {
            [flag, rest @ ..] if flag == "--hold-for-sample" => (true, rest),
            _ => (false, args),
        };
        let [kind, mode, path, diagnostics_dir, expected, witness @ ..] = args else {
            return Err(USAGE);
        };
        let kind = match utf8(kind)? {
            "rel" => OwnerKind::Rel,
            "phy" => OwnerKind::Phylactery,
            _ => return Err(USAGE),
        };
        let mode = match utf8(mode)? {
            "read" => Mode::Read,
            "seed" => Mode::Seed,
            "append" => Mode::Append,
            _ => return Err(USAGE),
        };
        let expected = match utf8(expected)? {
            "-" => None,
            id => Some(id.parse().map_err(|_| "invalid expected owner ID")?),
        };
        let witness = match witness {
            [] => None,
            [id, revision, conversation, node] if kind == OwnerKind::Rel => Some(Witness {
                memory_id: parse_memory_id(utf8(id)?)?,
                memory_revision: utf8(revision)?
                    .parse()
                    .map_err(|_| "invalid witness Memory revision")?,
                conversation: utf8(conversation)?.to_owned(),
                node: utf8(node)?.to_owned(),
            }),
            _ => return Err(USAGE),
        };
        if kind == OwnerKind::Phylactery && mode != Mode::Read {
            return Err("PHY supports the read measurement");
        }
        if mode == Mode::Append && expected.is_none() {
            return Err("append requires an expected owner ID");
        }
        Ok(Self {
            hold_for_sample,
            kind,
            mode,
            path: path.into(),
            diagnostics_dir: diagnostics_dir.into(),
            expected,
            witness,
        })
    }
}

#[derive(Deserialize)]
struct Admission {
    operation: String,
    phase: String,
    outcome: String,
    owner_kind: Option<String>,
    open_mode: Option<String>,
    checkpoint: Option<String>,
    elapsed_ms: Option<u64>,
}

fn read_admission(directory: &Path, kind: OwnerKind) -> Result<Admission> {
    let kind = match kind {
        OwnerKind::Rel => "rel",
        OwnerKind::Phylactery => "phy",
    };
    let log = fs::read_to_string(directory.join("diagnostics.jsonl"))
        .map_err(|_| "cannot read owner admission diagnostics")?;
    let mut admission = None;
    for line in log.lines() {
        let event: Admission =
            serde_json::from_str(line).map_err(|_| "malformed owner admission diagnostics")?;
        if event.operation == "owner_open"
            && event.phase == "admission"
            && event.outcome == "completed"
            && event.owner_kind.as_deref() == Some(kind)
        {
            if admission.is_some() {
                return Err("expected one owner admission event");
            }
            admission = Some(event);
        }
    }
    admission
        .filter(|event| event.open_mode.is_some() && event.elapsed_ms.is_some())
        .ok_or("missing owner admission event")
}

fn elapsed_ms(started: Instant) -> f64 {
    started.elapsed().as_secs_f64() * 1000.0
}

fn digest(text: &str) -> String {
    blake3::hash(text.as_bytes()).to_hex().to_string()
}

impl Witness {
    fn read(&self, management: &WorkspaceManagement, owner: &OwnerInfo) -> Result<Value> {
        let memory_started = Instant::now();
        let memory = management
            .inspect(
                &InspectionQuery::Memory {
                    id: self.memory_id,
                    revision: Some(self.memory_revision),
                },
                None,
                1,
            )
            .map_err(|_| "exact Memory witness read failed")?;
        let memory_ms = elapsed_ms(memory_started);
        let [InspectionItem::Memory(revision)] = memory.items.as_slice() else {
            return Err("missing exact Memory revision witness");
        };
        if revision.revision != self.memory_revision || !revision.payload_available {
            return Err("exact Memory witness payload is unavailable");
        }

        let archive_started = Instant::now();
        let archive = management
            .inspect(
                &InspectionQuery::SourceTurn {
                    conversation: self.conversation.clone(),
                    node: self.node.clone(),
                },
                None,
                1,
            )
            .map_err(|_| "exact Archive witness read failed")?;
        let archive_ms = elapsed_ms(archive_started);
        let [InspectionItem::Turn(turn)] = archive.items.as_slice() else {
            return Err("missing exact Archive source witness");
        };
        if turn.conversation_id != self.conversation
            || turn.node_id != self.node
            || memory.cut != archive.cut
            || memory.cut.owner_id != owner.owner_id.as_bytes()
            || memory.cut.memory != owner.memory_version
            || memory.cut.graph != owner.graph_version
            || memory.cut.archive != owner.archive_version
        {
            return Err("witness disagrees with the mounted owner cut");
        }
        Ok(json!({
            "cut": memory.cut,
            "memory": {
                "revision": revision.revision,
                "memory_version": revision.memory_version,
                "body_id": revision.body_id,
                "title_blake3": digest(&revision.title),
                "content_blake3": digest(&revision.content),
            },
            "archive": {
                "availability": turn.availability,
                "archive_revision": turn.archive_revision,
                "content_id": turn.content_id,
                "content_blake3": turn.content.as_deref().map(digest),
            },
            "phases_ms": {"memory": memory_ms, "archive": archive_ms},
        }))
    }
}

fn hold_for_sample() -> Result<()> {
    let mut stdout = io::stdout().lock();
    writeln!(stdout, "MOUNTED").map_err(|_| "cannot write mount sample marker")?;
    stdout
        .flush()
        .map_err(|_| "cannot flush mount sample marker")?;
    let mut input = String::new();
    io::stdin()
        .read_line(&mut input)
        .map_err(|_| "cannot read mount sample acknowledgment")?;
    if !input.ends_with('\n') {
        return Err("mount sample acknowledgment needs a newline");
    }
    Ok(())
}

fn write_result(record: &Value) -> Result<()> {
    let mut stdout = io::stdout().lock();
    serde_json::to_writer(&mut stdout, record).map_err(|_| "cannot write probe result")?;
    writeln!(stdout).map_err(|_| "cannot write probe result")?;
    stdout.flush().map_err(|_| "cannot flush probe result")
}

fn run(command: Command) -> Result<()> {
    fs::create_dir(&command.diagnostics_dir).map_err(|_| "cannot create diagnostics directory")?;
    let diagnostic_log = diagnostics::install_profile_log(&command.diagnostics_dir)
        .map_err(|_| "cannot install owner admission diagnostics")?;
    let gateway = Gateway::new();
    let started = Instant::now();
    let owner = gateway
        .mount_owner_path(
            &command.path,
            command.kind,
            command.mode != Mode::Read,
            command.expected,
        )
        .map_err(|_| "owner mount failed")?;
    let mount_ms = elapsed_ms(started);
    if command.hold_for_sample {
        hold_for_sample()?;
    }
    drop(diagnostic_log);
    let admission = read_admission(&command.diagnostics_dir, command.kind)?;
    if command.mode == Mode::Append
        && (admission.open_mode.as_deref() != Some("exact_checkpoint")
            || admission.checkpoint.as_deref() != Some("accepted"))
    {
        return Err("append requires a verified exact checkpoint");
    }

    let grant = match (command.kind, command.mode) {
        (OwnerKind::Phylactery, _) => OwnerGrant::ViewPhylactery(owner),
        (OwnerKind::Rel, Mode::Read) => OwnerGrant::ViewRel(owner),
        (OwnerKind::Rel, _) => OwnerGrant::ManageRel(owner),
    };
    let token = Uuid::new_v4().to_string();
    let (admission_adapter, _control) = TrustedHostAdmission::new([HostCredentialBinding::new(
        "local-performance-open",
        token.clone(),
        [grant],
    )])
    .install(&gateway)
    .map_err(|_| "cannot install local probe admission")?;
    let instance = admission_adapter
        .authenticate(&token)
        .map_err(|_| "cannot authenticate local probe")?;

    let started = Instant::now();
    let owner_info = match command.kind {
        OwnerKind::Rel => instance.rel_info(owner),
        OwnerKind::Phylactery => instance.phylactery_info(owner),
    }
    .map_err(|_| "cannot read mounted owner information")?;
    let owner_info_ms = elapsed_ms(started);
    let management = (command.kind == OwnerKind::Rel)
        .then(|| instance.workspace_management(owner))
        .transpose()
        .map_err(|_| "cannot access mounted REL")?;
    let witness = command
        .witness
        .as_ref()
        .zip(management.as_ref())
        .map(|(witness, management)| witness.read(management, &owner_info))
        .transpose()?;

    let mut append = None;
    let mut commit_ms = None;
    let mut quiesce_ms = None;
    match command.mode {
        Mode::Read => {}
        Mode::Seed => {
            let started = Instant::now();
            management
                .as_ref()
                .ok_or("seed requires a mounted REL")?
                .quiesce()
                .map_err(|_| "cannot quiesce seeded REL")?;
            quiesce_ms = Some(elapsed_ms(started));
        }
        Mode::Append => {
            let before = fs::metadata(&command.path)
                .map_err(|_| "cannot read pre-append extent")?
                .len();
            let request = CreateMemoryRequest {
                request_id: Uuid::new_v4().to_string(),
                title: "Local performance probe".into(),
                content: "One committed synthetic Memory for a suffix replay measurement.".into(),
                category: "benchmark".into(),
                memory_type: "note".into(),
                created_at_ns: 1,
            };
            let started = Instant::now();
            let memory = management
                .as_ref()
                .ok_or("append requires a mounted REL")?
                .create_memory_with_request(request)
                .map_err(|_| "synthetic Memory commit failed")?;
            commit_ms = Some(elapsed_ms(started));
            let after = fs::metadata(&command.path)
                .map_err(|_| "cannot read post-append extent")?
                .len();
            if after <= before
                || memory.memory_version.checked_sub(1) != Some(owner_info.memory_version)
            {
                return Err("synthetic Memory did not advance the expected owner cut");
            }
            append = Some(json!({
                "memory_id": memory.id,
                "revision": memory.revision,
                "body_id": memory.body_id,
                "memory_version": memory.memory_version,
                "suffix_bytes": after - before,
            }));
        }
    }

    write_result(&json!({
        "schema_version": 1,
        "open_mode": admission.open_mode,
        "checkpoint": admission.checkpoint,
        "mount_ms": mount_ms,
        "admission_ms": admission.elapsed_ms,
        "owner": owner_info,
        "witness": witness,
        "append": append,
        "phases_ms": {
            "owner_info": owner_info_ms,
            "commit": commit_ms,
            "quiesce": quiesce_ms,
        },
    }))?;
    if command.mode == Mode::Append {
        // Keep the mounted writer alive across process exit. The normal write
        // has synced and the flushed result acknowledges it. The next process
        // can verify the existing checkpoint against this same physical file.
        process::exit(0);
    }
    Ok(())
}

fn main() -> process::ExitCode {
    match Command::parse(&env::args_os().skip(1).collect::<Vec<_>>()).and_then(run) {
        Ok(()) => process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            process::ExitCode::FAILURE
        }
    }
}
