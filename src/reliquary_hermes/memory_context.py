"""Stock Hermes request middleware for a scoped Reliquary Context turn."""

from copy import deepcopy
import json
import os
import time
from types import SimpleNamespace

from . import CODEX_APP_SERVER, _app_server_turn
from .client import HostUnavailable
from .validation import ContractError, canonical, decode

CONTEXT = "memory_context_retrieval"
EXACT = {"archive_read": "archive", "echo_read": "echo",
         "memory_read": "memory", "memory_traverse": "traverse"}
TOOL_NAMES = {CONTEXT, *EXACT}
DIRECT_TOOLS = {"memory_query", "refine_query", "traverse_graph"}
_RESULT_ROWS = {"chat_completions": "messages", "codex_responses": "input",
                "anthropic_messages": "messages", "bedrock_converse": "messages"}
_MARKER = "reliquary_context_pending"
_NOTICE = "Information relevant to this prompt may be available in memory."
_NOTICE_PREFIX = _NOTICE + " The matching RELs are "


def schemas():
    descriptions = {
        "archive_read": "Read the exact Archive source cited in the received memory context.",
        "echo_read": "Read Echo execution evidence for an exact cited Archive source.",
        "memory_read": "Read the exact Memory or Observation cited in the received context.",
        "memory_traverse": "Explore the local Graph from an exact Memory cited in the received context.",
    }
    token = {"type": "string", "minLength": 1, "maxLength": 32}
    return [{"name": CONTEXT,
             "description": "Ask Reliquary a memory question and receive sourced context. Use earlier package IDs to investigate remaining gaps.",
             "parameters": {"type": "object", "properties": {
                 "question": {"type": "string", "minLength": 1, "maxLength": 4096},
                 "earlier_packages": {"type": "array", "items": token, "maxItems": 50},
             }, "required": ["question"], "additionalProperties": False}}] + [
        {"name": name, "description": description,
         "parameters": {"type": "object", "properties": {"reference": token},
                        "required": ["reference"], "additionalProperties": False}}
        for name, description in descriptions.items()
    ]


class ContextRecall:
    def __init__(self, provider):
        self.provider = provider
        self._route = None

    def is_direct_turn(self, session, turn):
        return self._route == (session, turn, False)

    def call(self, session, turn, action, *, explicit=False):
        provider = self.provider
        complete = action["action"] == "complete"
        client, raw, epoch = provider._request_bytes(
            "memory_context", action, session_id=session, turn_id=turn, current_turn=not complete)
        source, cut = provider._source_disclosure()
        response = client.request(raw, recall_tool=explicit)
        if not complete:
            provider._check_source_disclosure(source, cut)
        with provider._lock:
            if provider._scope_epoch != epoch or provider._session_id != session:
                raise HostUnavailable("retrieval_scope_changed")
        if response.status != "ok":
            raise HostUnavailable("context_unavailable")
        return decode(response.result_json)

    def notice(self, query, session, turn):
        try:
            response = self.call(session, turn, {"action": "notice", "query": query})
            notice = response.get("notice")
            if notice == _NOTICE:
                return _NOTICE
            if isinstance(notice, str) and notice.startswith(_NOTICE_PREFIX) and notice.endswith("."):
                labels = json.loads(notice[len(_NOTICE_PREFIX):-1])
                if isinstance(labels, list) and labels and all(isinstance(label, str) for label in labels):
                    return _NOTICE_PREFIX + json.dumps(labels, ensure_ascii=False) + "."
            return ""
        except (HostUnavailable, OSError, ValueError):
            return ""

    def invoke(self, name, args, session, turn):
        if name == CONTEXT:
            action = {"action": "retrieve", "question": args.get("question"),
                      "package_ids": args.get("earlier_packages", []), "request_time_ns": time.time_ns(),
                      "calendar_zone": os.environ.get("TZ") or "UTC"}
        elif name in EXACT:
            action = {"action": "exact", "tool": EXACT[name], "reference": args.get("reference")}
        else:
            return _unavailable()
        try:
            result = self.call(session, turn, action, explicit=True)
            return canonical({_MARKER: result["result_id"]}).decode("utf-8")
        except (ContractError, HostUnavailable, KeyError, OSError):
            return _unavailable()

    def execute(self, request, next_call, session_id, api_mode, provider=None, base_url=None, **_):
        tool_config = request.get("toolConfig")
        tools = (tool_config if isinstance(tool_config, dict) else request).get("tools")
        if not isinstance(tools, list) or not (TOOL_NAMES | DIRECT_TOOLS).intersection(map(_tool_name, tools)):
            return next_call(request)
        result_key = _RESULT_ROWS.get(api_mode)
        supports_context = result_key is not None and isinstance(request.get(result_key), list)
        app_server = api_mode == CODEX_APP_SERVER or _app_server_turn()
        with self.provider._lock:
            own_session, turn = self.provider._session_id, self.provider._turn_id
            if session_id and session_id == own_session and not app_server:
                if self._route is None or self._route[:2] != (session_id, turn):
                    # Keep one retrieval path for the turn, including provider retries.
                    self._route = (session_id, turn, supports_context)
                context_mode = self._route[2]
        if not session_id or session_id != own_session:
            return next_call(request)
        if app_server:
            return next_call(_with_tools(request, set()))
        if not context_mode:
            return next_call(_with_tools(request, DIRECT_TOOLS))
        if not supports_context:
            return next_call(_with_tools(request, set()))

        safe = _with_tools(request, {CONTEXT})
        rows = request[result_key]
        pending = {path: reference for path, text in _tool_result_fields(rows, api_mode)
                   if (reference := _pending(text)) is not None}
        delivery_id = None
        try:
            stage = self.call(session_id, turn, {"action": "stage", "result_ids": list(dict.fromkeys(pending.values()))})
            delivery_id = stage.get("delivery_id")
            projections = {item["result_id"]: item["content"] for item in stage["projections"]}
            exact_tools = stage["exact_tools"]
            outgoing = _project(rows, pending, projections)
            if not _permitted_egress(projections.values(), api_mode, outgoing, provider, base_url):
                if delivery_id:
                    settled = self.call(session_id, turn, {"action": "complete", "delivery_id": delivery_id,
                                                          "received": False})
                    exact_tools = settled["exact_tools"]
                delivery_id = None
                outgoing = _project(rows, pending, {})
            safe = _with_tools(request, TOOL_NAMES if exact_tools else {CONTEXT})
            safe[result_key] = outgoing
        except (ContractError, HostUnavailable, OSError, KeyError, TypeError, ValueError, ImportError):
            # The request can still run with the general tool, with opaque
            # results and no newly advertised exact access.
            safe = _with_tools(request, {CONTEXT})
            delivery_id = None
        response = next_call(safe)
        if delivery_id:
            try:
                if _received(api_mode, response):
                    self.call(session_id, turn, {"action": "complete", "delivery_id": delivery_id, "received": True})
            except (ContractError, HostUnavailable, OSError, ImportError, AttributeError):
                # The persisted status remains the recovery authority. An
                # exact tool call is checked again at Core dispatch.
                pass
        return response


