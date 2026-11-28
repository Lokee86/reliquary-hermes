"""Stock Hermes request middleware for a scoped Reliquary Context turn."""

import json
import os
import time

from .client import HostUnavailable
from .validation import ContractError, canonical, decode

CONTEXT = "memory_context_retrieval"
EXACT = {"archive_read": "archive", "echo_read": "echo",
         "memory_read": "memory", "memory_traverse": "traverse"}
TOOL_NAMES = {CONTEXT, *EXACT}
_MARKER = "reliquary_context_pending"
_NOTICE = "Information relevant to this prompt may be available in memory."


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
            return _NOTICE if response.get("notice") == _NOTICE else ""
        except (ContractError, HostUnavailable, OSError):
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

    def execute(self, request, next_call, session_id, api_mode, **_):
        tools = request.get("tools")
        if not isinstance(tools, list) or CONTEXT not in {_tool_name(tool) for tool in tools}:
            return next_call(request)
        with self.provider._lock:
            own_session, turn = self.provider._session_id, self.provider._turn_id
        if not session_id or session_id != own_session:
            return next_call(request)
        if api_mode != "chat_completions" or not isinstance(request.get("messages"), list):
            return next_call(_with_tools(request, set()))

        safe = _with_tools(request, {CONTEXT})
        messages = safe["messages"]
        indices = {index: pending for index, row in enumerate(messages)
                   if (pending := _pending(row)) is not None}
        delivery_id = None
        try:
            stage = self.call(session_id, turn, {"action": "stage", "result_ids": list(dict.fromkeys(indices.values()))})
            delivery_id = stage.get("delivery_id")
            projections = {item["result_id"]: item["content"] for item in stage["projections"]}
            exact_tools = stage["exact_tools"]
            if any(not _permitted_egress(content) for content in projections.values()):
                if delivery_id:
                    settled = self.call(session_id, turn, {"action": "complete", "delivery_id": delivery_id,
                                                          "received": False})
                    exact_tools = settled["exact_tools"]
                delivery_id = None
                projections = {}
            safe = _with_tools(request, TOOL_NAMES if exact_tools else {CONTEXT})
            if indices:
                safe["messages"] = [
                    dict(row, content=projections.get(indices[index], _unavailable())) if index in indices else row
                    for index, row in enumerate(messages)
                ]
        except (ContractError, HostUnavailable, OSError, KeyError, TypeError, ValueError, ImportError):
            # The request can still run with the general tool, with opaque
            # results and no newly advertised exact access.
            safe = _with_tools(request, {CONTEXT})
            delivery_id = None
        response = next_call(safe)
        if delivery_id and getattr(response, "choices", None):
            try:
                self.call(session_id, turn, {"action": "complete", "delivery_id": delivery_id, "received": True})
            except (ContractError, HostUnavailable, OSError):
                # The persisted status remains the recovery authority. An
                # exact tool call is checked again at Core dispatch.
                pass
        return response


def _permitted_egress(content):
    from agent.redact import redact_for_egress

    return redact_for_egress(content, urls=True) == content


def _tool_name(tool):
    if isinstance(tool, dict):
        function = tool.get("function")
        value = function.get("name") if isinstance(function, dict) else tool.get("name")
        return value if isinstance(value, str) else None
    return None


def _with_tools(request, allowed):
    tools = [tool for tool in request["tools"] if _tool_name(tool) not in TOOL_NAMES or _tool_name(tool) in allowed]
    if tools:
        return dict(request, tools=tools)
    return {key: value for key, value in request.items() if key not in {"tools", "tool_choice"}}


def _pending(row):
    if not isinstance(row, dict) or row.get("role") != "tool" or not isinstance(row.get("content"), str):
        return None
    try:
        payload = json.loads(row["content"])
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
