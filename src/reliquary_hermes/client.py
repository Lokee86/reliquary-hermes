"""Authenticated, bounded loopback transport for the profile-scoped Rust host."""

from dataclasses import asdict, dataclass
import hmac
import os
from pathlib import Path
import secrets
import socket
import stat
import subprocess
import time
from urllib.parse import urlsplit

from .authority import Discovery
from .native_host import bundle_at_launch, host_environment, prune_unused_hosts
from .protocol import Request, Response
from .setup_wire import switch_review as parse_switch_review, switch_status as parse_switch_status
from .validation import (ContractError, MAX_WIRE_BYTES, canonical, choice, decode, digest,
                         identifier, integer, obj, require, text)


_DISCOVERY_FIELDS = set(Discovery.__dataclass_fields__)
_MAX_HEADER = 8192
# Winsock can take two seconds to report refusal on an unused loopback port.
_CONNECT_SECONDS = 3.0
_REQUEST_SECONDS = 1.5
# Leave room for the signed host response before the caller's own deadline.
_PREFETCH_SECONDS = 7.0
_RETRIEVAL_SECONDS = 67.0
# Opening an existing owner can replay its full retained history.
OWNER_OPEN_SECONDS = 180.0


class HostUnavailable(RuntimeError):
    """A fixed diagnostic that never includes credentials or wire content."""


class _ConnectionRefused(HostUnavailable):
    pass


@dataclass(frozen=True)
class SessionBinding:
    session_id: str
    rel_id: str
    user_id: str


def _remaining(deadline: float) -> float:
    remaining = deadline - time.monotonic()
    if remaining <= 0:
        raise HostUnavailable("host_timeout")
    return remaining


def _receive(connection: socket.socket, count: int, deadline: float) -> bytes:
    connection.settimeout(_remaining(deadline))
    chunk = connection.recv(count)
    if not chunk:
        raise HostUnavailable("host_incomplete_response")
    return chunk


def _response(connection: socket.socket, deadline: float, *, media_type: str = "application/json",
              response_limit: int = MAX_WIRE_BYTES) -> tuple[int, dict[str, str], bytes]:
    wire = bytearray()
    while b"\r\n\r\n" not in wire:
        if len(wire) == _MAX_HEADER:
            raise HostUnavailable("host_header_limit")
        wire.extend(_receive(connection, min(4096, _MAX_HEADER - len(wire)), deadline))
    header, body = wire.split(b"\r\n\r\n", 1)
    lines = header.decode("ascii").split("\r\n")
    version, status, _ = lines[0].split(" ", 2)
    require(version == "HTTP/1.1" and len(status) == 3 and status.isdecimal(), "invalid_http")
    fields = {}
    for line in lines[1:]:
        key, separator, value = line.partition(":")
        name = key.lower()
        require(separator == ":" and name and name not in fields, "invalid_http")
        fields[name] = value.strip()
    length = fields.get("content-length", "")
    require(length.isdecimal() and len(length) <= len(str(response_limit)) and "transfer-encoding" not in fields and
            fields.get("content-type") == (media_type if status == "200" else "application/json"), "invalid_http")
    expected = int(length)
    require(len(body) <= expected <= response_limit, "wire_limit")
    while len(body) < expected:
        body.extend(_receive(connection, min(8192, expected - len(body)), deadline))
    return int(status), fields, bytes(body)


def _sign(key: bytes, *parts: bytes) -> str:
    return hmac.digest(key, b"\0".join(parts), "sha256").hex()


