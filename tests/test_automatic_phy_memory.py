"""Automatic PHY publication through the signed copied-source and ordinary Hermes paths."""

from contextlib import ExitStack
from itertools import count
import json
import os
from pathlib import Path
from shutil import copy2, copytree, ignore_patterns
import subprocess
import sys
from time import monotonic, time

import pytest

from hosted_hermes_worker import configure_embeddings, configure_hermes, start_hermes_worker, worker_command
from hosted_inference_probe import hosted_model, reply
from reliquary_hermes import capture_policy, source_capture
from reliquary_hermes.client import HostClient, HostUnavailable
from reliquary_hermes.outbox import SourceOutbox
from reliquary_hermes.settings import TOKEN_VAR, save_settings
from reliquary_hermes.validation import canonical, decode
from test_host_client import TOKEN
from test_hosted_inference_e2e import wait_for
from test_hp03_host import binaries, config, stop
from test_hp04_host import PRINCIPAL, PROFILE, SESSION, _when_ready

PROJECT = "Lantern uses the amber checklist."
PERSONAL = "I prefer peppermint tea."
PROMPT = PROJECT + " " + PERSONAL
RETENTION_QUOTE = "Remember that I prefer peppermint tea."
RETENTION_PROMPT = PROJECT + " " + RETENTION_QUOTE
CHECK_IN = "Are you still there?"
RESPONSE = "I have the Lantern checklist and your preference."


def _answer(request):
    name, payload = request["schema_name"], request["payload"]
    if name == "insomnia_authority_disposition_ledger":
        def retain(quote, category, kind, authority="direct"):
            return {"disposition": "retain", "authority_kind": authority, "category": category,
                    "type": kind, "lifecycle": "current", "proposition": quote,
                    "authority_source_node_id": "", "grounding_source_node_id": "",
                    "reason": "direct assertion"}

        turns = {uid: [] for uid in request["schema"]["properties"]["turns"]["required"]}
        for row in payload["turns"]:
            if row["id"] in turns and PROMPT in row["content"]:
                turns[row["id"]] = [retain(PROJECT, "fact", "project"),
                                    retain(PERSONAL, "preference", "communication")]
            if (row["id"] in turns and RETENTION_PROMPT in row["content"] and
                    (payload.get("explicit_retention") or {}).get("source_node_id") == row["id"]):
                turns[row["id"]] = [retain(PROJECT, "fact", "project"),
                                    retain(PERSONAL, "preference", "communication", "retention")]
        return {"turns": turns, "evidence_requests": []}
    if name == "insomnia_memory_ownership":
        return {"ownership": {row["group_id"]: (
            "user" if row["category"] == "preference" else "project") for row in payload["synthesis_groups"]}}
    if name == "insomnia_memory_wording":
        candidates = []
        for row in payload["synthesis_groups"]:
            quote, = row["propositions"]
            candidates.append({
                "authority_kind": row["authority_kind"], "category": row["category"], "memory_type": row["type"],
                "temporal_status": "current", "ownership": row["ownership"],
                "title": quote, "content": quote, "source_node_id": row["source_node_id"],
                "source_quote": RETENTION_QUOTE if row["authority_kind"] == "retention" else quote,
                "authority_source": None, "grounding_source": None,
                "routing_mentions": [],
            })
        return {"candidates": candidates}
    return reply(request, ("", "")) if name == "dream_pair_classification" else reply(request)


