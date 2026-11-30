"""Exercise the Context handoff through stock Hermes and the native host."""

import os
from pathlib import Path

import pytest

from test_pinned_source import _run_probe


def _stock_context_turn():
    import json
    import logging
    import os
    from contextlib import ExitStack
    from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
    from pathlib import Path
    import shutil
    import subprocess
    import sys
    from threading import Event, Thread
    from time import monotonic, sleep
    from unittest.mock import patch

    import reliquary_hermes
    from reliquary_hermes.client import HostClient
    from reliquary_hermes.settings import save_settings
    from reliquary_hermes.validation import decode
    from hermes_cli.env_loader import load_hermes_dotenv
    from hermes_cli.plugins import discover_plugins, get_plugin_manager
    from run_agent import AIAgent

    package = Path(reliquary_hermes.__file__).resolve().parents[2]
    sys.path.insert(0, str(package / "tests"))
    import hosted_hermes_worker as worker

    api_mode = os.environ["MEMORY_CONTEXT_API_MODE"]
    home = Path(os.environ["HERMES_HOME"])
    state = home / "reliquary"
    state.mkdir()
    plugin = home / "plugins" / "reliquary"
    plugin.mkdir(parents=True)
    for name in ("__init__.py", "plugin.yaml"):
        shutil.copy2(package / name, plugin / name)
    shutil.copytree(package / "src" / "reliquary_hermes", plugin / "src" / "reliquary_hermes",
                    ignore=shutil.ignore_patterns("__pycache__"))
    fixture = Path(os.environ["MEMORY_CONTEXT_FIXTURE"])
    rel, phy = state / "fixture.rel", state / "fixture.phy"
    shutil.copy2(fixture / "fixture.rel", rel)
    shutil.copy2(fixture / "fixture.phy", phy)
    cli = Path(os.environ["MEMORY_CONTEXT_CLI"])
    projects = {}
    if api_mode == "chat_completions":
        project = state / "Quasar project.rel"
        subprocess.run([cli, "rel", "create", project], check=True, capture_output=True)
        subprocess.run([cli, "rel", "memory", "add", project, "--title", "Quasar release",
                        "--content", "The Quasar release packet has a check in a separate REL.",
                        "--category", "fact", "--type", "note"], check=True, capture_output=True)
        projects["quasar-project"] = str(project)
    host = Path(os.environ["MEMORY_CONTEXT_HOST_BINARY"])
    token = "context-fixture-" + "x" * 38
    save_settings(home, {
        "profile_id": "context-stock", "principal_id": "context-fixture",
        "main_rel": str(rel), "active_phy": str(phy), "projects": projects,
        "binary": str(host),
    })
    session_id = "context-stock-turn"
    calls = []
    readiness = Event()
    context = "memory_context_retrieval"
    exact = {"archive_read", "echo_read", "memory_read", "memory_traverse"}
    memory = "Quasar sets the packet bit for outgoing updates."
    answer = "Set the flag on outgoing packets."

    def tool(name, arguments, index):
        return {"role": "assistant", "content": None,
                "tool_calls": [{"id": f"ctx-{index}", "type": "function",
                                "function": {"name": name, "arguments": json.dumps(arguments)}}]}

    def latest_result(request):
        if api_mode == "codex_responses":
            return next(row["output"] for row in reversed(request["input"])
                        if row.get("type") == "function_call_output")
        content = request["messages"][-1]["content"]
        if api_mode == "anthropic_messages":
            return next(block["content"] for block in content if block.get("type") == "tool_result")
        if api_mode == "bedrock_converse":
            return next(block["toolResult"]["content"][0]["text"] for block in content if "toolResult" in block)
        return content

    def next_reply(request):
        calls.append(request)
        if len(calls) == 1:
            return tool(context, {"question": "Which Quasar packet flag is set?"}, 1), "tool_calls"
        if len(calls) == 2:
            try:
                reference = json.loads(latest_result(request))["claims"][0]["references"][0]
            except (KeyError, ValueError, TypeError, StopIteration):
                return {"role": "assistant", "content": "Package unavailable."}, "stop"
            return tool("memory_read", {"reference": reference}, 2), "tool_calls"
        return {"role": "assistant", "content": answer}, "stop"

    class BedrockClient:
        def converse(self, **request):
            message, finish = next_reply(request)
            content = [{
                "toolUse": {"toolUseId": call["id"], "name": call["function"]["name"],
                            "input": json.loads(call["function"]["arguments"])},
            } for call in message.get("tool_calls", [])]
            return {"output": {"message": {"role": "assistant", "content": content or [{"text": message["content"]}]}},
                    "stopReason": "tool_use" if finish == "tool_calls" else "end_turn",
                    "usage": {"inputTokens": 100, "outputTokens": 10, "totalTokens": 110}}

    class Provider(BaseHTTPRequestHandler):
        def log_message(self, *_args):
            pass

        def do_POST(self):
            request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            if self.path.endswith("/embeddings"):
                size = request.get("dimensions", 2)
                self.write_json({"model": request["model"], "data": [
                    {"index": index, "embedding": [1.0] + [0.0] * (size - 1)}
                    for index in range(len(request["input"]))
                ], "usage": {"prompt_tokens": 2, "total_tokens": 2}})
                return
            if request.get("response_format"):
                packet = worker.decode_hermes_sdk_request(request)
                payload = packet["payload"] or {}
                if packet["schema_name"] == "reliquary_readiness":
                    self.reply(request, {"role": "assistant", "content": '{"ready":true}'}, "stop")
                    readiness.set()
                    return
                if packet["schema_name"] == "decision_response":
                    result = {"version": 1, "approved": [
                        item["memory"] for item in payload["state"]["candidates"]
                    ]}
                else:
                    references = [
                        item["reference"] for lookup in payload["lookups"]
                        for item in lookup.get("evidence", [])
                        if item["kind"] == "memory" and memory in json.dumps(item["data"])
                    ]
                    if packet["schema_name"] == "memory_context_step":
                        result = {"action": "declare" if references else "search_memories",
                                  "query": None if references else "quasar", "reference": None,
                                  "time_basis": None, "memories": references}
                    else:
                        result = {"claims": [{"text": answer, "references": references[:1]}],
                                  "gaps": [], "follow_up": []}
                self.reply(request, {"role": "assistant", "content": json.dumps(result)}, "stop")
                return
            message, finish = next_reply(request)
            if self.path.endswith("/responses"):
                self.responses_reply(request, message)
            elif self.path.endswith("/messages"):
                content = [{"type": "tool_use", "id": call["id"], "name": call["function"]["name"],
                            "input": json.loads(call["function"]["arguments"])}
                           for call in message.get("tool_calls", [])]
                self.write_json({"id": "msg_fixture", "type": "message", "role": "assistant",
                                 "model": request["model"],
                                 "content": content or [{"type": "text", "text": message["content"]}],
                                 "stop_reason": "tool_use" if finish == "tool_calls" else "end_turn",
                                 "stop_sequence": None, "usage": {"input_tokens": 100, "output_tokens": 10}})
            else:
                self.reply(request, message, finish)

        def responses_reply(self, request, message):
            calls = message.get("tool_calls", [])
            item = ({"type": "function_call", "id": "fc_" + calls[0]["id"], "call_id": calls[0]["id"],
                     "status": "completed", **calls[0]["function"]} if calls else
                    {"type": "message", "id": "msg_fixture", "role": "assistant", "status": "completed",
                     "content": [{"type": "output_text", "text": message["content"], "annotations": []}]})
            response = {"id": "resp_fixture", "object": "response", "created_at": 1, "model": request["model"],
                        "status": "completed", "output": [item],
                        "usage": {"input_tokens": 100, "output_tokens": 10, "total_tokens": 110}}
            events = [{"type": "response.output_item.done", "output_index": 0, "item": item},
                      {"type": "response.completed", "response": response}]
            self.write("".join(f"data: {json.dumps(dict(event, sequence_number=i))}\n\n"
                               for i, event in enumerate(events)).encode(), "text/event-stream")

        def reply(self, request, message, finish):
            common = {"id": "fixture-chat", "created": 1, "model": request["model"]}
            usage = {"prompt_tokens": 100, "completion_tokens": 10, "total_tokens": 110}
            if request.get("stream"):
                delta = dict(message)
                for index, item in enumerate(delta.get("tool_calls", [])):
                    item["index"] = index
                chunks = [
                    {**common, "object": "chat.completion.chunk", "choices": [
                        {"index": 0, "delta": delta, "finish_reason": None}]},
                    {**common, "object": "chat.completion.chunk", "choices": [
                        {"index": 0, "delta": {}, "finish_reason": finish}], "usage": usage},
                ]
                body = ("".join(f"data: {json.dumps(chunk)}\n\n" for chunk in chunks) + "data: [DONE]\n\n").encode()
                self.write(body, "text/event-stream")
            else:
                self.write_json({**common, "object": "chat.completion", "choices": [
                    {"index": 0, "message": message, "finish_reason": finish}], "usage": usage})

        def write_json(self, data):
            self.write(json.dumps(data).encode(), "application/json")

        def write(self, data, mime):
            self.send_response(200)
            self.send_header("Content-Type", mime)
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)

    with ThreadingHTTPServer(("127.0.0.1", 0), Provider) as server, ExitStack() as cleanup:
        Thread(target=server.serve_forever, daemon=True).start()
        cleanup.callback(server.shutdown)
        base = f"http://127.0.0.1:{server.server_port}"
        worker.configure_hermes(home, base + "/v1")
        config = home / "config.yaml"
        config.write_text(config.read_text(encoding="utf-8").replace(
            "model:\n", "model:\n  context_length: 131072\n  max_tokens: 2048\n", 1)
            + "plugins:\n  enabled: [reliquary]\nmemory:\n  provider: reliquary\n", encoding="utf-8")
        with (home / ".env").open("a", encoding="utf-8") as stream:
            stream.write(f"RELIQUARY_HERMES_TOKEN={token}\n")
        load_hermes_dotenv(hermes_home=home)
        assert "RELIQUARY_HERMES_MEMORY_CONTEXT" not in os.environ
        worker.configure_embeddings(home, base, cli)
        starter = HostClient(state, "context-stock", "context-fixture", token, binary=host)
        cleanup.callback(starter.cancel_startup)
        starter.attach(session_id)
        logging.basicConfig(level=logging.INFO)
        discover_plugins(force=True)
        cleanup.callback(get_plugin_manager().unload, "reliquary")
        assert readiness.wait(20), "The stock completion worker never probed its route"
        if api_mode == "bedrock_converse":
            cleanup.enter_context(patch("agent.bedrock_adapter._get_bedrock_runtime_client",
                                        return_value=BedrockClient()))
        agent = AIAgent(provider="custom", base_url=base + "/v1", api_mode=api_mode,
                        api_key="synthetic-hosted-inference-key", model="fixture-chat",
                        session_id=session_id, quiet_mode=True, max_iterations=4, skip_memory=False)
        if api_mode in {"anthropic_messages", "bedrock_converse"}:
            agent._disable_streaming = True
        cleanup.callback(agent.close)
        provider = agent._memory_manager.get_provider("reliquary")
        assert provider is not None and provider._context_recall is not None
        until = monotonic() + 10
        while provider.binding is None and monotonic() < until:
            sleep(0.05)
        assert provider.binding is not None, provider.lifecycle_status
        failures = []
        request = provider._client.request

        def trace_request(raw, **kwargs):
            response = request(raw, **kwargs)
            if response.status != "ok":
                failures.append(decode(response.result_json)["code"])
            return response

        provider._client.request = trace_request
        first = agent.run_conversation("How do we flag the outgoing Quasar release packet?")
        agent.run_conversation("Got it. Please restate the rule.", conversation_history=first["messages"])
        (home / "memory-context-wire.json").write_text(json.dumps(calls, indent=2), encoding="utf-8")
        assert len(calls) == 4, (failures, [list(row) for row in calls])

        def names(call):
            if "toolConfig" in call:
                return {entry["toolSpec"]["name"] for entry in call["toolConfig"]["tools"] if "toolSpec" in entry}
            return {entry.get("function", entry).get("name") for entry in call["tools"]}

        direct = {"memory_query", "refine_query", "traverse_graph"}
        assert names(calls[0]) & (exact | {context}) == {context}
        assert all(direct.isdisjoint(names(call)) for call in calls)
        assert names(calls[3]) & (exact | {context}) == {context}
        assert "Information relevant to this prompt may be available in memory." in json.dumps(calls[0])
        assert "The matching RELs are " in json.dumps(calls[0]) and "fixture.rel" in json.dumps(calls[0])
        if projects:
            assert "Quasar project.rel" in json.dumps(calls[0])
            assert "has a check in a separate REL" not in json.dumps(calls[0])
        assert memory not in json.dumps(calls[0])
        assert exact | {context} <= names(calls[1])
        assert answer in latest_result(calls[1])
        assert memory in latest_result(calls[2])
        operations = list((state / "memory-context" / "operations").iterdir())
        confirmed = [json.loads(path.read_bytes()) for path in operations]
        assert len(confirmed) == 2 and all(record["status"] == "confirmed" for record in confirmed)


