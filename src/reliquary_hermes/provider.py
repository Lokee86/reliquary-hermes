"""Hermes MemoryProvider lifecycle for the authenticated local Reliquary host."""

from threading import Event, Lock
from hashlib import sha256
import secrets

from agent.memory_provider import MemoryProvider, RecallStatus, spawn_context_thread

from . import _app_server_turn
from .capture_policy import capture_cutoff, capture_eligibility
from .client import _CONNECT_SECONDS, HostClient, HostUnavailable
from .outbox import REMOVAL_PENDING, SourceOutboxError
from .projects import routing_available
from .settings import profile_home, profile_setup_lock, read_settings, read_token
from .setup import cli_setup
from .source_capture import capture_snapshot
from . import memory_retention, stock_retention
from .source_removals import removals_supported
from .source_worker import SourceWorker
from .manual_delivery import ensure_manual_worker
from .tools import tool_schemas
from .validation import ContractError, canonical, decode, identifier, require, text


def _availability_home():
    from agent.secret_scope import current_secret_scope_home, is_multiplex_active
    from hermes_constants import get_hermes_home, get_hermes_home_override

    explicit = get_hermes_home_override() or current_secret_scope_home()
    if explicit is None and is_multiplex_active():
        raise ContractError("profile_scope_required")
    return profile_home(explicit if explicit is not None else get_hermes_home())


