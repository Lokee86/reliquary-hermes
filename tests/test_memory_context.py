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
    import sys
    from threading import Event, Thread
    from time import monotonic, sleep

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
    host = Path(os.environ["MEMORY_CONTEXT_HOST_BINARY"])
    token = "context-fixture-" + "x" * 38
    save_settings(home, {
        "profile_id": "context-stock", "principal_id": "context-fixture",
        "main_rel": str(rel), "active_phy": str(phy), "projects": {},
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
            calls.append(request)
            latest = request["messages"][-1]
            if len(calls) == 1:
                self.reply(request, tool(context, {"question": "Which Quasar packet flag is set?"}, 1), "tool_calls")
            elif len(calls) == 2:
                try:
                    reference = json.loads(latest["content"])["claims"][0]["references"][0]
                except (KeyError, ValueError, TypeError):
                    self.reply(request, {"role": "assistant", "content": "Package unavailable."}, "stop")
                else:
                    self.reply(request, tool("memory_read", {"reference": reference}, 2), "tool_calls")
            else:
                self.reply(request, {"role": "assistant", "content": answer}, "stop")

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
        worker.configure_embeddings(home, base, Path(os.environ["MEMORY_CONTEXT_CLI"]))
        starter = HostClient(state, "context-stock", "context-fixture", token, binary=host)
        cleanup.callback(starter.cancel_startup)
        starter.attach(session_id)
        logging.basicConfig(level=logging.INFO)
        discover_plugins(force=True)
        cleanup.callback(get_plugin_manager().unload, "reliquary")
        assert readiness.wait(20), "The stock completion worker never probed its route"
        agent = AIAgent(provider="custom", base_url=base + "/v1",
                        api_key="synthetic-hosted-inference-key", model="fixture-chat",
                        session_id=session_id, quiet_mode=True, max_iterations=4, skip_memory=False)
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
        assert len(calls) == 4, (failures, [row["messages"][-1] for row in calls])
        names = lambda call: {entry["function"]["name"] for entry in call["tools"] if "function" in entry}
        direct = {"memory_query", "refine_query", "traverse_graph"}
        assert names(calls[0]) & (exact | {context}) == {context}
        assert all(direct.isdisjoint(names(call)) for call in calls)
        assert names(calls[3]) & (exact | {context}) == {context}
        assert "Information relevant to this prompt may be available in memory." in json.dumps(calls[0]["messages"])
        assert memory not in json.dumps(calls[0]["messages"])
        assert exact | {context} <= names(calls[1])
        assert answer in calls[1]["messages"][-1]["content"]
        assert memory in calls[2]["messages"][-1]["content"]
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
    response = recall.execute({"tools": tools, "input": []}, lambda request: request, "chat", "codex_responses")
    assert [tool["name"] for tool in response["tools"]] == [
        "memory_query", "refine_query", "traverse_graph", "unrelated_tool",
    ]
    assert recall.is_direct_turn("chat", "first")
    assert not recall.is_direct_turn("chat", "next")


def test_stock_hermes_context_package_and_exact_followup(stock_release_checkout, tmp_path):
    names = ("MEMORY_CONTEXT_HOST_BINARY", "MEMORY_CONTEXT_CLI", "MEMORY_CONTEXT_FIXTURE")
    if not all(os.environ.get(name) for name in names):
        pytest.skip("Set the Context host, CLI and disposable owner fixture paths")
    fixtures = {name: Path(os.environ[name]).resolve(strict=True) for name in names}
    _run_probe(_stock_context_turn, stock_release_checkout, tmp_path, fixture_paths=fixtures)
