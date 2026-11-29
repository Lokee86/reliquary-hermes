"""Keep explicit Memory requests with the originating host turn and source job."""

from .source_capture import live_capture_witness_supported
from .validation import ContractError, identifier, integer, obj, require, sequence
NAME = "create_memory"
SCHEMA = {
    "name": NAME,
    "description": ("Request a saved Memory when the user explicitly asks you to remember something "
                    "from this turn. A pending result means processing will happen after the turn. "
                    "Confirm a save only if the reported status is saved."),
    "parameters": {"type": "object", "properties": {}, "additionalProperties": False},
}


def binding(value):
    fields = obj(value, {"request_id", "owner", "history_generation", "phy"})
    result = {}
    for key, size in (("request_id", 32), ("owner", 16), ("history_generation", 32), ("phy", 16)):
        if key == "phy" and fields[key] is None:
            result[key] = None
            continue
        data = [integer(byte, 0, 255) for byte in sequence(fields[key], size)]
        require(len(data) == size and any(data), "invalid_memory_retention_binding")
        result[key] = data
    return result


def admitted_turn(session_id, cutoff):
    if cutoff is None or not live_capture_witness_supported():
        return None
    from agent.memory_provider import memory_source_admission

    admission = memory_source_admission.get()
    if (admission is None or admission.session_id != session_id or
            admission.profile_owner_subject is None or admission.started_at <= cutoff):
        return None
    try:
        return identifier(admission.admission_id)
    except ContractError:
        return None


def filter_request(memory_provider, request, next_call, session_id, api_mode, **_):
    from . import CODEX_APP_SERVER
    from .memory_context import _tool_name, _with_tools

    tool_config = request.get("toolConfig")
    tools = (tool_config if isinstance(tool_config, dict) else request).get("tools")
    if (isinstance(tools, list) and NAME in map(_tool_name, tools)
            and (api_mode == CODEX_APP_SERVER or
                 memory_provider._memory_retention_visibility(session_id) is False)):
        request = _with_tools(request, set(), managed={NAME})
    return next_call(request)