@pytest.fixture
def automatic_profile(tmp_path, monkeypatch, binaries):
    binary, cli = binaries
    # The signed fixture supplies the same private witness as the patched
    # Hermes path. The separate live case obtains it from Hermes itself.
    monkeypatch.setattr(capture_policy, "history_supported", lambda: True)
    monkeypatch.setattr(source_capture, "turn_attribution_supported", lambda: True)
    home = tmp_path / "profile"
    home.mkdir()
    state = home / "reliquary"

    def create(role, name):
        path = tmp_path / name
        run = subprocess.run([str(binary), "setup-create", "--state-dir", str(state)],
                             input=canonical({"role": role, "path": str(path)}),
                             capture_output=True, timeout=20)
        assert run.returncode == 0, run.stderr.decode(errors="replace")
        result = decode(run.stdout)
        assert result["opened"], result
        return path, result["owner_id"]

    rel, rel_id = create("main_rel", "shared.rel")
    phy, phy_id = create("active_phy", "original.phy")
    other_phy, other_id = create("active_phy", "other.phy")
    config(state, rel, phy, profile=PROFILE)
    save_settings(home, {"profile_id": PROFILE, "principal_id": PRINCIPAL,
                         "main_rel": str(rel), "active_phy": str(phy), "binary": str(binary)})
    (home / ".env").write_text(f"{TOKEN_VAR}={TOKEN}\n", encoding="utf-8")
    return home, binary, cli, rel_id, phy, phy_id, other_phy, other_id


def _client(home, binary):
    return HostClient(home / "reliquary", PROFILE, PRINCIPAL, TOKEN, binary=binary)


def _queued(home, session, mode):
    queue = SourceOutbox(home / "reliquary", PROFILE, PRINCIPAL)
    labels = {
        "owner": None, "unknown": None, "legacy": None,
        "bot": {"id": PRINCIPAL, "is_bot": True},
        "foreign": {"id": "another-human", "is_bot": False},
    }
    now = time()
    snapshot = source_capture.capture_snapshot(
        PROFILE, session,
        [{"message_uid": "original-user-row", "role": "user", "timestamp": now, "content": PROMPT},
         {"message_uid": "response-row", "role": "assistant", "timestamp": now + 1, "content": RESPONSE}],
        source_turn=({"message_uid": "original-user-row", "profile_owner": mode == "owner"}
                     if mode != "legacy" else None),
        turn_author=labels[mode], principal_id=PRINCIPAL,
    )
    queue.enqueue(snapshot, generation=0)
    return queue, queue.next_job(session)


def test_outbox_retains_only_the_exact_completed_turn_witness(tmp_path, monkeypatch):
    monkeypatch.setattr(source_capture, "turn_attribution_supported", lambda: True)
    state = tmp_path / "reliquary"
    state.mkdir()
    rows = [
        {"message_uid": uid, "role": role, "timestamp": stamp, "content": "Repeated prompt"}
        for uid, role, stamp in [
            ("older-user", "user", 1), ("older-response", "assistant", 2),
            ("current-user", "user", 3), ("current-response", "assistant", 4),
        ]
    ]
    snapshot = source_capture.capture_snapshot(
        PROFILE, SESSION, rows, principal_id=PRINCIPAL,
        source_turn={"message_uid": "current-user", "profile_owner": True},
    )
    queue = SourceOutbox(state, PROFILE, PRINCIPAL)
    receipt_key = queue.enqueue(snapshot, generation=0)
    replay = SourceOutbox(state, PROFILE, PRINCIPAL).next_job(SESSION)
    assert replay.idempotency_key == receipt_key
    copied = decode(replay.snapshot_json)
    assert copied["turn_author"] == {
        "message_uid": "current-user", "id": PRINCIPAL, "is_bot": False, "profile_owner": True,
    }
    assert all(row["author"] == {"id": None, "is_bot": None} for row in copied["messages"])
    without_proof = source_capture.capture_snapshot(
        PROFILE, SESSION, rows, principal_id=PRINCIPAL,
        source_turn={"message_uid": "older-response", "profile_owner": True},
    )
    assert without_proof.turn_author_json is None