class ReliquaryMemoryProvider(MemoryProvider):
    name = "reliquary"

    def __init__(self):
        self._lock = Lock()
        self._client = None
        self._home = None
        self._capture_cutoff = None
        self._source = self._source_profile = None
        self._binding = None
        self._session_id = None
        self._session_project_id = None
        self._status = "uninitialized"
        self._sync_status = "unavailable"
        self._generation = 0
        self._pending = None
        self._attaching = False
        self._attachment_settled = Event()
        self._attachment_settled.set()
        self._runtime_lease_id = None
        self._heartbeat_stop = Event()
        self._heartbeat_thread = None
        self._shutdown_drained = False
        self._provider_nonce = secrets.token_hex(8)
        self._turn_sequence = 0
        self._scope_epoch = 0
        self._turn_id = self._make_turn_id()
        self._prefetch = None
        self._recall_status = None
        self._recall_generation = 0
        self._context_recall = None
        self._retention_enabled = False
        self._stock_retention = False
        self._retention_turn = None

    @property
    def binding(self):
        """Return the settled attachment for the current session."""
        with self._lock:
            return self._binding if self._status == "attached" else None

    @property
    def lifecycle_status(self):
        with self._lock:
            return self._status

    @property
    def sync_status(self):
        with self._lock:
            status = self._source.status if self._source is not None else None
            return status if self._sync_status is None or status == REMOVAL_PENDING else self._sync_status

    @property
    def runtime_lease_id(self):
        with self._lock:
            return self._runtime_lease_id

    def _heartbeat(self, client):
        while not self._heartbeat_stop.wait(15):
            try:
                client.heartbeat_runtime()
            except (HostUnavailable, OSError, ContractError):
                # A missed renewal is handled by host-side expiry and reconciliation.
                pass

    def _make_turn_id(self, sequence=None):
        sequence = self._turn_sequence if sequence is None else sequence
        return identifier(f"turn-{self._provider_nonce}-{self._scope_epoch}-{sequence}")

    def is_available(self):
        try:
            home = _availability_home()
            read_settings(home)
            read_token(home)
        except (OSError, RuntimeError, ValueError):
            return False
        return True

    def unavailable_reason(self):
        return "Configure the local Reliquary host and existing owners with hermes memory setup."

    def initialize(self, session_id, **kwargs):
        with self._lock:
            if self._status != "uninitialized":
                return
            if kwargs.get("agent_context", "primary") != "primary":
                self._status = self._sync_status = "non_primary"
                return
            try:
                home = profile_home(kwargs.get("hermes_home"))
                with profile_setup_lock(home):
                    settings = read_settings(home)
                    token = read_token(home)
                    try:
                        # The first provider start upgrades already configured profiles.
                        self._capture_cutoff = capture_cutoff(home, enroll=True)
                    except ContractError:
                        pass  # Ordinary recall remains available.
                self._home = home
                self._client = HostClient(
                    settings.state_dir, settings.profile_id, settings.principal_id, token, binary=settings.binary,
                )
                try:
                    ensure_manual_worker(settings, self._client)
                except (OSError, RuntimeError, ContractError):
                    pass  # Failure of a manual worker cannot disable provider recall.
                self._source = SourceWorker(settings, self._client)
                self._source_profile = settings.profile_id
            except (OSError, HostUnavailable, RuntimeError, ValueError):
                self._status = "unavailable"
                return
            project_id = kwargs.get("session_project_id") if routing_available() else None
            self._queue_attach(session_id, project_id, check_capture=True)

    def _set_source_scope(self, session_id, *, source_turn=None, stock_started=None):
        """Set capture admission independently of recall and preexisting delivery."""
        self._sync_status = "source_capture_setup_required"
        try:
            cutoff = capture_cutoff(self._home)
            if cutoff == self._capture_cutoff:
                self._sync_status = (None if stock_started is not None and stock_started > cutoff else
                                     capture_eligibility(self._home, session_id, cutoff, source_turn=source_turn))
        except ContractError:
            pass
        self._source.set_scope(session_id, capture_allowed=self._sync_status is None)
        return self._sync_status is None

    def _queue_attach(self, session_id, project_id, *, check_capture=False):
        """Replace the pending intent. The caller owns the state lock."""
        self._generation += 1
        changed_scope = self._session_id != session_id
        if changed_scope:
            self._retention_turn = None
            self._scope_epoch += 1
            self._recall_generation += 1
            self._prefetch = None
            self._recall_status = None
            self._turn_sequence = 0
            self._turn_id = self._make_turn_id()
            self._binding = None
        self._pending = None
        self._session_id = None
        self._session_project_id = None
        try:
            if project_id is not None:
                project_id = identifier(project_id)
            self._session_id = identifier(session_id)
        except ContractError:
            self._status = self._sync_status = "unavailable"
            self._source.set_scope(None, capture_allowed=False)
            return
        self._session_project_id = project_id
        if check_capture:
            self._set_source_scope(self._session_id)
        self._pending = (self._generation, self._session_id, project_id)
        self._status = "connecting"
        if self._binding is None:
            self._attachment_settled.clear()
        if not self._attaching:
            self._attaching = True
            try:
                spawn_context_thread(self._attach_pending, name="reliquary-attach").start()
            except RuntimeError:
                self._attaching = False
                self._attachment_settled.set()
                self._pending = None
                self._status = "unavailable"
                self._binding = None

    def _attach_pending(self):
        while True:
            with self._lock:
                if self._pending is None:
                    self._attaching = False
                    self._attachment_settled.set()
                    return
                generation, session_id, project_id = self._pending
                client = self._client
                self._pending = None
                lease_missing = self._runtime_lease_id is None
            lease_id = None
            try:
                with profile_setup_lock(self._home):
                    binding = client.attach(session_id, project_id=project_id)
                with self._lock:
                    if self._status == "stopped":
                        continue
                if lease_missing:
                    lease_id, reconciliation = client.attach_runtime(session_id)
                else:
                    lease_id, reconciliation = client.add_runtime_scope(session_id)
            except (HostUnavailable, OSError, ContractError):
                binding = None

            with self._lock:
                stopped = self._status == "stopped"
                current_probe = generation == self._generation
                if lease_id is not None and not stopped:
                    lease_changed = self._runtime_lease_id != lease_id
                    self._runtime_lease_id = lease_id
                    if lease_changed:
                        self._scope_epoch += 1
                        self._recall_generation += 1
                        self._prefetch = self._recall_status = None
                        self._turn_id = self._make_turn_id()
                    if self._source is not None:
                        self._source.set_runtime(lease_id, reconciliation, queried_scope=session_id)
                    if self._heartbeat_thread is None:
                        self._heartbeat_thread = spawn_context_thread(
                            self._heartbeat, args=(client,), name="reliquary-runtime-heartbeat")
                        self._heartbeat_thread.start()
                if current_probe:
                    self._binding = binding
                    self._status = "attached" if binding is not None else "unavailable"
                    self._attachment_settled.set()
                detach_late = stopped and self._shutdown_drained and lease_id is not None
            if detach_late:
                try:
                    client.detach_runtime()
                except (HostUnavailable, OSError, ContractError):
                    pass

    def on_session_switch(self, new_session_id, *, parent_session_id="", reset=False, rewound=False, **kwargs):
        with self._lock:
            if self._client is None:
                return
            prior, source = self._session_id, self._source
            fence = source is not None and prior is not None and (rewound or (reset and prior == new_session_id))
            self._scope_epoch += 1
            self._recall_generation += 1
            self._prefetch = self._recall_status = None
            self._turn_sequence = 0
            self._turn_id = self._make_turn_id()
            self._retention_turn = None
            self._binding = None
            if fence:
                source.pause(prior)
            project_id = self._session_project_id if prior == new_session_id else None
            if routing_available():
                project_id = kwargs.get("session_project_id", project_id)
            self._queue_attach(new_session_id, project_id, check_capture=True)
        if fence:
            if rewound and (removals_supported() or self._stock_retention):
                source.observe_committed_rewind(prior)
            else:
                source.invalidate(prior)

    def on_turn_start(self, turn_number, message, **kwargs):
        with self._lock:
            self._turn_sequence += 1
            self._recall_generation += 1
            self._turn_id = self._make_turn_id()
            self._recall_status = None
            self._retention_turn = None
            if _app_server_turn():
                self._prefetch = None
                return
            if self._stock_retention:
                stock_retention.start(self._home, self._session_id, self._capture_cutoff)
            self._retention_turn = self._memory_retention_turn(self._session_id)
            # Probe every turn so a recovered host can surface fresh crash fences.
            if self._session_id is not None and self._client is not None and not self._attaching:
                self._queue_attach(self._session_id, self._session_project_id)

    def _request_bytes(self, operation, arguments, *, session_id, turn_id, request_id=None, current_turn=False):
        if _app_server_turn():
            raise HostUnavailable("codex_app_server_unsupported")
        with self._lock:
            client = self._client
            if (client is None or self._status not in {"attached", "connecting"} or session_id != self._session_id or
                    self._binding is None or self._binding.session_id != session_id):
                raise HostUnavailable("host_not_attached")
            if current_turn and self._turn_id != turn_id:
                raise HostUnavailable("retrieval_turn_stale")
            profile = self._source_profile
            principal = client._principal_id
            epoch = self._scope_epoch
        value = {"protocol_version": 1, "request_id": request_id or f"req-{secrets.token_hex(16)}",
                 "operation": operation, "profile_id": profile, "principal_id": principal,
                 "session_id": session_id, "turn_id": turn_id, "expected_revision": None,
                 "idempotency_key": None, "arguments": arguments}
        raw = canonical(value)
        # Parse locally before this crosses the authenticated transport.
        from .protocol import Request
        Request.parse(raw)
        return client, raw, epoch

    def _run_recall(self, query, session_id, turn_id, recall_generation, prepared=None):
        client, raw, epoch = self._request_bytes("memory_query", {"query": query, "limit": 10},
                                                  session_id=session_id, turn_id=turn_id,
                                                  request_id=prepared["request_id"] if prepared else None, current_turn=True)
        if prepared is not None:
            raw = prepared["raw"]
        source, cut = self._source_disclosure()
        response = client.request(raw)
        self._check_source_disclosure(source, cut)
        if response.status != "ok":
            with self._lock:
                if (self._scope_epoch == epoch and self._session_id == session_id and
                        self._turn_id == turn_id and self._recall_generation == recall_generation):
                    self._recall_status = None
            return "", None
        result = decode(response.result_json)
        context = result["context"]
        count = len(result["memory_ids"]) + len(result.get("observations", []))
        recall = RecallStatus("Reliquary", count) if context else None
        with self._lock:
            if (self._scope_epoch != epoch or self._session_id != session_id or self._turn_id != turn_id or
                    self._recall_generation != recall_generation or
                    self._binding is None or self._binding.session_id != session_id or
                    self._status not in {"attached", "connecting"}):
                return "", None
            self._recall_status = recall
            if self._prefetch is prepared:
                self._prefetch = None
        return context, recall

    def _source_disclosure(self):
        with self._lock:
            source = self._source
        return source, source.disclosure_cut() if source is not None else None

    @staticmethod
    def _check_source_disclosure(source, cut):
        if source is not None and cut != source.disclosure_cut():
            raise HostUnavailable(REMOVAL_PENDING)

    def prefetch(self, query, *, session_id=""):
        recall_generation = None
        try:
            with self._lock:
                self._recall_generation += 1
                recall_generation = self._recall_generation
                self._recall_status = None
            query = text(query)
            with self._lock:
                current_session, turn_id, pending = self._session_id, self._turn_id, self._prefetch
                if not session_id:
                    session_id = current_session or ""
                if session_id != current_session or self._status not in {"attached", "connecting"} or self._binding is None:
                    self._prefetch = self._recall_status = None
                    return ""
                if pending is not None and (pending["query"] != query or pending["session_id"] != session_id or
                                            pending["turn_id"] != turn_id or pending["epoch"] != self._scope_epoch):
                    self._prefetch = None
                    pending = None
            if _app_server_turn():
                return ""
            if self._context_recall is not None:
                return self._context_recall.notice(query, session_id, turn_id)
            context, _ = self._run_recall(query, session_id, turn_id, recall_generation, pending)
            return context
        except (ContractError, HostUnavailable, OSError):
            if recall_generation is not None:
                with self._lock:
                    if self._recall_generation == recall_generation:
                        self._recall_status = None
            return ""

    def queue_prefetch(self, query, *, session_id=""):
        if self._context_recall is not None:
            return
        try:
            query = text(query)
            with self._lock:
                if not session_id:
                    session_id = self._session_id or ""
                if (not session_id or session_id != self._session_id or
                        self._status not in {"attached", "connecting"} or self._binding is None):
                    return
                target_sequence = self._turn_sequence + 1
                turn_id = self._make_turn_id(target_sequence)
                epoch = self._scope_epoch
            client, raw, _ = self._request_bytes("memory_query", {"query": query, "limit": 10},
                                                  session_id=session_id, turn_id=turn_id)
            pending = {"query": query, "session_id": session_id, "turn_id": turn_id,
                       "epoch": epoch, "raw": raw, "request_id": decode(raw)["request_id"]}
            with self._lock:
                if (self._scope_epoch != epoch or self._session_id != session_id or
                        self._status not in {"attached", "connecting"}):
                    return
                self._prefetch = pending
            spawn_context_thread(self._prepare_prefetch, args=(client, pending),
                                 name="reliquary-prefetch").start()
        except (ContractError, HostUnavailable, OSError, RuntimeError):
            with self._lock:
                self._prefetch = None

    def _prepare_prefetch(self, client, pending):
        try:
            with self._lock:
                if (self._prefetch is not pending or self._scope_epoch != pending["epoch"] or
                        self._session_id != pending["session_id"] or self._status not in {"attached", "connecting"}):
                    return
            if not client.prepare_retrieval(pending["raw"]):
                with self._lock:
                    if self._prefetch is pending:
                        self._prefetch = None
        except (HostUnavailable, ContractError, OSError):
            with self._lock:
                if self._prefetch is pending:
                    self._prefetch = None

    def recall_status(self):
        with self._lock:
            return self._recall_status

    def sync_turn(self, user_content, assistant_content, *, session_id="", messages=None, turn_author=None,
                  source_turn=None):
        if _app_server_turn():
            return
        with self._lock:
            if self._status in {"non_primary", "stopped"} or session_id != self._session_id:
                return
            source, profile = self._source, self._source_profile
            if source is None:
                return
            stock_uid = stock_started = None
            try:
                if self._stock_retention:
                    if not stock_retention.owner_author(turn_author):
                        return
                    saved = stock_retention.completed_save(source, session_id, messages)
                    if saved is None:
                        live = stock_retention.current(session_id)
                        if live is not None and messages:
                            source.observe_stock_rows(self._home, session_id, live, messages)
                        return
                    stock_admission, stock_uid, stock_proof, previous, copied = saved
                    stock_started = stock_proof["started_at"]
                    messages, stock_capture = stock_retention.capture_rows(
                        self._home, session_id, stock_proof["rewind_count"], messages, previous,
                    )
                    if not copied:
                        # Stock resume can omit timestamps from history seen before this
                        # provider. Start an initial copy at the complete surviving suffix.
                        count, rows = stock_capture
                        start = max((index + 1 for index, (_, _, ts) in enumerate(rows) if ts is None), default=0)
                        messages, stock_capture = messages[start:], (count, rows[start:])
                if not self._set_source_scope(session_id, source_turn=source_turn, stock_started=stock_started):
                    return
                snapshot = capture_snapshot(
                    profile, session_id, messages, after=self._capture_cutoff,
                    source_turn=source_turn, turn_author=turn_author,
                    stock_owner_uid=stock_uid,
                    principal_id=self._client._principal_id if source_turn is not None or stock_uid else None,
                )
            except (ContractError, SourceOutboxError) as error:
                if str(error) == "source_capture_historical":
                    self._sync_status = str(error)
                else:
                    source.unavailable(session_id)
                return
            retention_turn = None
            if stock_uid is not None:
                source.submit(snapshot, retention_turn=stock_admission, stock_capture=stock_capture)
                return
            if isinstance(source_turn, dict) and source_turn.get("profile_owner") is True:
                retention_turn = self._memory_retention_turn(session_id)
            if retention_turn is None:
                source.submit(snapshot)
            else:
                source.submit(snapshot, retention_turn=retention_turn)

    def get_tool_schemas(self):
        with self._lock:
            if self._status == "non_primary" or _app_server_turn():
                return []
            retention = [memory_retention.SCHEMA] if self._retention_enabled else []
            if self._context_recall is not None:
                from .memory_context import schemas

                return schemas() + tool_schemas() + retention
            return tool_schemas() + retention

    def _memory_retention_turn(self, session_id):
        if not self._retention_enabled or _app_server_turn() or self._source is None:
            return None
        if self._stock_retention:
            turn = stock_retention.current(session_id)
            return turn.admission_id if turn is not None else None
        return memory_retention.admitted_turn(session_id, self._capture_cutoff)

    def _memory_retention_visibility(self, session_id):
        with self._lock:
            if not session_id or self._session_id != session_id:
                return None
            return self._retention_turn is not None

    def _request_memory_retention(self, args, session_id):
        if type(args) is not dict or args:
            return canonical({"status": "unavailable", "code": "invalid_arguments"}).decode()
        if self._stock_retention and stock_retention.call_id() is not None:
            # Resume can rebuild the provider before its signed host attachment settles.
            self._attachment_settled.wait(timeout=_CONNECT_SECONDS)
        with self._lock:
            turn = self._memory_retention_turn(session_id)
            stock_call = None
            if self._stock_retention and turn is not None:
                admitted = stock_retention.current(session_id)
                call_id = stock_retention.call_id()
                if call_id is not None:
                    stock_call = {"tool_call_id": call_id, "started_at": admitted.started_at,
                                  "rewind_count": admitted.rewind_count}
            if (turn is None or turn != self._retention_turn or
                    (self._stock_retention and stock_call is None) or
                    self._binding is None or self._client is None or
                    session_id != self._session_id or self._binding.session_id != session_id):
                return canonical({"status": "unavailable", "code": "source_capture_unavailable"}).decode()
            source, client, lease = self._source, self._client, self._runtime_lease_id
            epoch = self._scope_epoch
        try:
            key = sha256(canonical([session_id, turn])).digest()
            binding = memory_retention.binding(client.memory_retention(
                session_id, "prepare", turn_key=list(key), lease_id=identifier(lease)))
            with self._lock:
                if self._scope_epoch != epoch or self._session_id != session_id:
                    raise HostUnavailable("source_scope_changed")
                source.record_memory_retention(session_id, turn, binding, stock_call=stock_call)
            return canonical({"status": "pending_source", "request_id": bytes(binding["request_id"]).hex()}).decode()
        except (HostUnavailable, SourceOutboxError, ContractError, OSError, ValueError):
            return canonical({"status": "unavailable", "code": "source_capture_unavailable"}).decode()

    def handle_tool_call(self, tool_name, args, **kwargs):
        if tool_name == memory_retention.NAME:
            return self._request_memory_retention(args, kwargs.get("session_id") or self._session_id)
        with self._lock:
            session_id = kwargs.get("session_id") or self._session_id
            if _app_server_turn():
                return canonical({"status": "unavailable", "code": "codex_app_server_unsupported"}).decode()
            turn_id = self._turn_id
            recall = self._context_recall
            use_context = recall is not None and not recall.is_direct_turn(session_id, turn_id)
        if use_context:
            return recall.invoke(tool_name, args, session_id, turn_id)
        operation = {"memory_query": "memory_query", "refine_query": "refine_query",
                     "traverse_graph": "traverse_graph"}.get(tool_name)
        if operation is None:
            return canonical({"status": "unavailable", "code": "unknown_tool"}).decode("utf-8")
        try:
            client, raw, epoch = self._request_bytes(operation, args, session_id=session_id, turn_id=turn_id, current_turn=True)
            source, cut = self._source_disclosure()
            response = client.request(raw, recall_tool=True)
            self._check_source_disclosure(source, cut)
            with self._lock:
                if (self._scope_epoch != epoch or self._session_id != session_id or
                        self._turn_id != turn_id or self._binding is None or
                        self._binding.session_id != session_id or self._status not in {"attached", "connecting"}):
                    return canonical({"status": "unavailable", "code": "retrieval_scope_changed"}).decode("utf-8")
            return canonical({"status": response.status, "revision": response.revision,
                              "cut": response.cut, "result": decode(response.result_json)}).decode("utf-8")
        except (ContractError, HostUnavailable, OSError):
            return canonical({"status": "unavailable", "code": "retrieval_unavailable"}).decode("utf-8")

    def shutdown(self):
        with self._lock:
            if self._status == "stopped":
                return
            self._generation += 1
            self._shutdown_drained = False
            client = self._client
            self._pending = self._binding = self._client = self._session_id = None
            self._prefetch = self._recall_status = None
            self._recall_generation += 1
            source = self._source
            self._source = self._source_profile = None
            self._status = self._sync_status = "stopped"
            self._attachment_settled.set()
        if source is not None:
            drained = source.stop()
        else:
            drained = True
        with self._lock:
            self._shutdown_drained = drained
        self._heartbeat_stop.set()
        with self._lock:
            self._runtime_lease_id = None
        if drained and client is not None:
            try:
                client.detach_runtime()
            except (HostUnavailable, OSError, ContractError):
                pass
        thread = self._heartbeat_thread
        if thread is not None:
            thread.join(timeout=2)

    def post_setup(self, hermes_home, _config):
        """Run the supported CLI setup hook for both picker and named setup."""
        cli_setup(hermes_home)

    def on_profile_created(self, _profile_name, hermes_home):
        from .profile_lifecycle import profile_created

        profile_created(hermes_home)

    def on_profile_renamed(self, old_name, _new_name, hermes_home):
        from .profile_lifecycle import profile_renamed

        profile_renamed(old_name, hermes_home)
