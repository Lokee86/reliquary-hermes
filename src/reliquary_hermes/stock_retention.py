"""Bind stock Hermes' explicit save tool to an authenticated, committed user turn."""

from collections import OrderedDict
from contextlib import contextmanager
from hashlib import sha256
from contextvars import ContextVar
from dataclasses import dataclass
from math import isfinite
from pathlib import Path
from stat import S_ISREG
from threading import Lock
from time import time

from . import _app_server_turn
from .validation import ContractError, canonical, decode, identifier, integer, require, sequence, text


@dataclass(frozen=True)
class Turn:
    session_id: str
    turn_id: str
    admission_id: str
    started_at: float
    rewind_count: int


_pending = OrderedDict()
_lock = Lock()
_turn = ContextVar("reliquary_stock_save_turn", default=None)
_tool = ContextVar("reliquary_stock_save_call", default=None)


def supported():
    try:
        from gateway.session_ingress import viewer_turn
        from persistence_assembly import open_persistence_reader
        from plugins.memory import import_provider_module

        return all(callable(fn) for fn in (viewer_turn.get, open_persistence_reader, import_provider_module))
    except (ImportError, AttributeError):
        return False


def active_adapter():
    # General plugin discovery and the selected provider have separate import
    # namespaces. Route the stock hooks through the selected provider's package.
    from plugins.memory import import_provider_module

    return import_provider_module("reliquary", "src.reliquary_hermes.stock_retention")


def observe(session_id, turn_id, conversation_history):
    from gateway.session_ingress import viewer_turn
    from hermes_constants import get_hermes_home

    viewer = viewer_turn.get()
    if viewer is None or _app_server_turn() or not conversation_history:
        return
    row = conversation_history[-1]
    if type(row) is not dict or row.get("role") != "user":
        return
    try:
        key = Path(get_hermes_home()).resolve(), identifier(session_id)
        marker = viewer, text(turn_id, 1024), identifier(row.get("platform_message_id"))
    except (ContractError, OSError):
        return
    # pre_llm_call may run on a bounded hook thread. The provider consumes this
    # marker on the actual turn thread, before the first request to the model.
    with _lock:
        _pending[key] = marker
        _pending.move_to_end(key)
        if len(_pending) > 128:
            _pending.popitem(last=False)


@contextmanager
def _reader(home):
    from persistence_assembly import open_persistence_reader

    path = home / "state.db"
    require(S_ISREG(path.lstat().st_mode) and path.resolve(strict=True) == path,
            "source_removal_authority_unavailable")
    with open_persistence_reader(path, patience_s=0.25) as store:
        yield store


def start(home, session_id, cutoff):
    from gateway.owner_identity import host_owner_subject
    from gateway.session_ingress import admission_author, viewer_turn
    from gateway.session_operator import is_viewer_input
    from gateway.session_policy import DAYBREAK_LABELS
    from persistence import PersistenceError

    _turn.set(None)
    with _lock:
        marker = _pending.pop((home, session_id), None)
    if marker is None or cutoff is None or admission_author.get() is not None:
        return None
    viewer, turn_id, admission_id = marker
    source = viewer.source
    if (viewer is not viewer_turn.get() or source.platform.value != "local" or
            source.chat_type != "dm" or source.is_bot):
        return None
    try:
        with _reader(home) as store:
            admission = store.admissions.get(admission_id=admission_id)
            if (admission is None or admission.admission_id != admission_id or admission.status != "started" or
                    admission.principal_id != host_owner_subject() or
                    {"local_operator_v1", "kanban_card_v1", "unattended"} & admission.payload.keys() or
                    not is_viewer_input({"request_id": admission.request_id, "payload": admission.payload})):
                return None
            binding = store.bindings.receipt(admission.target_session_id)
            session = store.sessions.get(session_id)
        if (session is None or session_id != binding.current_target or binding.legacy_session_id is not None or
                session.hidden or session.archived or session.session_key != viewer.route or
                session.chat_id != source.chat_id or session.user_id != binding.principal_id or
                session.source not in DAYBREAK_LABELS or not isfinite(session.started_at) or
                not cutoff < session.started_at <= time()):
            return None
        if session_id == binding.session_id:
            if session.parent_session_id is not None:
                return None
        elif (len(binding.lineage) < 2 or session.reset_from != binding.lineage[-2] or
              session.parent_session_id != session.reset_from):
            return None
    except (PersistenceError, OSError, TypeError, ValueError):
        return None
    turn = Turn(session_id, turn_id, admission_id, session.started_at, session.rewind_count)
    _turn.set(turn)
    return turn


def current(session_id):
    turn = _turn.get()
    return turn if turn is not None and turn.session_id == session_id else None


def execute(args, next_call, session_id, turn_id, tool_call_id):
    turn = current(session_id)
    if turn is None or turn.turn_id != turn_id:
        return next_call(args)
    try:
        call_id = text(tool_call_id, 1024)
    except ContractError:
        return next_call(args)
    token = _tool.set(call_id)
    try:
        return next_call(args)
    finally:
        _tool.reset(token)


def call_id():
    return _tool.get()