def test_live_capture_enrollment_requires_current_host_provenance(tmp_path, monkeypatch):
    monkeypatch.setattr(capture_policy, "live_capture_witness_supported", lambda: True)
    monkeypatch.setattr(capture_policy, "time", lambda: 300.0)
    witness = {"session_id": SESSION, "session_started_at": 200.0,
               "message_uid": "row", "profile_owner": True}

    def eligibility(session, evidence):
        return capture_policy.capture_eligibility(tmp_path, session, 100.0, source_turn=evidence)

    assert eligibility(SESSION, witness) is None
    assert eligibility(SESSION, {**witness, "session_started_at": 100.0}) == "source_capture_historical"
    assert eligibility("different-session", witness) == "source_capture_session_unavailable"
    assert eligibility(SESSION, None) == "source_capture_session_unavailable"


def _query(client, session, turn):
    request = canonical({"protocol_version": 1, "request_id": turn,
                         "operation": "memory_query", "profile_id": PROFILE, "principal_id": PRINCIPAL,
                         "session_id": session, "turn_id": turn, "expected_revision": None,
                         "idempotency_key": None, "arguments": {"query": "amber checklist peppermint tea", "limit": 5}})
    try:
        result = client.request(request, recall_tool=True)
    except HostUnavailable as error:
        return {"code": str(error)}
    return decode(result.result_json)


def _assert_mixed(result, rel, phy):
    assert "context" in result, result
    assert PROJECT in result["context"] and PERSONAL in result["context"], result
    assert len(result["memory_ids"]) == 2
    assert {(item["owner_id"], item.get("source_principal_id")) for item in result["provenance"]} == {
        (rel, PRINCIPAL), (phy, PRINCIPAL),
    }
    assert all(item["source_snapshot_digests"] for item in result["provenance"])


def test_signed_automatic_phy_copy_stays_bound_across_switch_and_reopen(
        automatic_profile, inference_checkout):
    home, binary, cli, rel, phy_path, phy, other_path, other = automatic_profile
    original_other_bytes = other_path.read_bytes()
    with hosted_model(2, complete=_answer) as (url, _model), ExitStack() as cleanup:
        client = _client(home, binary)
        client.attach(SESSION)
        cleanup.callback(stop, client._process)
        client.attach_runtime(SESSION)
        queue, job = _queued(home, SESSION, "owner")

        def switch(path):
            review = client.switch_review({"active_phy": str(path)})
            client.switch_apply(review)

        # The first delivery happens after switching. Its durable session
        # binding already points to the original PHY.
        switch(other_path)
        assert client.attach("other-chat").user_id == other
        with pytest.raises(HostUnavailable, match="phy_inactive"):
            client.deliver_source_job(job)
        switch(phy_path)
        receipt = _when_ready(client, job)
        assert queue.acknowledge(job, receipt)
        status = client.read_source_status(SESSION)
        assert status["embedding_error"] == "embedding_unconfigured"
        assert status["receipt"]
        assert PERSONAL not in _query(client, SESSION, "unconfigured-embedding").get("context", "")

        # Process from the recorded receipt on a new service, after another
        # chat attaches. Restore the same owner, then register the worker.
        client.detach_runtime()
        stop(client._process)
        configure_embeddings(home, url, cli)
        reader = _client(home, binary)
        reader.attach("next-chat")
        cleanup.callback(stop, reader._process)
        reader.attach_runtime("next-chat")
        worker = start_hermes_worker(home, inference_checkout, url, cleanup)
        wait_for(lambda: reader.read_source_status(SESSION)["state"] == "complete",
                 diagnostic=lambda: reader.read_source_status(SESSION))
        after = _query(reader, "next-chat", "first-recall")
        _assert_mixed(after, rel, phy)

        reader.detach_runtime()
        assert worker_command(worker, "stop")["registered"] is False
        wait_for(lambda: not (home / "reliquary" / "discovery.json").exists())
        # Discovery can disappear before the former host releases the owner leases.
        assert reader._process.wait(timeout=10) == 0
        again = _client(home, binary)
        again.attach(SESSION)
        cleanup.callback(stop, again._process)
        again.attach_runtime(SESSION)
        assert worker_command(worker, "start")["registered"] is True
        reopened = wait_for(lambda: (
            result if "context" in (result := _query(again, SESSION, "reopened-recall")) else None))
        _assert_mixed(reopened, rel, phy)
        assert set(reopened["memory_ids"]) == set(after["memory_ids"])
        assert again.deliver_source_job(job) == receipt
        assert other_path.read_bytes() == original_other_bytes


