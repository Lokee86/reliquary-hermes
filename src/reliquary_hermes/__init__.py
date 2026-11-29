"""Reliquary Hermes protocol constants and standalone provider registration."""

from pathlib import Path
import logging
import os
import sys


HERMES_REVISION = "2bd378ed1b8d6bf2192cb26e0a55ff3091e6bd19"
HERMES_REMOVALS_REVISION = "4f1bf621049ebbf811ed4a3b1cc444c910db5d0f"
PROTOCOL_VERSION = 1
CODEX_APP_SERVER = "codex_app_server"
logger = logging.getLogger(__name__)


def _app_server_turn():
    # Hermes scopes this to the turn and copies it to provider workers.
    runtime = sys.modules.get("agent.auxiliary_client")
    value = getattr(runtime, "_runtime_main_value", None)
    return callable(value) and value("api_mode") == CODEX_APP_SERVER


def register(context):
    llm = getattr(context, "llm", None)
    if llm is None:
        logger.warning("Reliquary hosted inference unavailable: Hermes ctx.llm completions are required.")
    else:
        on_unload = getattr(context, "on_unload", None)
        if callable(on_unload):
            try:
                from .inference_worker import HostedInferenceWorker
                from .provider import _availability_home

                worker = HostedInferenceWorker(llm, str(_availability_home()))
                worker.start()
                on_unload(worker.stop)
            except (OSError, RuntimeError, ValueError):
                logger.warning("Reliquary hosted inference worker could not bind to the current Hermes profile.")
        else:
            logger.warning("Reliquary hosted inference unavailable: plugin unload lifecycle is unsupported.")
    from .provider import ReliquaryMemoryProvider
    if callable(getattr(context, "register_context_engine", None)):
        from .ego_context import register as register_ego
        register_ego(context)

    register_memory_provider = getattr(context, "register_memory_provider", None)
    if callable(register_memory_provider):
        provider = ReliquaryMemoryProvider()
        register_middleware = getattr(context, "register_middleware", None)
        from . import memory_retention, stock_retention
        native_retention = memory_retention.live_capture_witness_supported()
        from .source_capture import turn_attribution_supported

        if (not turn_attribution_supported() and stock_retention.supported()
                and callable(register_middleware) and callable(getattr(context, "register_hook", None))):
            def observe_turn(session_id, turn_id, conversation_history, **_):
                stock_retention.active_adapter().observe(session_id, turn_id, conversation_history)

            def execute_tool(args, next_call, tool_name, session_id=None, turn_id=None, tool_call_id=None, **_):
                if tool_name != memory_retention.NAME:
                    return next_call(args)
                return stock_retention.active_adapter().execute(args, next_call, session_id, turn_id, tool_call_id)

            context.register_hook("pre_llm_call", observe_turn)
            provider._stock_retention = register_middleware("tool_execution", execute_tool) is not None
        if (native_retention or provider._stock_retention) and callable(register_middleware):
            def filter_retention(request, next_call, **kwargs):
                return memory_retention.filter_request(provider, request, next_call, **kwargs)

            provider._retention_enabled = register_middleware("llm_execution", filter_retention) is not None
        if os.environ.get("RELIQUARY_HERMES_MEMORY_CONTEXT", "1") == "1" and callable(register_middleware):
            from .memory_context import ContextRecall

            recall = ContextRecall(provider)
            if register_middleware("llm_execution", recall.execute) is not None:
                provider._context_recall = recall
        register_memory_provider(provider)
    if Path(__file__).with_name("host-pin.json").is_file():
        from .source_observer import register as register_observer

        register_observer(context)