class HostClient:
    def __init__(self, state_dir: Path, profile_id: str, principal_id: str, token: str,
                 *, binary: Path | None = None):
        self._state_dir = Path(state_dir)
        self._binary = None if binary is None else Path(binary)
        self._profile_id = identifier(profile_id)
        self._principal_id = identifier(principal_id)
        require(self._state_dir.is_absolute(), "invalid_state_dir")
        require(type(token) is str and 32 <= len(token) <= 512 and
                all(33 <= ord(char) <= 126 for char in token), "invalid_credential")
        self._token = token
        self._attached: tuple[Discovery, SessionBinding] | None = None
        self._process: subprocess.Popen | None = None
        self._runtime_lease: str | None = None
        self._runtime_id = secrets.token_hex(16)
        self._runtime_scopes: set[str] = set()

    def independent(self) -> "HostClient":
        """Create a fresh client sharing profile authority but no runtime lease state."""
        return HostClient(self._state_dir, self._profile_id, self._principal_id, self._token,
                          binary=self._binary)

    def ego_call(self, operation: str, body: dict) -> dict:
        discovery = self._read_discovery()
        if discovery is None:
            raise HostUnavailable("host_unavailable")
        reply = self._exchange(discovery, "/v1/ego", canonical({
            "profile_id": self._profile_id, "principal_id": self._principal_id,
            "operation": operation, "body": body,
        }), time.monotonic() + _CONNECT_SECONDS + _REQUEST_SECONDS)
        return decode(reply)

    def _runtime_call(self, path: str, value: dict) -> dict:
        discovery = self._read_discovery()
        if discovery is None:
            raise HostUnavailable("host_unavailable")
        reply = self._exchange(discovery, path, canonical(value),
                               time.monotonic() + _CONNECT_SECONDS + _REQUEST_SECONDS)
        try:
            result = decode(reply)
            require(type(result) is dict, "invalid_runtime_response")
            return result
        except ContractError:
            raise HostUnavailable("invalid_runtime_response") from None

    def inference_call(self, operation: str, value: dict, *, timeout: float = 5.0) -> dict:
        """Send one profile-bound inference broker operation over the signed host channel."""
        require(operation in {"identity", "claim", "request-part", "result-start", "result-part",
                             "cancel", "heartbeat", "worker-error"}, "invalid_inference_operation")
        require(type(timeout) in (int, float) and 0 < timeout <= 300, "invalid_timeout")
        discovery = self._read_discovery()
        if discovery is None:
            raise HostUnavailable("host_unavailable")
        reply = self._exchange(discovery, f"/v1/inference/{operation}", canonical(value),
                               time.monotonic() + _CONNECT_SECONDS + float(timeout),
                               response_seconds=float(timeout))
        try:
            result = decode(reply)
            require(type(result) is dict, "invalid_inference_response")
            return result
        except ContractError:
            raise HostUnavailable("invalid_inference_response") from None

    def attach_runtime(self, session_id: str | None) -> tuple[str, dict[str, int]]:
        """Register this provider process as a live integration runtime."""
        session = None if session_id is None else identifier(session_id)
        result = self._runtime_call("/v1/runtime/attach", {
            "integration_kind": "hermes", "runtime_id": self._runtime_id,
            "principal_id": self._principal_id, "session_id": session,
        })
        try:
            lease = identifier(result["runtime_lease_id"])
        except (KeyError, ContractError):
            raise HostUnavailable("invalid_runtime_response") from None
        scopes = self._parse_reconciliation_scopes(result)
        self._runtime_lease = lease
        self._runtime_scopes = set() if session is None else {session}
        return lease, scopes

    def add_runtime_scope(self, session_id: str) -> tuple[str, dict[str, int]]:
        session = identifier(session_id)
        lease = self._runtime_lease
        if lease is None:
            return self.attach_runtime(session)
        try:
            result = self._runtime_call("/v1/runtime/scope", {"lease_id": lease,
                                                             "session_id": session})
        except HostUnavailable as error:
            if str(error) != "runtime_lease_stale":
                raise
            # Invalidate this exact lease. The next probe can retry registration
            # even if the host goes away again before this attempt completes.
            self._runtime_lease = None
            self._runtime_scopes.clear()
            return self.attach_runtime(session)
        scopes = self._parse_reconciliation_scopes(result)
        self._runtime_scopes.add(session)
        return lease, scopes

    @staticmethod
    def _parse_reconciliation_scopes(result: dict) -> dict[str, int]:
        try:
            required = result["reconciliation_required"]
            require(type(required) is list, "invalid_runtime_response")
            scopes = {}
            for item in required:
                require(type(item) is dict and set(item) == {"session_id", "fence_epoch"},
                        "invalid_runtime_response")
                session = identifier(item["session_id"])
                epoch = integer(item["fence_epoch"], 1, (1 << 63) - 1)
                require(session not in scopes, "invalid_runtime_response")
                scopes[session] = epoch
            return scopes
        except (KeyError, ContractError):
            raise HostUnavailable("invalid_runtime_response") from None

    def heartbeat_runtime(self) -> None:
        lease = self._runtime_lease
        if lease is None:
            raise HostUnavailable("runtime_not_attached")
        self._runtime_call("/v1/runtime/heartbeat", {"lease_id": lease})

    def detach_runtime(self) -> None:
        lease, self._runtime_lease = self._runtime_lease, None
        self._runtime_scopes.clear()
        if lease is not None:
            self._runtime_call("/v1/runtime/detach", {"lease_id": lease, "clean": True})

    @property
    def runtime_lease_id(self) -> str | None:
        return self._runtime_lease

    def runtime_has_scope(self, session_id: str) -> bool:
        return self._runtime_lease is not None and session_id in self._runtime_scopes

    def _read_discovery(self) -> Discovery | None:
        path = self._state_dir / "discovery.json"
        try:
            if not stat.S_ISREG(path.lstat().st_mode):
                raise HostUnavailable("invalid_discovery")
            with path.open("rb") as file:
                raw = file.read(_MAX_HEADER + 1)
        except FileNotFoundError:
            return None
        except OSError:
            raise HostUnavailable("invalid_discovery") from None
        try:
            require(len(raw) <= _MAX_HEADER, "discovery_limit")
            discovery = Discovery(**obj(decode(raw), _DISCOVERY_FIELDS))
            discovery.validate(expected_profile=self._profile_id, expected_instance=discovery.instance_id,
                               expected_lease=discovery.lease_id)
            return discovery
        except ContractError:
            raise HostUnavailable("invalid_discovery") from None

    def _exchange(self, discovery: Discovery, path: str, body: bytes, deadline: float,
                  *, response_seconds: float = _REQUEST_SECONDS, media_type: str = "application/json",
                  response_limit: int = MAX_WIRE_BYTES) -> bytes:
        url = urlsplit(discovery.endpoint)
        nonce = secrets.token_hex(16)
        nonce_bytes = nonce.encode("ascii")
        key = bytes.fromhex(_sign(self._token.encode("ascii"), b"reliquary-hermes-transport-v1",
                                  discovery.instance_id.encode("ascii"), discovery.lease_id.encode("ascii")))
        signature = _sign(key, b"request", path.encode("ascii"), nonce_bytes, body)
        host = f"[{url.hostname}]" if url.hostname == "::1" else url.hostname
        authority = f"{host}:{url.port}"
        header = (f"POST {path} HTTP/1.1\r\nHost: {authority}\r\n"
                  f"Authorization: Reliquary {signature}\r\nX-Reliquary-Nonce: {nonce}\r\n"
                  f"Content-Type: application/json\r\nContent-Length: {len(body)}\r\n"
                  "Connection: close\r\n\r\n").encode("ascii")
        try:
            try:
                connection = socket.create_connection((url.hostname, url.port),
                                                      min(_CONNECT_SECONDS, _remaining(deadline)))
            except ConnectionRefusedError:
                raise _ConnectionRefused("host_connection_refused") from None
            with connection:
                deadline = min(deadline, time.monotonic() + response_seconds)
                connection.settimeout(_remaining(deadline))
                connection.sendall(header + body)
                status, fields, reply = _response(connection, deadline, media_type=media_type,
                                                  response_limit=response_limit)
            proof = fields.get("x-reliquary-proof", "")
            expected = _sign(key, b"response", nonce_bytes, str(status).encode("ascii"), reply)
            if not hmac.compare_digest(proof, expected):
                raise HostUnavailable("host_authentication")
        except TimeoutError:
            raise HostUnavailable("host_timeout") from None
        except (OSError, ValueError):
            raise HostUnavailable("invalid_host_response") from None
        if status != 200:
            code = {403: "host_denied", 409: "host_conflict", 503: "host_unavailable"}.get(status)
            if (path == "/v1/source" or path.startswith("/v1/runtime/")
                    or (path.startswith("/v1/setup/") and status != 403)):
                try:
                    error = obj(decode(reply), {"code", "retryable"})
                    require(type(error["retryable"]) is bool, "invalid_host_error")
                    code = identifier(error["code"])
                except ContractError:
                    code = None
            if path in {"/v1/attach", "/v1/dashboard/topology"} and status in {409, 503}:
                try:
                    detail = decode(reply).get("code")
                    if detail in ("session_phy_inactive", "bound_owner_unavailable", "owner_switch_busy",
                                  "owner_switch_recovery_required", "service_restart_required"):
                        code = detail
                except ContractError:
                    pass
            if path.startswith("/v1/graph-render/") and status in {404, 413, 503}:
                try:
                    error = obj(decode(reply), {"code", "retryable"})
                    graph_code = identifier(error["code"])
                    if status == 503:
                        if graph_code == "inference_backpressure" and error["retryable"] is True:
                            code = graph_code
                    elif graph_code in {
                        "graph_title_unavailable", "graph_node_limit", "graph_relation_limit",
                        "graph_community_limit", "graph_generation_limit", "graph_manifest_limit",
                        "graph_chunk_limit", "graph_source_scan_limit",
                    }:
                        code = graph_code
                except ContractError:
                    pass
            raise HostUnavailable(code or "invalid_host_response")
        return reply

    def graph_render(self, operation: str, selector: dict) -> bytes:
        limits = {
            "prepare": 4 << 20, "node-chunk": 1 << 20, "edge-chunk": 1 << 20,
            "resolve": 4096, "inspect": 4096, "neighborhood": 64 << 10,
            "locate": 4096, "eligible": 4096,
        }
        require(operation in limits, "invalid_graph_operation")
        discovery = self._read_discovery()
        if discovery is None:
            raise HostUnavailable("host_unavailable")
        seconds = 30.0 if operation == "prepare" else 5.0
        media = "application/octet-stream" if operation.endswith("-chunk") else "application/json"
        deadline = time.monotonic() + _CONNECT_SECONDS + seconds
        body = canonical(selector)
        for delay in (0.1, 0.2):
            try:
                return self._exchange(discovery, "/v1/graph-render/" + operation, body, deadline,
                                      response_seconds=seconds, media_type=media, response_limit=limits[operation])
            except HostUnavailable as error:
                if str(error) != "inference_backpressure" or time.monotonic() + delay >= deadline:
                    raise
                time.sleep(delay)
        return self._exchange(discovery, "/v1/graph-render/" + operation, body, deadline,
                              response_seconds=seconds, media_type=media, response_limit=limits[operation])

    def _launch(self) -> os.stat_result | None:
        if self._process is not None and self._process.poll() is None:
            return None
        if self._binary is None or not self._binary.is_absolute() or not self._binary.is_file():
            raise HostUnavailable("host_not_configured")
        bundle = bundle_at_launch(self._state_dir, self._binary)
        environment = host_environment(self._state_dir)
        from .capture_policy import history_supported
        from .settings import ego_enabled, phy_perception_enabled
        from .source_capture import live_capture_witness_supported, turn_attribution_supported
        from .stock_retention import supported as stock_retention_supported

        if (live_capture_witness_supported() or (history_supported() and turn_attribution_supported())
                or stock_retention_supported()):
            environment["RELIQUARY_HERMES_AUTOMATIC_PHY"] = "1"
        try:
            if ego_enabled(self._state_dir.parent):
                environment["RELIQUARY_HERMES_EGO"] = "1"
        except (ContractError, OSError, ImportError, AttributeError):
            pass
        try:
            if phy_perception_enabled(self._state_dir.parent):
                environment["RELIQUARY_HERMES_PHY_PERCEPTION"] = "1"
        except (ContractError, OSError, ImportError, AttributeError):
            pass
        platform = ({"creationflags": subprocess.CREATE_NO_WINDOW} if os.name == "nt"
                    else {"start_new_session": True})
        try:
            self._process = subprocess.Popen(
                [str(self._binary), "--state-dir", str(self._state_dir)],
                cwd=self._state_dir, env=environment, stdin=subprocess.PIPE,
                stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, **platform,
            )
            with self._process.stdin as stream:
                stream.write(canonical({"token": self._token}))
        except OSError:
            raise HostUnavailable("host_start_failed") from None
        return bundle

    def _attach(self, discovery: Discovery, session_id: str, project_id: str | None, deadline: float) -> SessionBinding:
        request = {"discovery": asdict(discovery), "principal_id": self._principal_id, "session_id": session_id}
        if project_id is not None:
            request["project_id"] = project_id
        body = canonical(request)
        reply = self._exchange(discovery, "/v1/attach", body, deadline)
        try:
            result = obj(decode(reply), {"discovery", "session_id", "rel_id", "user_id"})
            require(result["discovery"] == asdict(discovery) and result["session_id"] == session_id,
                    "attach_scope_mismatch")
            owners = [identifier(result[field]) for field in ("rel_id", "user_id")]
            require(all(len(owner) == 32 and all(char in "0123456789abcdef" for char in owner)
                        for owner in owners) and owners[0] != owners[1], "invalid_owner_id")
        except ContractError:
            raise HostUnavailable("invalid_attach_response") from None
        binding = SessionBinding(session_id, *owners)
        self._attached = discovery, binding
        return binding

    def attach(self, session_id: str, *, project_id: str | None = None) -> SessionBinding:
        """Bind a session using only trusted Hermes lifecycle attribution."""
        identifier(session_id)
        if project_id is not None:
            identifier(project_id)
        if self._attached is not None and self._attached[1].session_id != session_id:
            self._attached = None
        try:
            return self._connect(lambda discovery, deadline: self._attach(discovery, session_id, project_id, deadline))
        except HostUnavailable:
            self._attached = None
            raise

    def _connect(self, exchange):
        previous = self._read_discovery()
        if previous is not None:
            try:
                return exchange(previous, time.monotonic() + _CONNECT_SECONDS + _REQUEST_SECONDS)
            except _ConnectionRefused:
                pass
        if self._binary is None:
            raise HostUnavailable("host_unavailable")
        bundle = self._launch()
        deadline = time.monotonic() + OWNER_OPEN_SECONDS
        while True:
            remaining = _remaining(deadline)
            current = self._read_discovery()
            if current is not None and current != previous:
                result = exchange(current, deadline)
                if bundle is not None and self._process is not None and self._process.poll() is None:
                    prune_unused_hosts(self._binary, bundle)
                return result
            time.sleep(min(0.03, remaining))

    def connect_dashboard(self, session_id: str | None, *, owners_fingerprint: str | None = None) -> dict:
        """Start or reuse the profile host, then verify its signed owner topology."""
        return self._connect(lambda discovery, deadline: self._dashboard_topology(
            discovery, session_id, deadline, owners_fingerprint,
        ))

    def cancel_startup(self) -> bool:
        """Stop only a process this client launched while applying setup."""
        if self._process is None:
            return False
        if self._process.poll() is None:
            self._process.kill()
            self._process.wait(timeout=3)
        # A child that exited before discovery can still have published topology.
        return True

    def _switch_call(self, operation: str, body: dict, *, start: bool = False) -> dict:
        envelope = canonical({"profile_id": self._profile_id, "principal_id": self._principal_id,
                              "body": body})
        if len(envelope) > MAX_WIRE_BYTES:
            raise HostUnavailable("setup_request_too_large")

        timeout = OWNER_OPEN_SECONDS if operation != "status" else _REQUEST_SECONDS

        def request(discovery, deadline):
            try:
                value = decode(self._exchange(discovery, "/v1/setup/" + operation, envelope, deadline,
                                              response_seconds=timeout))
                return parse_switch_review(value) if operation == "review" else parse_switch_status(value)
            except ContractError:
                raise HostUnavailable("invalid_setup_response") from None

        if start:
            return self._connect(request)
        discovery = self._read_discovery()
        if discovery is None:
            raise HostUnavailable("host_unavailable")
        return request(discovery, time.monotonic() + _CONNECT_SECONDS + timeout)

    def switch_status(self, *, start: bool = False) -> dict:
        return self._switch_call("status", {}, start=start)

    def switch_review(self, changes: dict) -> dict:
        return self._switch_call("review", changes)

    def switch_apply(self, review: dict) -> dict:
        return self._switch_call("apply", review)

    def read_dashboard_topology(self, session_id: str | None, *, owners_fingerprint: str | None = None) -> dict:
        """Read signed server-owned topology without attaching or starting the host."""
        discovery = self._read_discovery()
        if discovery is None:
            raise HostUnavailable("host_unavailable")
        deadline = time.monotonic() + _CONNECT_SECONDS + _REQUEST_SECONDS
        return self._dashboard_topology(discovery, session_id, deadline, owners_fingerprint)

    def _dashboard_topology(
        self, discovery: Discovery, session_id: str | None, deadline: float, owners_fingerprint: str | None,
    ) -> dict:
        if session_id is not None:
            identifier(session_id)
        request = {"profile_id": self._profile_id, "principal_id": self._principal_id, "session_id": session_id}
        if owners_fingerprint is not None:
            require(len(identifier(owners_fingerprint)) == 64
                    and all(char in "0123456789abcdef" for char in owners_fingerprint), "invalid_owners_fingerprint")
            request["owners_fingerprint"] = owners_fingerprint
        body = canonical(request)
        reply = self._exchange(discovery, "/v1/dashboard/topology", body, deadline)
        try:
            result = obj(decode(reply), {"owners", "active_phy_id", "session_id", "session_owner_id"})
            owners = result["owners"]
            require(type(owners) is list and len(owners) <= 130, "invalid_topology")
            for owner in owners:
                obj(owner, {"owner_id", "owner_kind", "display_label", "generation", "cut", "capabilities"})
                identifier(owner["owner_id"])
                require(owner["owner_kind"] in {"REL", "PHY"}, "invalid_topology")
                text(owner["display_label"], 128)
                text(owner["generation"], 39)
                identifier(owner["cut"])
                obj(owner["capabilities"], {"view", "manage", "history", "provenance", "graph", "community",
                    "status", "memory_create", "memory_edit", "memory_retire", "relation_edit", "community_rename"})
                require(all(type(value) is bool for value in owner["capabilities"].values()), "invalid_topology")
            ids = [owner["owner_id"] for owner in owners]
            require(len(ids) == len(set(ids)), "invalid_topology")
            phy = result["active_phy_id"]
            session = result["session_id"]
            session_owner = result["session_owner_id"]
            require(phy is None or identifier(phy), "invalid_topology")
            require(session is None or identifier(session), "invalid_topology")
            require(session_owner is None or identifier(session_owner), "invalid_topology")
            require(session == session_id, "topology_scope_mismatch")
            if session_owner is not None:
                owner = next((owner for owner in owners if owner["owner_id"] == session_owner), None)
                require(owner is not None and owner["owner_kind"] == "REL", "invalid_topology")
        except ContractError:
            raise HostUnavailable("invalid_topology_response") from None
        return result

    def read_dashboard_request(self, request_value: dict, cursor: dict | None, *, same_origin: bool = False) -> dict:
        """Exchange an authorized dashboard DTO and a backend-only Root cursor."""
        discovery = self._read_discovery()
        if discovery is None:
            raise HostUnavailable("host_unavailable")
        body = canonical({"request": request_value, "cursor": cursor, "same_origin": same_origin})
        if len(body) > MAX_WIRE_BYTES:
            raise HostUnavailable("dashboard_request_too_large")
        reply = self._exchange(discovery, "/v1/dashboard/read", body,
                               time.monotonic() + _CONNECT_SECONDS + _REQUEST_SECONDS)
        try:
            value = obj(decode(reply), {"response", "cursor"})
            require(type(value["response"]) is dict and
                    (value["cursor"] is None or type(value["cursor"]) is dict), "invalid_dashboard_response")
            return value
        except ContractError:
            raise HostUnavailable("invalid_dashboard_response") from None

    def read_source_status(self, session_id: str) -> dict:
        """Read signed Root import progress for one durable source identity."""
        session = identifier(session_id)
        discovery = self._read_discovery()
        if discovery is None:
            raise HostUnavailable("host_unavailable")
        body = canonical({"profile_id": self._profile_id, "principal_id": self._principal_id,
                          "session_id": session})
        reply = self._exchange(discovery, "/v1/source/status", body,
                               time.monotonic() + _CONNECT_SECONDS + _REQUEST_SECONDS)
        try:
            result = decode(reply)
            fields = {"session_id", "state", "receipt", "import_id", "owner_id", "snapshot_digest"}
            require(fields <= set(result) <= fields | {"embedding_error", "diagnostic"}, "invalid_source_status")
            if "diagnostic" in result:
                require(result["diagnostic"] == "source_personal_attribution_unverified", "invalid_source_status")
            if result.get("embedding_error") is not None:
                choice(result["embedding_error"], {"embedding_identity_stale", "embedding_identity_unbound",
                    "embedding_identity_unavailable", "embedding_unconfigured", "embedding_config_invalid",
                    "embedding_credentials_unavailable", "inference_unavailable", "inference_stale"})
            require(result["session_id"] == session and result["state"] in {
                "none", "staged", "processing", "complete", "failed", "tombstoned", "unavailable"},
                "invalid_source_status")
            require(result["receipt"] is None or digest(result["receipt"]), "invalid_source_status")
            require(result["import_id"] is None or identifier(result["import_id"]), "invalid_source_status")
            require(result["owner_id"] is None or identifier(result["owner_id"]), "invalid_source_status")
            require(result["snapshot_digest"] is None or digest(result["snapshot_digest"]), "invalid_source_status")
            return result
        except ContractError:
            raise HostUnavailable("invalid_source_status") from None

    def memory_retention(self, session_id, operation, **fields):
        outbox = None
        if operation == "status" and (self._state_dir / "source-outbox-v1.sqlite3").is_file():
            from .outbox import REMOVAL_PENDING, TERMINAL, SourceOutbox, SourceOutboxError
            from .stock_retention import reconcile_rewinds

            try:
                outbox = SourceOutbox(self._state_dir, self._profile_id, self._principal_id)
                reconcile_rewinds(outbox, self._state_dir.parent, session_id)
                if outbox.capture_state(session_id)[1] in {REMOVAL_PENDING, TERMINAL}:
                    return {"status": "unavailable", "reason": "source_unavailable"}
            except (ContractError, SourceOutboxError):
                return {"status": "unavailable", "reason": "source_unavailable"}

        discovery = self._read_discovery()
        if discovery is None:
            raise HostUnavailable("host_unavailable")
        body = canonical({"profile_id": self._profile_id, "principal_id": self._principal_id,
                          "session_id": identifier(session_id),
                          "memory_retention": {"operation": operation, **fields}})
        raw = self._exchange(discovery, "/v1/source/status", body,
                             time.monotonic() + _CONNECT_SECONDS + _REQUEST_SECONDS)
        result = None if operation == "status" and raw.strip() == b"null" else decode(raw)
        if outbox is not None and result is None:
            result = outbox.pending_memory_retention(session_id, bytes(fields["request_id"]))
        return result

    def deliver_source_job(self, job) -> str:
        """Deliver only scoped durable outbox work and verify the exact receipt."""
        if job._scope != (self._profile_id, self._principal_id):
            raise HostUnavailable("source_scope_mismatch")
        discovery = self._read_discovery()
        if discovery is None:
            raise HostUnavailable("host_unavailable")
        arguments = {}
        if job.kind == "snapshot":
            source = decode(job.snapshot_json)
            from .source import source_document

            view = source_document(source)
            arguments = {"snapshot_digest": job.snapshot.snapshot_digest,
                         "source_json": canonical(view).decode("utf-8")}
            if job.memory_retention is not None:
                arguments["memory_retention"] = job.memory_retention
        elif job.kind == "terminal":
            if job.reason != "delete":
                raise HostUnavailable("source_removal_authority_unavailable")
            arguments = {"reason": job.reason}
        elif job.kind == "rewind":
            from .outbox import rewind_arguments

            arguments = rewind_arguments(decode(job.removal_json))
        envelope_value = {"protocol_version": 1, "profile_id": self._profile_id,
                              "principal_id": self._principal_id, "session_id": job.session_id,
                              "generation": job.generation, "idempotency_key": job.idempotency_key,
                              "operation": "manual_snapshot" if job.manual_owner_id is not None else job.kind,
                              "arguments": arguments}
        if job.manual_owner_id is not None:
            envelope_value["target_owner_id"] = job.manual_owner_id
            if job.manual_phy_id is not None:
                envelope_value["expected_phy_id"] = job.manual_phy_id
        runtime_lease = job.lease_id or (
            self._runtime_lease if job.manual_owner_id is None and job.kind == "snapshot"
            and job.session_id in self._runtime_scopes else None)
        if runtime_lease is not None:
            envelope_value["lease_id"] = runtime_lease
        if job.lease_id is not None:
            envelope_value["fence_epoch"] = job.fence_epoch
        envelope = canonical(envelope_value)
        if len(envelope) > MAX_WIRE_BYTES:
            raise HostUnavailable("source_snapshot_too_large")
        reply = self._exchange(discovery, "/v1/source", envelope, time.monotonic() + _CONNECT_SECONDS + 8,
                               response_seconds=8)
        try:
            result = obj(decode(reply), {"session_id", "generation", "idempotency_key", "receipt", "durable"})
            require(result["session_id"] == job.session_id and type(result["generation"]) is int and
                    result["generation"] == job.generation and result["idempotency_key"] == job.idempotency_key and
                    result["durable"] is True, "source_receipt_mismatch")
            return digest(result["receipt"])
        except ContractError:
            raise HostUnavailable("invalid_source_receipt") from None

    def request(self, raw: bytes, *, recall_tool: bool = False) -> Response:
        """Send a frozen provider request for the currently attached session."""
        request = Request.parse(raw)
        attached = self._attached
        if attached is None or (request.profile_id, request.principal_id, request.session_id) != (
                self._profile_id, self._principal_id, attached[1].session_id):
            raise HostUnavailable("host_not_attached")
        discovery, _ = attached
        path, budget = "/v1/request", _REQUEST_SECONDS
        if request.operation in {"memory_query", "refine_query", "traverse_graph"}:
            path, budget = ("/v1/retrieval/tool", _RETRIEVAL_SECONDS) if recall_tool else (path, _PREFETCH_SECONDS)
        elif request.operation == "memory_context":
            action = decode(request.arguments_json)["action"]
            if action == "retrieve":
                path, budget = "/v1/retrieval/tool", _RETRIEVAL_SECONDS
            elif action == "notice":
                budget = _PREFETCH_SECONDS
        reply = self._exchange(discovery, path, raw,
                               time.monotonic() + _CONNECT_SECONDS + budget,
                               response_seconds=budget)
        try:
            return Response.parse(reply).for_request(request)
        except ContractError:
            raise HostUnavailable("invalid_provider_response") from None

    def prepare_retrieval(self, raw: bytes) -> bool:
        """Warm an exact retrieval request without releasing or recording its content."""
        request = Request.parse(raw)
        attached = self._attached
        if attached is None or (request.profile_id, request.principal_id, request.session_id) != (
                self._profile_id, self._principal_id, attached[1].session_id):
            raise HostUnavailable("host_not_attached")
        discovery, _ = attached
        reply = self._exchange(discovery, "/v1/retrieval/prepare", raw,
                               time.monotonic() + _CONNECT_SECONDS + _RETRIEVAL_SECONDS,
                               response_seconds=_RETRIEVAL_SECONDS)
        try:
            result = obj(decode(reply), {"prepared"})
            require(type(result["prepared"]) is bool, "invalid_prepare_response")
            return result["prepared"]
        except ContractError:
            raise HostUnavailable("invalid_prepare_response") from None