@pytest.mark.parametrize("mode", ["legacy", "unknown", "bot", "foreign"])
def test_signed_unverified_personal_memory_is_held(automatic_profile, inference_checkout, mode):
    home, binary, cli, _rel, phy_path, _phy, _other_path, _other = automatic_profile
    original = phy_path.read_bytes()
    with hosted_model(2, complete=_answer) as (url, _model), ExitStack() as cleanup:
        configure_embeddings(home, url, cli)
        client = _client(home, binary)
        client.attach(SESSION)
        cleanup.callback(stop, client._process)
        client.attach_runtime(SESSION)
        queue, job = _queued(home, SESSION, mode)
        assert queue.acknowledge(job, _when_ready(client, job))
        start_hermes_worker(home, inference_checkout, url, cleanup)
        wait_for(lambda: client.read_source_status(SESSION).get("diagnostic")
                 == "source_personal_attribution_unverified",
                 diagnostic=lambda: client.read_source_status(SESSION))
        result = _query(client, SESSION, "held-recall")
        assert PERSONAL not in result.get("context", ""), result
    assert phy_path.read_bytes() == original


@pytest.mark.parametrize("checkout_var,persistent_agent,retention_enabled", [
    ("HP_PHY_ATTRIBUTION_HERMES_CHECKOUT", False, None),
    ("HP_PHY_LIVE_CAPTURE_HERMES_CHECKOUT", False, None),
    ("HP_PHY_LIVE_CAPTURE_HERMES_CHECKOUT", True, None),
    ("HP_PHY_LIVE_CAPTURE_HERMES_CHECKOUT", False, True),
    ("EGO_STOCK_HERMES_CHECKOUT", False, True),
], ids=["history-export", "live-admission", "persistent-live-admission",
        "explicit-live-admission", "stock-explicit"])