def test_unsupported_request_keeps_direct_tools_for_its_turn():
    from threading import Lock
    from types import SimpleNamespace

    from reliquary_hermes.memory_context import ContextRecall, schemas
    from reliquary_hermes.tools import tool_schemas

    provider = SimpleNamespace(_lock=Lock(), _session_id="chat", _turn_id="first")
    recall = ContextRecall(provider)
    tools = schemas() + tool_schemas() + [{"name": "unrelated_tool"}]
    response = recall.execute({"tools": tools, "input": []}, lambda request: request, "chat", "custom_transport")
    assert [tool["name"] for tool in response["tools"]] == [
        "memory_query", "refine_query", "traverse_graph", "unrelated_tool",
    ]
    assert recall.is_direct_turn("chat", "first")
    assert not recall.is_direct_turn("chat", "next")


def _stock_app_server_turn_disables_reliquary():
    from pathlib import Path
    from types import SimpleNamespace
    from unittest.mock import patch

    from agent.auxiliary_client import scoped_runtime_main
    from agent.memory_provider import ctx_bound
    from reliquary_hermes.ego_context import ReliquaryEgoContextEngine
    from reliquary_hermes.memory_context import ContextRecall
    from reliquary_hermes.provider import ReliquaryMemoryProvider
    from reliquary_hermes.validation import decode

    session = "app-turn"
    query = "What did we decide?"
    provider = ReliquaryMemoryProvider()
    provider._session_id = session
    provider._status = "attached"
    provider._binding = SimpleNamespace(session_id=session)
    engine = ReliquaryEgoContextEngine()
    engine._ego_home = Path(".")
    engine._ego_session = session
    runtime = {"provider": "openai-codex", "model": "fixture", "session_id": session}

    def unexpected(*args, **kwargs):
        raise AssertionError("App Server touched a Reliquary owner")

    provider._client = SimpleNamespace(_principal_id="principal", prepare_retrieval=unexpected)
    provider._source = SimpleNamespace(submit=unexpected)
    provider._source_profile = "profile"
    provider._queue_attach = provider._set_source_scope = unexpected

    recall = ContextRecall(provider)
    recall.call = unexpected
    provider._context_recall = recall
    tools = provider.get_tool_schemas() + [{"name": "unrelated_tool"}]
    # Hermes can rotate the session after publishing its turn's runtime context.
    with scoped_runtime_main(dict(runtime, api_mode="codex_app_server", session_id="prior-segment")):
        provider.on_turn_start(1, query)
        assert provider.prefetch(query) == ""
        assert provider.get_tool_schemas() == []
        assert decode(provider.handle_tool_call("memory_context_retrieval", {"question": query}).encode()) == {
            "status": "unavailable", "code": "codex_app_server_unsupported",
        }
        assert recall.execute({"tools": tools}, lambda request: request, session, "codex_app_server") == {
            "tools": [{"name": "unrelated_tool"}],
        }
        provider._context_recall = None
        provider._run_recall = unexpected
        assert provider.prefetch(query) == ""
        pending_prefetch = ctx_bound(provider.queue_prefetch)
        pending_sync = ctx_bound(provider.sync_turn)
        assert engine.get_tool_schemas() == []
        with patch("reliquary_hermes.ego_context.ego_enabled", side_effect=unexpected):
            assert engine.select_context([{"role": "system", "content": "identity"}], budget_tokens=1000) is None
        assert decode(engine.handle_tool_call("pin_anchor", {}).encode())["status"] == "unavailable"

    with scoped_runtime_main(dict(runtime, api_mode="codex_responses")):
        # Hermes binds the originating turn context when it queues these callbacks.
        pending_prefetch(query, session_id=session)
        assert provider._prefetch is None
        pending_sync(query, "answer", session_id=session)
        assert engine.get_tool_schemas()
        provider._run_recall = lambda *args: ("A selected Memory", None)
        assert provider.prefetch(query) == "A selected Memory"

        captured = []
        provider._set_source_scope = lambda session_id, *, source_turn=None, stock_started=None: session_id == session
        provider._source.submit = captured.append
        provider.sync_turn(query, "answer", session_id=session, messages=[
            {"message_uid": "question", "role": "user", "timestamp": 101, "content": query},
            {"message_uid": "reply", "role": "assistant", "timestamp": 102, "content": "answer"},
        ])
        assert len(captured) == 1
        assert captured[0].session_id == session


