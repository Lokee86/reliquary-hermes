"""Private queue for verified Hermes adapter work and acknowledged host receipts."""

from contextlib import closing, contextmanager
from dataclasses import dataclass, field
import os
from pathlib import Path
import sqlite3
import stat
import time

from .source import SourceSnapshot
from .memory_retention import binding as memory_binding
from .validation import MAX_WIRE_BYTES, canonical, choice, content_digest, decode, identifier, integer, obj, require, sequence


BACKPRESSURE = "source_outbox_full"
STALE = "source_generation_stale"
TERMINAL = "source_terminal"
UNAVAILABLE = "source_outbox_unavailable"
MAX_TERMINAL_BATCH = 4096
MAX_REWIND_UIDS = 4096
REMOVAL_PENDING = "source_removal_pending"
_MAX_GENERATION = (1 << 63) - 1
_MAX_SNAPSHOT_BYTES = MAX_WIRE_BYTES - 4096
_MAX_PENDING = 64
_MAX_PENDING_BYTES = 4 * MAX_WIRE_BYTES
_MAX_CANDIDATES = 8
_MAX_CANDIDATE_BYTES = _MAX_SNAPSHOT_BYTES
_APPLICATION_ID = 0x52484F42
_MAX_MANUAL_AUTO_ATTEMPTS = 5
_MAX_MANUAL_ATTEMPTS = 8
_MANUAL_WAITING = frozenset({
    "source_import_pending", "source_phy_inactive", "session_phy_inactive",
    "bound_owner_unavailable", "owner_switch_busy",
})
_MANUAL_TRANSIENT = frozenset({
    "host_unavailable", "host_timeout", "host_connection_refused", "runtime_lease_stale",
    "source_reconciliation_required", "source_fence_epoch_stale",
    "source_outbox_unavailable",
})


class SourceOutboxError(RuntimeError):
    """Fixed diagnostic for unavailable, full, stale or terminal state."""


@dataclass(frozen=True)
class SourceJob:
    kind: str
    idempotency_key: str
    session_id: str
    generation: int
    snapshot: SourceSnapshot | None = field(repr=False)
    snapshot_json: bytes | None = field(repr=False)
    reason: str | None
    _scope: tuple[str, str] = field(repr=False)
    lease_id: str | None = None
    fence_epoch: int | None = None
    manual_owner_id: str | None = None
    manual_phy_id: str | None = None
    removal_json: bytes | None = field(default=None, repr=False)
    memory_retention: dict | None = field(default=None, repr=False)


@dataclass(frozen=True)
class SourceCursor:
    session_id: str
    generation: int
    kind: str
    idempotency_key: str
    receipt: str
    snapshot_digest: str | None
    last_message_uid: str | None


_RETENTION_SCHEMA = """CREATE TABLE memory_retention (
    profile TEXT NOT NULL, principal TEXT NOT NULL, session TEXT NOT NULL,
    turn TEXT NOT NULL, generation INTEGER NOT NULL,
    binding BLOB NOT NULL, request_id BLOB NOT NULL, job_key TEXT,
    PRIMARY KEY(profile, principal, session, turn),
    UNIQUE(profile, principal, session, request_id)
) WITHOUT ROWID"""

_STOCK_SOURCE_SCHEMA = """CREATE TABLE IF NOT EXISTS stock_source_rows (
    profile TEXT NOT NULL, principal TEXT NOT NULL, session TEXT NOT NULL,
    rewind_count INTEGER NOT NULL, rows BLOB, observations BLOB,
    PRIMARY KEY(profile, principal, session),
    FOREIGN KEY(profile, principal, session) REFERENCES source_state(profile, principal, session)
) WITHOUT ROWID"""


_SCHEMA = (
    """CREATE TABLE source_state (
        profile TEXT NOT NULL, principal TEXT NOT NULL, session TEXT NOT NULL,
        generation INTEGER NOT NULL DEFAULT 0 CHECK(generation >= 0), terminal_reason TEXT,
        PRIMARY KEY(profile, principal, session)
    ) WITHOUT ROWID""",
    """CREATE TABLE source_jobs (
        sequence INTEGER PRIMARY KEY, key TEXT NOT NULL UNIQUE,
        profile TEXT NOT NULL, principal TEXT NOT NULL, session TEXT NOT NULL,
        generation INTEGER NOT NULL, kind TEXT NOT NULL CHECK(kind IN ('snapshot', 'invalidate', 'terminal', 'rewind')),
        reason TEXT, payload BLOB, snapshot_digest TEXT, last_message_uid TEXT, receipt TEXT,
        lease_id TEXT, fence_epoch INTEGER, manual_owner_id TEXT, manual_phy_id TEXT,
        manual_attempts INTEGER NOT NULL DEFAULT 0, manual_error TEXT, manual_retry_at REAL,
        FOREIGN KEY(profile, principal, session) REFERENCES source_state(profile, principal, session)
    )""",
    """CREATE INDEX source_jobs_pending ON source_jobs(profile, principal, session, sequence)
        WHERE receipt IS NULL""",
    """CREATE INDEX source_jobs_accepted ON source_jobs(profile, principal, session, sequence)
        WHERE receipt IS NOT NULL""",
    """CREATE TABLE source_removal_cursor (
        profile TEXT NOT NULL, principal TEXT NOT NULL, sequence INTEGER NOT NULL, event_id TEXT NOT NULL,
        PRIMARY KEY(profile, principal)
    ) WITHOUT ROWID""",
)


def _upgrade_removal_queue(db):
    db.execute("DROP INDEX source_jobs_pending")
    db.execute("DROP INDEX source_jobs_accepted")
    db.execute("ALTER TABLE source_jobs RENAME TO source_jobs_legacy")
    db.execute(_SCHEMA[1])
    columns = ", ".join(column["name"] for column in db.execute("PRAGMA table_info(source_jobs)"))
    db.execute(f"INSERT INTO source_jobs({columns}) SELECT {columns} FROM source_jobs_legacy")
    db.execute("DROP TABLE source_jobs_legacy")
    for statement in _SCHEMA[2:]:
        db.execute(statement)
    db.execute("PRAGMA user_version = 6")