def owner_author(turn_author):
    from gateway.owner_identity import host_owner_subject

    return turn_author is None or (type(turn_author) is dict and turn_author.get("id") == host_owner_subject()
                                   and turn_author.get("is_bot") is False)


def completed_save(source, session_id, messages):
    """Join the authenticated intent to the committed admission and its tool receipt."""
    if not isinstance(messages, list):
        return None
    for index in range(len(messages) - 1, -1, -1):
        user = messages[index]
        if type(user) is not dict or user.get("role") != "user":
            continue
        if (user.get("_db_persisted") is not True or user.get("_absorbed_message_uids") or
                user.get("_merged_turn_prefix") or user.get("_compressed_summary")):
            return None
        try:
            admission = identifier(user.get("platform_message_id"))
        except ContractError:
            return None
        intent = source.memory_retention_request(session_id, admission)
        if intent is None:
            return None
        request_id, proof, previous, copied = intent
        for row in messages[index + 1:]:
            if (type(row) is not dict or row.get("role") != "tool" or row.get("_db_persisted") is not True or
                    (row.get("tool_name") or row.get("name")) != "create_memory" or
                    row.get("tool_call_id") != proof["tool_call_id"]):
                continue
            try:
                receipt = decode(row["content"].encode())
                if receipt == {"status": "pending_source", "request_id": request_id}:
                    integer(user.get("_row_id"), 1, (1 << 63) - 1)
                    return admission, identifier(user.get("message_uid")), proof, previous, copied
            except (AttributeError, ContractError, KeyError):
                continue
        return None
    return None


def capture_rows(home, session_id, rewind_count, messages, previous):
    """Record identifiers from the filtered callback, and check their current standing."""
    from persistence import PersistenceError

    rows, restored = [], []
    known = {uid: (row_id, timestamp) for row_id, uid, timestamp in previous}
    for row in sequence(messages, 128, nonempty=True):
        require(type(row) is dict and row.get("_db_persisted") is True, "invalid_source_message")
        uid = identifier(row.get("message_uid"))
        old_id, old_time = known.get(uid, (None, None))
        row_id = row.get("_row_id") if row.get("_row_id") is not None else old_id
        if row_id is not None:
            integer(row_id, 1, (1 << 63) - 1)
        timestamp = row.get("timestamp") if row.get("timestamp") is not None else old_time
        rows.append([row_id, uid, timestamp])
        restored.append({**row, "timestamp": timestamp})
    try:
        with _reader(home) as store:
            session = store.sessions.get(session_id)
            require(session is not None and not session.hidden and not session.archived and
                    session.rewind_count == rewind_count, "source_session_changed")
            active = set(store.messages.active_message_ids(session_id))
            require(all(row_id is None or row_id in active for row_id, _, _ in rows),
                    "source_session_changed")
    except (PersistenceError, OSError):
        raise ContractError("source_removal_authority_unavailable") from None
    return restored, (rewind_count, rows)


def reconcile_rewinds(outbox, home, session_id=None):
    """Replay stock cuts using only the recorded physical IDs and store metadata."""
    from .source_removals import removals_supported

    sources = outbox.stock_sources(session_id)
    if not sources or removals_supported():
        return
    from persistence import PersistenceError, RowVisibility

    try:
        with _reader(home) as store:
            for session_id, before, payload in sources:
                session = store.sessions.get(session_id)
                if session is None and store.runtime.retired_session(session_id):
                    outbox.terminal(session_id, "delete")
                    continue
                require(session is not None and before <= session.rewind_count,
                        "source_removal_authority_unavailable")
                if session.rewind_count == before:
                    continue

                rows = decode(payload)["messages"]
                last_active = -1
                first_removed = len(rows)
                for index, (row_id, _, _) in enumerate(rows):
                    if row_id is None:
                        continue  # A resumed historical row may carry only its logical UID.
                    state = store.messages.message_storage_state(row_id)
                    require(state is not None and state.session_id == session_id,
                            "source_removal_authority_unavailable")
                    if state.visibility is RowVisibility.ACTIVE:
                        require(first_removed == len(rows), "source_removal_authority_unavailable")
                        last_active = index
                    else:
                        # A rewritten compaction row is not proof of a logical removal.
                        require(state.visibility is RowVisibility.REWOUND and
                                store.messages.resolve_active_row_id(session_id, row_id) is None,
                                "source_removal_authority_unavailable")
                        first_removed = min(first_removed, index)
                require(first_removed == last_active + 1, "source_removal_authority_unavailable")
                kept = rows[:first_removed]
                removed = [uid for _, uid, _ in rows[first_removed:]]
                rewind = None
                if removed:
                    event = sha256(canonical([session_id, session.rewind_count, removed])).hexdigest()
                    rewind = {
                        "event_id": f"stock-rewind-{event}",
                        "previous_head_message_uid": rows[-1][1],
                        "last_surviving_message_uid": kept[-1][1] if kept else None,
                        "removed_message_uids": removed,
                    }
                outbox.apply_stock_rewind(session_id, before, payload, session.rewind_count, kept, rewind)
    except (PersistenceError, OSError):
        raise ContractError("source_removal_authority_unavailable") from None