def test_stock_app_server_turn_disables_reliquary(stock_release_checkout, tmp_path):
    _run_probe(_stock_app_server_turn_disables_reliquary, stock_release_checkout, tmp_path)


def _responses_retry_cannot_confirm_prunable_context():
    import json
    from threading import Lock
    from types import SimpleNamespace

    from reliquary_hermes.memory_context import ContextRecall, schemas
    from tools.budget_config import DEFAULT_BUDGET

    reference = "a" * 32
    marker = json.dumps({"reliquary_context_pending": reference})
    large = "evidence " * (DEFAULT_BUDGET.default_result_size // 9 + 1)
    actions = []
    recall = ContextRecall(SimpleNamespace(_lock=Lock(), _session_id="chat", _turn_id="first"))

    def call(_session, _turn, action):
        actions.append(action)
        if action["action"] == "stage":
            return {"delivery_id": "first", "exact_tools": True,
                    "projections": [{"result_id": reference, "content": large}]}
        return {"exact_tools": False}

    recall.call = call
    request = {"tools": schemas(), "input": [
        {"type": "message", "role": "user", "content": "x" * DEFAULT_BUDGET.turn_budget},
        {"type": "function_call_output", "call_id": "looked-up", "output": marker},
    ]}
    wire = recall.execute(request, lambda payload: payload, "chat", "codex_responses")
    assert actions[-1] == {"action": "complete", "delivery_id": "first", "received": False}
    assert json.loads(wire["input"][-1]["output"])["status"] == "unavailable"
    assert [entry["name"] for entry in wire["tools"]] == ["memory_context_retrieval"]
    assert request["input"][-1]["output"] == marker


def test_responses_retry_cannot_confirm_prunable_context(stock_release_checkout, tmp_path):
    _run_probe(_responses_retry_cannot_confirm_prunable_context, stock_release_checkout, tmp_path)


@pytest.mark.parametrize("api_mode", ["chat_completions", "codex_responses", "anthropic_messages", "bedrock_converse"])
def test_stock_hermes_context_package_and_exact_followup(stock_release_checkout, tmp_path, api_mode):
    names = ("MEMORY_CONTEXT_HOST_BINARY", "MEMORY_CONTEXT_CLI", "MEMORY_CONTEXT_FIXTURE")
    if not all(os.environ.get(name) for name in names):
        pytest.skip("Set the Context host, CLI and disposable owner fixture paths")
    fixtures = {name: Path(os.environ[name]).resolve(strict=True) for name in names}
    fixtures["MEMORY_CONTEXT_API_MODE"] = api_mode
    _run_probe(_stock_context_turn, stock_release_checkout, tmp_path, fixture_paths=fixtures)