def test_ordinary_hermes_chat_publishes_both_memories(
        automatic_profile, checkout_var, persistent_agent, retention_enabled):
    checkout = os.environ.get(checkout_var)
    if not checkout:
        pytest.skip(f"Set {checkout_var} to the Hermes checkout with completed-turn attribution")
    legacy = checkout_var == "HP_PHY_ATTRIBUTION_HERMES_CHECKOUT"
    stock = checkout_var == "EGO_STOCK_HERMES_CHECKOUT"
    checkout = Path(checkout).resolve(strict=True)
    home, binary, cli, rel, _phy_path, phy, _other_path, _other = automatic_profile
    plugin = home / "plugins" / "reliquary"
    plugin.mkdir(parents=True)
    package = Path(__file__).resolve().parents[1]
    copy2(package / "__init__.py", plugin / "__init__.py")
    # The audited attribution patch predates the catalog's stock release floor.
    # Change only the copied test manifest to exercise this separate authority.
    manifest = (package / "plugin.yaml").read_text(encoding="utf-8")
    if legacy:
        manifest = "\n".join(line for line in manifest.splitlines()
                             if not line.startswith("requires_hermes:")) + "\n"
    (plugin / "plugin.yaml").write_text(manifest, encoding="utf-8")
    copytree(package / "src" / "reliquary_hermes", plugin / "src" / "reliquary_hermes",
             ignore=ignore_patterns("__pycache__"))
    state = home / "reliquary"
    if persistent_agent:
        config_path = state / "owners.json"
        owners = decode(config_path.read_bytes())
        owners.update(persistent_agent=True, agent_home=str(home.resolve()))
        config_path.write_bytes(canonical(owners))
    (state / capture_policy.ENROLLMENT_FILE).write_bytes(canonical({"version": 1, "cutoff": time() - 30}))
    process_variables = {"path", "systemroot", "windir", "comspec", "lang", "lc_all"}
    environment = {key: value for key, value in os.environ.items() if key.lower() in process_variables}
    environment.update(HERMES_HOME=str(home), PYTHONPATH=str(checkout), PYTHONDONTWRITEBYTECODE="1",
                       HOME=str(home), USERPROFILE=str(home), TEMP=str(home), TMP=str(home),
                       XDG_CACHE_HOME=str(home / "cache"))
    hermes = [sys.executable, "-B", "-m", "hermes_cli.main"]

    requested = []
    anchors = set()

    def complete(raw):
        if raw["schema_name"] == "insomnia_authority_disposition_ledger":
            evidence = raw["payload"].get("explicit_retention")
            if evidence:
                anchors.add(evidence["source_node_id"])
        return _answer(raw)

    def conversation(raw):
        last = raw["messages"][-1]
        if last["role"] == "user" and CHECK_IN in last["content"]:
            return RESPONSE
        names = {tool["function"]["name"] for tool in raw.get("tools", [])}
        if last["role"] == "tool":
            result = json.loads(last["content"])
            assert result["status"] == "pending_source", result
            requested.append(result["request_id"])
            return RESPONSE
        assert "create_memory" in names, names
        return {"role": "assistant", "content": None, "tool_calls": [
            {"id": "request-memory", "type": "function",
             "function": {"name": "create_memory", "arguments": "{}"}}]}

    chat = conversation if retention_enabled is not None else RESPONSE
    prompt = RETENTION_PROMPT if retention_enabled else PROMPT
    with hosted_model(2, complete=complete, chat=chat) as (url, model), ExitStack() as cleanup:
        configure_embeddings(home, url, cli)
        reader = _client(home, binary)
        cleanup.callback(reader.cancel_startup)
        if legacy:
            reader.connect_dashboard(None)
            reader.attach_runtime(None)
        configure_hermes(home, url)
        settings = home / "config.yaml"
        with settings.open("a", encoding="utf-8") as stream:
            stream.write("plugins:\n  enabled: [reliquary]\n"
                         "memory:\n  provider: reliquary\n  memory_enabled: false\n"
                         "  user_profile_enabled: false\n")
        def stop_gateway():
            shutdown = "from hermes_cli.gateway import stop_profile_gateway; stop_profile_gateway()"
            subprocess.run([sys.executable, "-B", "-c", shutdown], cwd=home, env=environment,
                           capture_output=True, timeout=60, check=True)

        discovery = state / "discovery.json"

        def stop_services():
            reader.detach_runtime()
            stop_gateway()
            if legacy:
                return

            # Gateway exit can leave a scope-free completion worker lease until
            # expiry. A final signed detach releases the disposable native host.
            retry_at = 0.0

            def stopped():
                nonlocal retry_at
                if not discovery.exists():
                    return True
                now = monotonic()
                if now >= retry_at:
                    retry_at = now + 5
                    try:
                        reader.attach_runtime(None)
                        reader.detach_runtime()
                    except HostUnavailable as error:
                        if str(error) not in {"host_unavailable", "host_connection_refused", "unavailable"}:
                            raise
                return False

            wait_for(stopped, seconds=80, diagnostic=lambda: "native runtime leases did not close")

        cleanup.callback(stop_services)
        def run_chat(message, *args):
            run = subprocess.run([*hermes, "chat", "-q", message, "--quiet", "--max-turns", "3", *args],
                                 cwd=home, env=environment, capture_output=True, text=True,
                                 encoding="utf-8", errors="replace", timeout=85)
            assert run.returncode == 0 and RESPONSE in run.stdout, (run.stdout, run.stderr, model["errors"])
            return run

        live = run_chat(prompt)
        if not legacy:
            # The ordinary CLI must discover, start and authorize the native
            # service using the real host capability before the observer joins.
            wait_for(discovery.is_file)
            reader.connect_dashboard(None)
            assert reader._process is None
            reader.attach_runtime(None)
        [route] = list((state / "sessions-v1").glob("*.json"))
        saved = json.loads(route.read_bytes())
        session = saved["session_id"]
        assert saved["rel_id"] == rel and saved["phy_id"] == phy
        def diagnostic():
            log = home / "logs" / "gateway.log"
            return (reader.read_source_status(session), live.stdout, live.stderr,
                    log.read_text(encoding="utf-8", errors="replace")[-12000:] if log.exists() else "",
                    model["calls"], model["errors"])

        wait_for(lambda: reader.read_source_status(session)["state"] == "complete",
                 diagnostic=diagnostic)
        reader.attach(session)
        original = _query(reader, session, "ordinary-chat-recall")
        _assert_mixed(original, rel, phy)
        if retention_enabled:
            [request_id] = requested
            request = list(bytes.fromhex(request_id))
            outcome = reader.memory_retention(session, "status", request_id=request)
            assert outcome["status"] == "saved", outcome
            assert bytes(outcome["memory"]["owner"]).hex() == phy
            assert bytes(outcome["memory"]["id"]).hex() in {
                key.rsplit(":", 1)[-1] for key in original["memory_ids"]}

        if stock:
            run_chat(prompt, "--resume", session)
            first, second = requested
            assert first != second
            repeated = list(bytes.fromhex(second))

            def repeated_status():
                return reader.memory_retention(session, "status", request_id=repeated)

            wait_for(lambda: len(anchors) == 2 and repeated_status()["status"] in {"saved", "unresolved"},
                     diagnostic=lambda: (repeated_status(), len(anchors), diagnostic()))
            rewind = ("import sys; from hermes_cli.gateway_session_store import GatewaySessionStore; "
                      "store = GatewaySessionStore(); "
                      "assert store.rewind_user_turn(sys.argv[1], -1).rewound_count > 0")
            reverted = subprocess.run([sys.executable, "-B", "-c", rewind, session], cwd=home, env=environment,
                                       capture_output=True, text=True, timeout=30)
            assert reverted.returncode == 0, reverted.stderr
            assert repeated_status()["status"] == "unavailable"

            # Reopening the provider delivers the durable cut even after Hermes evicted the agent.
            run_chat(CHECK_IN, "--resume", session)
            queue = SourceOutbox(state, PROFILE, PRINCIPAL)
            wait_for(lambda: queue.cursor(session).kind == "rewind", diagnostic=lambda: queue.cursor(session))
            assert repeated_status()["status"] == "unavailable"
            assert reader.memory_retention(session, "status", request_id=request) == outcome

        if not legacy:
            instance = reader._read_discovery().instance_id
            stop_services()
            start_hermes_worker(home, checkout, url, cleanup)
            wait_for(discovery.is_file)
            reader = _client(home, binary)
            assert reader._read_discovery().instance_id != instance
            reader.attach(session)
            assert reader._process is None
            reader.attach_runtime(session)
            if stock:
                assert reader.memory_retention(session, "status", request_id=request) == outcome
                assert repeated_status()["status"] == "unavailable"
                return
            turns = count()
            last = {}

            def recalled():
                nonlocal last
                last = _query(reader, session, f"ordinary-reopened-recall-{next(turns)}")
                return last if "context" in last else None

            reopened = wait_for(recalled, diagnostic=lambda: (last, diagnostic()))
            _assert_mixed(reopened, rel, phy)
            assert set(reopened["memory_ids"]) == set(original["memory_ids"])
            if retention_enabled:
                assert reader.memory_retention(session, "status", request_id=request) == outcome