def _received(api_mode, response):
    from agent.transports import get_transport

    if getattr(response, "status", None) in ("failed", "cancelled", "queued", "in_progress"):
        return False
    if api_mode == "codex_responses" and not getattr(response, "output", None):
        return False
    transport = get_transport(api_mode)
    return transport is not None and transport.validate_response(response)


def _permitted_egress(contents, api_mode, rows, provider, base_url):
    from agent.redact import redact_for_egress

    if any(redact_for_egress(content, urls=True) != content for content in contents):
        return False
    if api_mode != "codex_responses" or not contents:
        return True

    from agent.codex_responses_adapter import _neutralize_harmony_tokens, classify_responses_route
    from tools.budget_config import DEFAULT_BUDGET

    route = classify_responses_route(SimpleNamespace(provider=provider, base_url=base_url))
    if route.is_codex_backend and any(_neutralize_harmony_tokens(content) != content for content in contents):
        return False
    # Hermes can spill large inline outputs during a zero-event Responses retry.
    return (all(len(content) <= DEFAULT_BUDGET.default_result_size for content in contents)
            or len(json.dumps(rows, default=str).encode("utf-8")) <= DEFAULT_BUDGET.turn_budget)


def _tool_name(tool):
    if isinstance(tool, dict):
        function = tool.get("function") or tool.get("toolSpec")
        value = function.get("name") if isinstance(function, dict) else tool.get("name")
        return value.removeprefix("mcp__") if isinstance(value, str) else None
    return None


def _with_tools(request, allowed, *, managed=TOOL_NAMES | DIRECT_TOOLS):
    tool_config = request.get("toolConfig")
    bedrock = isinstance(tool_config, dict)
    from_tools = tool_config["tools"] if bedrock else request["tools"]
    hidden = managed - allowed
    tools = [tool for tool in from_tools if _tool_name(tool) not in hidden]
    if bedrock:
        if tools:
            return dict(request, toolConfig=dict(tool_config, tools=tools))
        return {key: value for key, value in request.items() if key != "toolConfig"}
    if tools:
        return dict(request, tools=tools)
    return {key: value for key, value in request.items() if key not in {"tools", "tool_choice"}}


def _tool_result_fields(rows, api_mode):
    for index, row in enumerate(rows):
        if not isinstance(row, dict):
            continue
        if api_mode == "chat_completions" and row.get("role") == "tool":
            yield (index, "content"), row.get("content")
        elif api_mode == "codex_responses" and row.get("type") == "function_call_output":
            yield (index, "output"), row.get("output")
        elif api_mode in {"anthropic_messages", "bedrock_converse"} and row.get("role") == "user":
            blocks = row.get("content")
            if not isinstance(blocks, list):
                continue
            for position, block in enumerate(blocks):
                if not isinstance(block, dict):
                    continue
                path = (index, "content", position)
                if api_mode == "anthropic_messages" and block.get("type") == "tool_result":
                    yield (*path, "content"), block.get("content")
                elif api_mode == "bedrock_converse":
                    result = block.get("toolResult")
                    parts = result.get("content") if isinstance(result, dict) else None
                    if isinstance(parts, list) and len(parts) == 1 and isinstance(parts[0], dict):
                        yield (*path, "toolResult", "content", 0, "text"), parts[0].get("text")


def _project(rows, pending, projections):
    if not pending:
        return rows
    outgoing = deepcopy(rows)
    for path, reference in pending.items():
        parent = outgoing
        for key in path[:-1]:
            parent = parent[key]
        parent[path[-1]] = projections.get(reference, _unavailable())
    return outgoing


def _pending(text):
    if not isinstance(text, str):
        return None
    try:
        payload = json.loads(text)
    except (ValueError, TypeError):
        return None
    if not isinstance(payload, dict) or set(payload) != {_MARKER}:
        return None
    value = payload[_MARKER]
    if isinstance(value, str) and len(value) == 32 and all(char in "0123456789abcdef" for char in value):
        return value
    return None


def _unavailable():
    return '{"status":"unavailable","code":"context_unavailable"}'