def rewind_arguments(value):
    fields = {"event_id", "previous_head_message_uid", "last_surviving_message_uid", "removed_message_uids"}
    if "removed_uids_complete" in value:
        fields.add("removed_uids_complete")
        require(value["removed_uids_complete"] is False, "invalid_source_rewind")
    obj(value, fields)
    identifier(value["event_id"])
    for field in ("previous_head_message_uid", "last_surviving_message_uid"):
        if value[field] is not None:
            identifier(value[field])
    removed = sequence(value["removed_message_uids"], MAX_REWIND_UIDS, nonempty=True)
    for uid in removed:
        identifier(uid)
    require(len(set(removed)) == len(removed) and value["last_surviving_message_uid"] not in removed,
            "invalid_source_rewind")
    require(len(canonical(value)) <= _MAX_SNAPSHOT_BYTES, "source_wire_limit")
    return value


class SourceOutbox:
    """Durable adapter queue. The service still fences requests already in flight."""

    def __init__(self, state_dir: Path, profile_id: str, principal_id: str):
        self._scope = identifier(profile_id), identifier(principal_id)
        directory = Path(state_dir)
        require(directory.is_absolute(), "invalid_state_directory")
        self._path = directory / "source-outbox-v1.sqlite3"
        try:
            if not stat.S_ISDIR(directory.lstat().st_mode):
                raise SourceOutboxError(UNAVAILABLE)
            try:
                fd = os.open(self._path, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600)
            except FileExistsError:
                pass
            else:
                os.close(fd)
            mode = self._path.lstat().st_mode
            if not stat.S_ISREG(mode) or (os.name != "nt" and mode & 0o077):
                raise SourceOutboxError(UNAVAILABLE)
        except OSError:
            raise SourceOutboxError(UNAVAILABLE) from None
        with self._transaction(write=True) as db:
            application = db.execute("PRAGMA application_id").fetchone()[0]
            version = db.execute("PRAGMA user_version").fetchone()[0]
            if (application, version) == (0, 0):
                if db.execute("SELECT 1 FROM sqlite_master LIMIT 1").fetchone():
                    raise SourceOutboxError(UNAVAILABLE)
                for statement in _SCHEMA:
                    db.execute(statement)
                db.execute(f"PRAGMA application_id = {_APPLICATION_ID}")
                db.execute("ALTER TABLE source_jobs ADD COLUMN memory_retention BLOB")
                db.execute(_RETENTION_SCHEMA)
                db.execute("PRAGMA user_version = 7")
            elif application != _APPLICATION_ID or not 1 <= version <= 8:
                raise SourceOutboxError(UNAVAILABLE)
            elif version < 5:
                if version == 1:
                    db.execute("ALTER TABLE source_jobs ADD COLUMN lease_id TEXT")
                    db.execute("ALTER TABLE source_jobs ADD COLUMN fence_epoch INTEGER")
                if version <= 2:
                    db.execute("ALTER TABLE source_jobs ADD COLUMN manual_owner_id TEXT")
                if version <= 3:
                    db.execute("ALTER TABLE source_jobs ADD COLUMN manual_attempts INTEGER NOT NULL DEFAULT 0")
                    db.execute("ALTER TABLE source_jobs ADD COLUMN manual_error TEXT")
                    db.execute("ALTER TABLE source_jobs ADD COLUMN manual_retry_at REAL")
                # NULL preserves the original outbox key. The host resolves
                # legacy jobs against the profile's pinned initial PHY.
                db.execute("ALTER TABLE source_jobs ADD COLUMN manual_phy_id TEXT")
            if 1 <= version < 6:
                _upgrade_removal_queue(db)
            if 1 <= version < 7:
                db.execute("ALTER TABLE source_jobs ADD COLUMN memory_retention BLOB")
                db.execute(_RETENTION_SCHEMA)
                db.execute("PRAGMA user_version = 7")
            if version < 8:
                db.execute(_STOCK_SOURCE_SCHEMA)
                columns = {column["name"] for column in db.execute("PRAGMA table_info(memory_retention)")}
                if "stock_call" not in columns:
                    db.execute("ALTER TABLE memory_retention ADD COLUMN stock_call BLOB")
                db.execute("PRAGMA user_version = 8")

    @contextmanager
    def _transaction(self, *, write=False):
        try:
            # mode=rw fences an accidentally removed queue instead of opening a new empty database.
            address = self._path.as_uri() + "?mode=rw"
            with closing(sqlite3.connect(address, uri=True, timeout=0.2, isolation_level=None)) as db:
                db.row_factory = sqlite3.Row
                db.execute("PRAGMA foreign_keys = ON")
                db.execute("PRAGMA synchronous = FULL")
                db.execute("PRAGMA secure_delete = ON")
                db.execute("PRAGMA temp_store = MEMORY")
                db.execute("BEGIN IMMEDIATE" if write else "BEGIN")
                yield db
                db.commit()
        except (OSError, sqlite3.Error):
            raise SourceOutboxError(UNAVAILABLE) from None

    def _state(self, db, session_id):
        row = db.execute(
            "SELECT generation, terminal_reason FROM source_state WHERE profile=? AND principal=? AND session=?",
            (*self._scope, session_id),
        ).fetchone()
        return (0, None) if row is None else (row["generation"], row["terminal_reason"])

    def _ensure_state(self, db, session_id):
        db.execute(
            "INSERT INTO source_state(profile, principal, session) VALUES (?, ?, ?) ON CONFLICT DO NOTHING",
            (*self._scope, session_id),
        )

    def _key(self, kind, session_id, generation, snapshot_digest=None, lease_id=None, fence_epoch=None,
             manual_owner_id=None, manual_phy_id=None, memory_retention=None):
        parts = ["hermes-source-outbox-v1", *self._scope, session_id, kind, generation, snapshot_digest]
        if lease_id is not None:
            parts.extend(("reconcile", lease_id, fence_epoch))
        if manual_owner_id is not None:
            parts.extend(("manual", manual_owner_id))
            if manual_phy_id is not None:
                parts.append(manual_phy_id)
        if memory_retention is not None:
            parts.extend(("memory_retention", memory_retention))
        return content_digest(parts)

    def record_memory_retention(self, session_id, turn_id, binding, *, stock_call=None):
        session, turn = identifier(session_id), identifier(turn_id)
        binding = memory_binding(binding)
        payload = canonical(binding)
        with self._transaction(write=True) as db:
            generation, terminal = self._state(db, session)
            if terminal is not None or self._pending_removal(db, session):
                raise SourceOutboxError(REMOVAL_PENDING)
            db.execute(
                """INSERT OR IGNORE INTO memory_retention
                   (profile, principal, session, turn, generation, binding, request_id, stock_call)
                   VALUES (?, ?, ?, ?, ?, ?, ?, ?)""",
                (*self._scope, session, turn, generation, payload, bytes(binding["request_id"]),
                 canonical(stock_call) if stock_call is not None else None),
            )
            previous = db.execute(
                "SELECT binding, generation FROM memory_retention WHERE profile=? AND principal=? AND session=? AND turn=?",
                (*self._scope, session, turn),
            ).fetchone()
            if (previous is None or previous["binding"] != payload or
                    previous["generation"] != generation):
                raise SourceOutboxError(STALE)

    def memory_retention_request(self, session_id, turn_id):
        session, turn = identifier(session_id), identifier(turn_id)
        with self._transaction() as db:
            generation, terminal = self._state(db, session)
            if terminal is not None or self._pending_removal(db, session):
                return None
            intent = db.execute(
                """SELECT request_id, stock_call, rows, observations FROM memory_retention
                   LEFT JOIN stock_source_rows USING(profile, principal, session)
                   WHERE profile=? AND principal=? AND session=? AND turn=? AND generation=?
                     AND job_key IS NULL AND stock_call IS NOT NULL""",
                (*self._scope, session, turn, generation),
            ).fetchone()
        if intent is None:
            return None
        prior = intent["observations"] or intent["rows"]
        history = decode(prior)["messages"] if prior is not None else []
        return intent["request_id"].hex(), decode(intent["stock_call"]), history, intent["rows"] is not None

    def stock_history(self, session_id):
        with self._transaction() as db:
            row = db.execute(
                "SELECT COALESCE(observations, rows) FROM stock_source_rows "
                "WHERE profile=? AND principal=? AND session=?",
                (*self._scope, identifier(session_id)),
            ).fetchone()
        return decode(row[0])["messages"] if row is not None and row[0] is not None else []

    def observe_stock_rows(self, session_id, rewind_count, rows):
        with self._transaction(write=True) as db:
            session = identifier(session_id)
            if self._state(db, session)[1] is not None:
                return
            self._ensure_state(db, session)
            db.execute(
                """INSERT INTO stock_source_rows(profile, principal, session, rewind_count, observations)
                   VALUES (?, ?, ?, ?, ?) ON CONFLICT(profile, principal, session)
                   DO UPDATE SET observations=excluded.observations""",
                (*self._scope, session, rewind_count, canonical({"messages": rows})),
            )

    def pending_memory_retention(self, session_id, request_id):
        session = identifier(session_id)
        with self._transaction() as db:
            intent = db.execute(
                """SELECT r.generation, r.job_key, j.key, j.receipt FROM memory_retention r
                   LEFT JOIN source_jobs j ON r.job_key=j.key
                   WHERE r.profile=? AND r.principal=? AND r.session=? AND r.request_id=?""",
                (*self._scope, session, request_id),
            ).fetchone()
            if intent is None:
                return None
            generation, terminal = self._state(db, session)
            if (terminal is not None or generation != intent["generation"] or
                    self._pending_removal(db, session) or
                    intent["receipt"] is not None or
                    (intent["job_key"] is not None and intent["key"] is None)):
                return {"status": "unavailable", "reason": "source_unavailable"}
            return {"status": "pending_source"}

    def generation(self, session_id: str) -> int:
        with self._transaction() as db:
            return self._state(db, identifier(session_id))[0]

    def _pending_removal(self, db, session_id):
        return db.execute("""SELECT 1 FROM source_jobs WHERE profile=? AND principal=? AND session=?
                             AND kind IN ('rewind', 'terminal') AND receipt IS NULL LIMIT 1""",
                          (*self._scope, session_id)).fetchone() is not None

    def has_pending_removals(self) -> bool:
        with self._transaction() as db:
            return self._has_pending_removals(db)

    def _has_pending_removals(self, db):
        return db.execute("""SELECT 1 FROM source_jobs WHERE profile=? AND principal=?
                             AND (kind='rewind' OR (kind='terminal' AND reason='delete'))
                             AND receipt IS NULL LIMIT 1""", self._scope).fetchone() is not None

    def disclosure_cut(self):
        with self._transaction() as db:
            if self._has_pending_removals(db):
                raise SourceOutboxError(REMOVAL_PENDING)
            local = db.execute("""SELECT COALESCE(MAX(sequence), 0) FROM source_jobs
                                WHERE profile=? AND principal=? AND (kind='rewind' OR
                                (kind='terminal' AND reason='delete'))""", self._scope).fetchone()[0]
            return self._removal_cursor(db), local

    def quarantined_archive_sessions(self):
        with self._transaction() as db:
            return [row[0] for row in db.execute(
                """SELECT session FROM source_jobs WHERE profile=? AND principal=? AND kind='terminal'
                   AND reason='archive' AND receipt IS NULL""", self._scope)]

    def _release_legacy_archive(self, db, session):
        # An acknowledged archive may already have tombstoned a copy. Only
        # pending legacy archive rows can be cleared by current authority.
        deleted = db.execute("""DELETE FROM source_jobs WHERE profile=? AND principal=? AND session=?
                                AND kind='terminal' AND reason='archive' AND receipt IS NULL""",
                             (*self._scope, session)).rowcount
        if deleted:
            db.execute("""UPDATE source_state SET terminal_reason=NULL WHERE profile=? AND principal=?
                          AND session=? AND terminal_reason='archive'""", (*self._scope, session))
        return bool(deleted)

    def release_legacy_archives(self, live_sessions):
        if live_sessions:
            with self._transaction(write=True) as db:
                for session in live_sessions:
                    self._release_legacy_archive(db, session)

    def capture_state(self, session_id):
        """Return the generation plus any local fence against automatic copying."""
        session = identifier(session_id)
        with self._transaction() as db:
            generation, terminal = self._state(db, session)
            if self._pending_removal(db, session):
                return generation, REMOVAL_PENDING
            if terminal is not None:
                return generation, TERMINAL
            rewound = db.execute("""SELECT 1 FROM source_jobs WHERE profile=? AND principal=? AND session=?
                                    AND generation=? AND kind='rewind' AND receipt IS NOT NULL LIMIT 1""",
                                 (*self._scope, session, generation)).fetchone()
            return generation, "source_reconciliation_required" if generation and rewound is None else None

    def enqueue(self, snapshot: SourceSnapshot, *, generation: int, lease_id: str | None = None,
                fence_epoch: int | None = None, retention_turn=None, stock_capture=None) -> str:
        """Persist a current snapshot for an exact adapter generation."""
        require(type(snapshot) is SourceSnapshot, "invalid_source_snapshot")
        require(snapshot.profile_id == self._scope[0], "source_scope_mismatch")
        snapshot.require_current()
        session = identifier(snapshot.session_id)
        integer(generation, 0, _MAX_GENERATION)
        payload, last_uid = _snapshot_payload(snapshot)
        if lease_id is not None:
            lease_id = identifier(lease_id)
        if fence_epoch is not None:
            fence_epoch = integer(fence_epoch, 1, _MAX_GENERATION)
        require((lease_id is None) == (fence_epoch is None), "invalid_reconciliation_candidate")
        with self._transaction(write=True) as db:
            current, terminal = self._state(db, session)
            if terminal is not None:
                raise SourceOutboxError(TERMINAL)
            if self._pending_removal(db, session):
                raise SourceOutboxError(REMOVAL_PENDING)
            if current != generation:
                raise SourceOutboxError(STALE)
            intent = None
            if retention_turn is not None:
                intent = db.execute(
                    "SELECT binding, job_key FROM memory_retention "
                    "WHERE profile=? AND principal=? AND session=? AND turn=? AND generation=?",
                    (*self._scope, session, retention_turn, generation),
                ).fetchone()
            if stock_capture is not None and intent is None:
                raise SourceOutboxError(STALE)
            retention = memory_binding(decode(intent["binding"])) if intent is not None else None
            key = self._key("snapshot", session, generation, snapshot.snapshot_digest,
                            lease_id, fence_epoch, memory_retention=retention)
            if intent is not None and intent["job_key"] not in {None, key}:
                raise SourceOutboxError(STALE)
            if db.execute("SELECT 1 FROM source_jobs WHERE key=?", (key,)).fetchone():
                return key
            if lease_id is not None:
                # Keep only the newest unaccepted full view for this exact observed fence.
                db.execute("""DELETE FROM source_jobs WHERE profile=? AND principal=? AND session=?
                              AND manual_owner_id IS NULL AND lease_id IS NOT NULL AND fence_epoch < ? AND receipt IS NULL""",
                           (*self._scope, session, fence_epoch))
                db.execute("""DELETE FROM source_jobs WHERE profile=? AND principal=? AND session=?
                              AND manual_owner_id IS NULL AND lease_id=? AND fence_epoch=? AND receipt IS NULL""",
                           (*self._scope, session, lease_id, fence_epoch))
                count, size = db.execute(
                    """SELECT COUNT(*), COALESCE(SUM(length(payload)), 0) FROM source_jobs
                       WHERE profile=? AND principal=? AND receipt IS NULL AND kind='snapshot'
                       AND manual_owner_id IS NULL AND lease_id IS NOT NULL""", self._scope,
                ).fetchone()
                if count >= _MAX_CANDIDATES or size + len(payload) > _MAX_CANDIDATE_BYTES:
                    raise SourceOutboxError(BACKPRESSURE)
            else:
                count, size = db.execute(
                    """SELECT COUNT(*), COALESCE(SUM(length(payload)), 0) FROM source_jobs
                       WHERE profile=? AND principal=? AND receipt IS NULL AND kind='snapshot'
                       AND manual_owner_id IS NULL AND lease_id IS NULL""", self._scope,
                ).fetchone()
                if count >= _MAX_PENDING or size + len(payload) > _MAX_PENDING_BYTES - _MAX_CANDIDATE_BYTES:
                    raise SourceOutboxError(BACKPRESSURE)
            self._ensure_state(db, session)
            db.execute(
                """INSERT INTO source_jobs(key, profile, principal, session, generation, kind,
                   payload, snapshot_digest, last_message_uid, lease_id, fence_epoch, manual_owner_id, memory_retention)
                   VALUES (?, ?, ?, ?, ?, 'snapshot', ?, ?, ?, ?, ?, NULL, ?)""",
                (key, *self._scope, session, generation, payload, snapshot.snapshot_digest, last_uid,
                 lease_id, fence_epoch, intent["binding"] if intent is not None else None),
            )
            if stock_capture is not None:
                rewind_count, rows = stock_capture
                changed = db.execute(
                    """INSERT INTO stock_source_rows
                       (profile, principal, session, rewind_count, rows, observations)
                       VALUES (?, ?, ?, ?, ?, ?) ON CONFLICT(profile, principal, session) DO UPDATE SET
                         rewind_count=excluded.rewind_count, rows=excluded.rows, observations=excluded.observations
                       WHERE stock_source_rows.rows IS NULL OR
                             stock_source_rows.rewind_count = excluded.rewind_count""",
                    (*self._scope, session, rewind_count, canonical({"messages": rows}), canonical({"messages": rows})),
                ).rowcount
                if not changed:
                    raise SourceOutboxError(STALE)
            if intent is not None:
                db.execute(
                    "UPDATE memory_retention SET job_key=? WHERE profile=? AND principal=? AND session=? AND turn=?",
                    (key, *self._scope, session, retention_turn),
                )
        return key

    def enqueue_manual(self, snapshot: SourceSnapshot, *, owner_id: str, phy_id: str | None = None) -> str:
        """Queue one bounded snapshot for its selected owners."""
        return self.enqueue_manual_series([snapshot], owner_id=owner_id, phy_id=phy_id)

    def enqueue_manual_series(self, snapshots: list[SourceSnapshot], *, owner_id: str,
                              phy_id: str | None = None) -> str:
        """Atomically queue the complete ordered history as bounded, overlapping windows.

        Per-snapshot transport bounds remain; conversation length is not capped.
        An exact repeat is idempotent; an altered history or destination conflicts.
        """
        require(type(snapshots) is list and bool(snapshots), "invalid_source_snapshot")
        owner = identifier(owner_id)
        phy = None if phy_id is None else identifier(phy_id)
        first = snapshots[0]
        require(type(first) is SourceSnapshot and first.profile_id == self._scope[0],
                "source_scope_mismatch")
        session = identifier(first.session_id)
        generation = self.generation(session)
        prepared = []
        previous_tail = None
        for index, snapshot in enumerate(snapshots):
            require(type(snapshot) is SourceSnapshot and snapshot.profile_id == self._scope[0]
                    and snapshot.session_id == session, "source_scope_mismatch")
            snapshot.require_current()
            payload, last_uid = _snapshot_payload(snapshot)
            # Each extension repeats exactly the prior final source row and adds at least one row.
            rows = decode(b'{"messages":' + snapshot.messages_json + b'}')["messages"]
            if index:
                require(len(rows) > 1 and rows[0] == previous_tail, "manual_import_sequence_invalid")
            previous_tail = rows[-1]
            key = self._key("snapshot", session, generation, snapshot.snapshot_digest,
                            manual_owner_id=owner, manual_phy_id=phy)
            prepared.append((key, payload, snapshot.snapshot_digest, last_uid))
        with self._transaction(write=True) as db:
            current, terminal = self._state(db, session)
            if terminal is not None:
                raise SourceOutboxError(TERMINAL)
            if self._pending_removal(db, session):
                raise SourceOutboxError(REMOVAL_PENDING)
            if current != generation:
                raise SourceOutboxError(STALE)
            prior = db.execute(
                """SELECT key, generation, manual_owner_id, manual_phy_id, snapshot_digest, receipt,
                          manual_error, manual_attempts, manual_retry_at FROM source_jobs
                   WHERE profile=? AND principal=? AND session=? AND manual_owner_id IS NOT NULL
                   ORDER BY sequence""", (*self._scope, session),
            ).fetchall()
            if prior:
                if len(prior) != len(prepared) or any(
                    row["manual_owner_id"] != owner or row["manual_phy_id"] != phy
                    or row["generation"] != generation or row["snapshot_digest"] != prepared[i][2]
                    for i, row in enumerate(prior)
                ):
                    raise SourceOutboxError("manual_import_conflict")
                for row in prior:
                    if row["receipt"] is None and row["manual_error"] and row["manual_retry_at"] is None:
                        if not _manual_retryable(row):
                            raise SourceOutboxError(row["manual_error"])
                        db.execute("UPDATE source_jobs SET manual_error=NULL WHERE key=?", (row["key"],))
                return prior[0]["key"]
            self._ensure_state(db, session)
            for key, payload, digest, last_uid in prepared:
                db.execute(
                    """INSERT INTO source_jobs(key, profile, principal, session, generation, kind,
                       payload, snapshot_digest, last_message_uid, lease_id, fence_epoch,
                       manual_owner_id, manual_phy_id)
                       VALUES (?, ?, ?, ?, ?, 'snapshot', ?, ?, ?, NULL, NULL, ?, ?)""",
                    (key, *self._scope, session, generation, payload, digest, last_uid, owner, phy),
                )
        return prepared[0][0]

    def rebind_manual(self, job: SourceJob, *, lease_id: str, fence_epoch: int | None) -> bool:
        require(job.manual_owner_id is not None, "not_manual_import")
        lease = identifier(lease_id)
        epoch = None if fence_epoch is None else integer(fence_epoch, 1, _MAX_GENERATION)
        key = self._key("snapshot", job.session_id, job.generation, job.snapshot.snapshot_digest,
                        lease if epoch is not None else None, epoch, job.manual_owner_id, job.manual_phy_id)
        with self._transaction(write=True) as db:
            row = self._job_receipt(db, job)
            if row is None or row["receipt"] is not None:
                return False
            db.execute("UPDATE source_jobs SET key=?, lease_id=?, fence_epoch=? WHERE key=? AND receipt IS NULL",
                       (key, lease, epoch, job.idempotency_key))
        return True

    def has_pending_manual(self) -> bool:
        with self._transaction() as db:
            return db.execute(
                """SELECT 1 FROM source_jobs WHERE profile=? AND principal=? AND receipt IS NULL
                   AND manual_owner_id IS NOT NULL AND (manual_error IS NULL OR manual_retry_at IS NOT NULL)
                   AND NOT EXISTS (
                     SELECT 1 FROM source_jobs predecessor
                     WHERE predecessor.profile=source_jobs.profile
                       AND predecessor.principal=source_jobs.principal
                       AND predecessor.session=source_jobs.session
                       AND predecessor.manual_owner_id IS NOT NULL
                       AND predecessor.receipt IS NULL
                       AND predecessor.sequence < source_jobs.sequence)
                   LIMIT 1""", self._scope,
            ).fetchone() is not None

    def manual_status(self, session_id: str) -> dict | None:
        """Report whole-import progress, never just the first accepted window."""
        session = identifier(session_id)
        with self._transaction() as db:
            rows = db.execute(
                """SELECT generation, key, snapshot_digest, receipt, manual_owner_id, manual_phy_id,
                          manual_attempts, manual_error, manual_retry_at FROM source_jobs
                   WHERE profile=? AND principal=? AND session=? AND manual_owner_id IS NOT NULL
                   ORDER BY sequence""", (*self._scope, session),
            ).fetchall()
        if not rows:
            return None
        last = rows[-1]
        failed = next((row for row in rows if row["receipt"] is None and
                       row["manual_error"] is not None and row["manual_retry_at"] is None), None)
        complete = all(row["receipt"] is not None for row in rows)
        return {"session_id": session, "generation": last["generation"], "idempotency_key": last["key"],
                "snapshot_digest": last["snapshot_digest"],
                "receipt": last["receipt"] if complete else None,
                "owner_id": last["manual_owner_id"], "phy_id": last["manual_phy_id"],
                "reason": failed["manual_error"] if failed else None,
                "retryable": _manual_retryable(failed) if failed else False,
                "status": "failed" if failed else "staged" if complete else "queued"}

    def _fence(self, db, session_id, generation, kind, reason=None, *, arguments=None):
        self._ensure_state(db, session_id)
        db.execute(
            "UPDATE source_state SET generation=?, terminal_reason=? WHERE profile=? AND principal=? AND session=?",
            (generation, reason, *self._scope, session_id),
        )
        db.execute(
            """DELETE FROM source_jobs WHERE profile=? AND principal=? AND session=? AND receipt IS NULL
               AND kind NOT IN ('rewind', 'terminal')""",
            (*self._scope, session_id),
        )
        if reason == "delete":
            db.execute("DELETE FROM stock_source_rows WHERE profile=? AND principal=? AND session=?",
                       (*self._scope, session_id))
        if arguments is None:
            key = self._key(kind, session_id, generation)
            payload = last_uid = None
        else:
            key = self._key(kind, session_id, generation, content_digest(arguments))
            payload = canonical(arguments)
            last_uid = arguments["last_surviving_message_uid"]
        db.execute(
            """INSERT INTO source_jobs(key, profile, principal, session, generation, kind, reason,
               payload, last_message_uid) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)""",
            (key, *self._scope, session_id, generation, kind, reason, payload, last_uid),
        )
        return key

    def invalidate(self, session_id: str) -> int:
        """Queue a new source fence and coalesce this session's older pending work."""
        session = identifier(session_id)
        with self._transaction(write=True) as db:
            generation, terminal = self._state(db, session)
            if terminal is not None:
                return generation
            if generation == _MAX_GENERATION:
                raise SourceOutboxError(UNAVAILABLE)
            generation += 1
            self._fence(db, session, generation, "invalidate")
        return generation

    def terminal(self, session_id: str, reason: str) -> str:
        """Persist one session-wide terminal intent and suppress any future enqueue."""
        return self.terminal_many([session_id], reason)[0]

    def terminal_many(self, session_ids: list[str], reason: str) -> tuple[str, ...]:
        """Commit every terminal fence from one Hermes lifecycle notice together."""
        sessions = [identifier(value) for value in sequence(session_ids, MAX_TERMINAL_BATCH, nonempty=True)]
        require(len(sessions) == len(set(sessions)), "invalid_terminal_sessions")
        choice(reason, {"delete"})
        keys = []
        with self._transaction(write=True) as db:
            for session in sessions:
                generation, terminal = self._state(db, session)
                if terminal == "archive" and self._release_legacy_archive(db, session):
                    terminal = None
                key = (self._key("terminal", session, generation) if terminal is not None else
                       self._fence(db, session, generation, "terminal", reason))
                keys.append(key)
        return tuple(keys)

    def _removal_cursor(self, db):
        row = db.execute("SELECT sequence, event_id FROM source_removal_cursor WHERE profile=? AND principal=?",
                         self._scope).fetchone()
        return (0, None) if row is None else tuple(row)

    def stock_sources(self, session_id=None):
        query = """SELECT session, rewind_count, rows FROM stock_source_rows
                   JOIN source_state USING(profile, principal, session)
                   WHERE profile=? AND principal=? AND terminal_reason IS NULL AND rows IS NOT NULL"""
        values = self._scope
        if session_id is not None:
            query += " AND session=?"
            values = (*values, identifier(session_id))
        with self._transaction() as db:
            return db.execute(query, values).fetchall()

    def apply_stock_rewind(self, session, before, payload, after, kept, rewind):
        """Queue the proven cut and advance its metadata together."""
        with self._transaction(write=True) as db:
            generation, terminal = self._state(db, session)
            if terminal is not None:
                return
            changed = db.execute(
                """UPDATE stock_source_rows SET rewind_count=?, rows=?,
                     observations=CASE WHEN ? THEN NULL ELSE observations END
                   WHERE profile=? AND principal=? AND session=? AND rewind_count=? AND rows=?""",
                (after, canonical({"messages": kept}), rewind is not None, *self._scope, session, before, payload),
            ).rowcount
            if not changed:
                raise SourceOutboxError(REMOVAL_PENDING)
            if rewind is not None:
                self._rewind(db, session, generation, rewind)

    def removal_cursor(self):
        with self._transaction() as db:
            return self._removal_cursor(db)

    def apply_committed_removals(self, receipts):
        """Advance the host cursor and persist all new fences in the same transaction."""
        with self._transaction(write=True) as db:
            cursor, last_id = self._removal_cursor(db)
            for notice in sequence(receipts, 128):
                sequence_id = integer(notice["sequence"], 1, _MAX_GENERATION)
                event_id = identifier(notice["event_id"])
                if sequence_id <= cursor:
                    require(sequence_id < cursor or event_id == last_id, "source_removal_stream_changed")
                    continue
                session = identifier(notice["session_id"])
                generation, terminal = self._state(db, session)
                kind = choice(notice["kind"], {"rewind", "delete"})
                if terminal == "archive" and self._release_legacy_archive(db, session):
                    terminal = None
                if terminal is None:
                    if kind == "delete":
                        self._fence(db, session, generation, "terminal", "delete")
                    else:
                        self._rewind(db, session, generation, notice)
                cursor, last_id = sequence_id, event_id
            if last_id is not None:
                db.execute("""INSERT INTO source_removal_cursor VALUES (?, ?, ?, ?)
                              ON CONFLICT(profile, principal) DO UPDATE SET sequence=excluded.sequence,
                              event_id=excluded.event_id""", (*self._scope, cursor, last_id))

    def _rewind(self, db, session, generation, notice):
        if generation == _MAX_GENERATION:
            raise SourceOutboxError(UNAVAILABLE)
        arguments = {field: notice[field] for field in (
            "event_id", "previous_head_message_uid", "last_surviving_message_uid", "removed_message_uids",
        )}
        removed = arguments["removed_message_uids"]
        require(type(removed) is list and bool(removed), "invalid_source_rewind")
        if len(removed) > MAX_REWIND_UIDS or len(canonical(arguments)) > _MAX_SNAPSHOT_BYTES:
            # Keep verified tails of copied and possibly in-flight windows before
            # evicting stale work. Native still validates each destination's head.
            tails = db.execute("""SELECT last_message_uid FROM source_jobs
                                  WHERE profile=? AND principal=? AND session=? AND kind='snapshot'
                                  ORDER BY sequence DESC""", (*self._scope, session))
            eligible = set(removed)
            trusted_tails = dict.fromkeys(uid for (uid,) in tails if uid in eligible)
            trusted_tails.update(dict.fromkeys(reversed(removed[-MAX_REWIND_UIDS:])))
            # The longest permitted UID still fits the signed envelope at this cap.
            selected = set(list(trusted_tails)[:min(MAX_REWIND_UIDS, _MAX_SNAPSHOT_BYTES // 132)])
            arguments["removed_message_uids"] = [uid for uid in removed if uid in selected]
            arguments["removed_uids_complete"] = False
        arguments = rewind_arguments(arguments)
        self._fence(db, session, generation + 1, "rewind", arguments=arguments)

    def next_job(self, session_id: str | None = None, *, terminal_only: bool = False,
                 fence_only: bool = False, runtime_scope: bool = False,
                 runtime_lease_id: str | None = None, manual_only: bool = False) -> SourceJob | None:
        query = ("SELECT * FROM source_jobs WHERE profile=? AND principal=? AND receipt IS NULL"
                 " AND NOT (kind='terminal' AND reason='archive')")
        bindings = self._scope
        if manual_only:
            query += (" AND manual_owner_id IS NOT NULL AND kind='snapshot'"
                      " AND (manual_error IS NULL OR manual_retry_at<=?)"
                      " AND NOT EXISTS (SELECT 1 FROM source_jobs predecessor"
                      " WHERE predecessor.profile=source_jobs.profile"
                      " AND predecessor.principal=source_jobs.principal"
                      " AND predecessor.session=source_jobs.session"
                      " AND predecessor.manual_owner_id IS NOT NULL"
                      " AND predecessor.receipt IS NULL"
                      " AND predecessor.sequence < source_jobs.sequence)")
            bindings = (*bindings, time.time())
        else:
            query += " AND manual_owner_id IS NULL"
        if terminal_only:
            query += (" AND kind='terminal' AND NOT EXISTS (SELECT 1 FROM source_jobs earlier"
                      " WHERE earlier.profile=source_jobs.profile AND earlier.principal=source_jobs.principal"
                      " AND earlier.session=source_jobs.session AND earlier.sequence<source_jobs.sequence"
                      " AND earlier.kind='rewind' AND earlier.receipt IS NULL)")
        elif fence_only:
            query += " AND kind IN ('terminal', 'rewind', 'invalidate')"
        if session_id is not None:
            query += " AND session=?"
            bindings = (*bindings, identifier(session_id))
        if runtime_scope:
            if runtime_lease_id is None:
                query += " AND lease_id IS NULL"
            else:
                query += " AND (lease_id IS NULL OR lease_id=?)"
                bindings = (*bindings, identifier(runtime_lease_id))
        query += " ORDER BY CASE kind WHEN 'terminal' THEN 0 WHEN 'rewind' THEN 0 WHEN 'invalidate' THEN 1 ELSE 2 END, " \
                 "CASE WHEN lease_id IS NOT NULL THEN 0 ELSE 1 END, sequence LIMIT 1"
        with self._transaction() as db:
            row = db.execute(query, bindings).fetchone()
        if row is None:
            return None
        try:
            payload = row["payload"]
            kind, session = row["kind"], identifier(row["session"])
            generation = integer(row["generation"], 0, _MAX_GENERATION)
            snapshot = SourceSnapshot.parse(decode(payload)) if kind == "snapshot" else None
            if snapshot is not None:
                snapshot.require_current()
                require((snapshot.profile_id, snapshot.session_id, snapshot.snapshot_digest) ==
                        (self._scope[0], session, row["snapshot_digest"]), "source_scope_mismatch")
            lease_id, fence_epoch = row["lease_id"], row["fence_epoch"]
            require(fence_epoch is None or lease_id is not None, "invalid_source_job")
            manual_owner, manual_phy = row["manual_owner_id"], row["manual_phy_id"]
            if manual_owner is None:
                require(manual_phy is None and (lease_id is None) == (fence_epoch is None), "invalid_source_job")
            if manual_phy is not None:
                manual_phy = identifier(manual_phy)
            if lease_id is not None:
                identifier(lease_id)
            if fence_epoch is not None:
                integer(fence_epoch, 1, _MAX_GENERATION)
            if manual_owner is not None:
                manual_owner = identifier(manual_owner)
                require(kind == "snapshot", "invalid_source_job")
            job_digest = (content_digest(rewind_arguments(decode(payload))) if kind == "rewind"
                          else row["snapshot_digest"])
            retention = memory_binding(decode(row["memory_retention"])) if row["memory_retention"] is not None else None
            require(row["key"] == self._key(kind, session, generation, job_digest,
                                            lease_id if fence_epoch is not None else None,
                                            fence_epoch, manual_owner, manual_phy, retention), "invalid_source_job")
        except ValueError:
            raise SourceOutboxError(UNAVAILABLE) from None
        return SourceJob(kind, row["key"], session, generation, snapshot,
                         payload if kind == "snapshot" else None, row["reason"], self._scope,
                         lease_id, fence_epoch, manual_owner, manual_phy,
                         payload if kind == "rewind" else None, retention)

    def _job_receipt(self, db, job):
        if job._scope != self._scope or (job.kind == "terminal" and job.reason == "archive"):
            return None
        generation, terminal = self._state(db, job.session_id)
        if job.kind != "rewind" and (generation != job.generation or
                                     (terminal is not None) != (job.kind == "terminal")):
            return None
        return db.execute(
            "SELECT receipt FROM source_jobs WHERE key=? AND profile=? AND principal=? AND session=? AND generation=? AND kind=?",
            (job.idempotency_key, *self._scope, job.session_id, job.generation, job.kind),
        ).fetchone()

    def is_current(self, job: SourceJob) -> bool:
        with self._transaction() as db:
            row = self._job_receipt(db, job)
            return row is not None and row["receipt"] is None

    def acknowledge(self, job: SourceJob, receipt: str) -> bool:
        """Record a correlated durable host receipt, discarding the local copy body."""
        receipt = identifier(receipt)
        with self._transaction(write=True) as db:
            row = self._job_receipt(db, job)
            if row is None:
                return False
            if row["receipt"] is not None:
                return row["receipt"] == receipt
            db.execute("UPDATE source_jobs SET receipt=?, payload=NULL, manual_error=NULL, manual_retry_at=NULL WHERE key=?",
                       (receipt, job.idempotency_key))
            if job.fence_epoch is not None and job.manual_owner_id is None:
                db.execute(
                    """DELETE FROM source_jobs WHERE profile=? AND principal=? AND session=?
                       AND kind='snapshot' AND manual_owner_id IS NULL AND lease_id IS NULL AND receipt IS NULL AND sequence <
                       (SELECT sequence FROM source_jobs WHERE key=?)""",
                    (*self._scope, job.session_id, job.idempotency_key),
                )
                db.execute(
                    """DELETE FROM source_jobs WHERE profile=? AND principal=? AND session=?
                       AND kind='snapshot' AND manual_owner_id IS NULL AND lease_id IS NOT NULL AND fence_epoch<=?
                       AND receipt IS NULL""",
                    (*self._scope, job.session_id, job.fence_epoch),
                )
        return True

    def fail_manual(self, job: SourceJob, reason: str) -> bool:
        require(job.manual_owner_id is not None, "not_manual_import")
        reason = identifier(reason)
        with self._transaction(write=True) as db:
            row = self._job_receipt(db, job)
            if row is None or row["receipt"] is not None:
                return False
            current = db.execute("SELECT manual_attempts FROM source_jobs WHERE key=?",
                                 (job.idempotency_key,)).fetchone()
            # Keep the exact payload while its owner or preceding window is paused.
            waiting = reason in _MANUAL_WAITING
            attempts = current[0] if waiting else current[0] + 1
            transient = reason in _MANUAL_TRANSIENT
            retry_at = (time.time() + 2 if waiting else
                        time.time() + 2 ** (attempts - 1)
                        if transient and attempts < _MAX_MANUAL_AUTO_ATTEMPTS else None)
            db.execute(
                """UPDATE source_jobs SET manual_attempts=?, manual_error=?, manual_retry_at=?,
                   payload=CASE WHEN ? THEN payload ELSE NULL END WHERE key=?""",
                (attempts, reason, retry_at, waiting or
                 (transient and attempts < _MAX_MANUAL_ATTEMPTS), job.idempotency_key),
            )
        return True

    def discard_candidate(self, job: SourceJob) -> bool:
        """Drop only a rejected, still-pending reconciliation candidate."""
        require(job.lease_id is not None and job.fence_epoch is not None, "not_reconciliation_candidate")
        with self._transaction(write=True) as db:
            row = self._job_receipt(db, job)
            if row is None or row["receipt"] is not None:
                return False
            db.execute("DELETE FROM source_jobs WHERE key=? AND lease_id=? AND fence_epoch=? AND receipt IS NULL",
                       (job.idempotency_key, job.lease_id, job.fence_epoch))
        return True

    def cursor(self, session_id: str) -> SourceCursor | None:
        session = identifier(session_id)
        with self._transaction() as db:
            row = db.execute(
                """SELECT generation, kind, key, receipt, snapshot_digest, last_message_uid FROM source_jobs
                   WHERE profile=? AND principal=? AND session=? AND receipt IS NOT NULL
                   ORDER BY sequence DESC LIMIT 1""",
                (*self._scope, session),
            ).fetchone()
        return None if row is None else SourceCursor(session, *row)


def _manual_retryable(row):
    return row["manual_error"] in _MANUAL_TRANSIENT and row["manual_attempts"] < _MAX_MANUAL_ATTEMPTS


def _snapshot_payload(snapshot):
    messages_json = snapshot.messages_json
    require(type(messages_json) is bytes and len(messages_json) <= _MAX_SNAPSHOT_BYTES, "source_wire_limit")
    messages = decode(b'{"messages":' + messages_json + b"}")["messages"]
    value = {
        "authority": "hermes_source_copied_snapshot", "profile_id": snapshot.profile_id,
        "session_id": snapshot.session_id, "branch_id": snapshot.branch_id,
        "source_revision": snapshot.source_revision, "snapshot_digest": snapshot.snapshot_digest,
        "availability": snapshot.availability, "messages": messages,
    }
    if snapshot.turn_author_json is not None:
        value["turn_author"] = decode(snapshot.turn_author_json)
    require(SourceSnapshot.parse(value) == snapshot and bool(messages), "invalid_source_snapshot")
    payload = canonical(value)
    require(len(payload) <= _MAX_SNAPSHOT_BYTES, "source_wire_limit")
    return payload, messages[-1]["message_uid"]
