# HP01 pinned Hermes host audit

## Purpose

The 0.1.0 catalog entry adds root directory registration for `reliquary`, including its source lifecycle observer. Credentials use `agent.secret_scope.get_secret` with profile fencing, rather than reading `.env` directly. Generic plugin discovery has no memory-provider registration method; the entry registers that slot when Hermes' provider collector supplies it, and registers the hook through the public plugin context. Historical pinned-host evidence below remains scoped to the stated revisions.

Record the pinned Hermes lifecycle, source identity, privacy and plugin surfaces used by the Reliquary integration.

## Overview

### Current stock Hermes target

The supported stock Hermes baseline is `v0.23.4` at `8fc0374447313e276f6b9a2764bfc750190c966a`. Reliquary uses the active profile's `ctx.llm.acomplete_structured` method from `agent/plugin_llm.py`. [Verification](verification.md#stock-hermes-native-embedding-target)

The completion worker uses stock `ctx.llm` only for ordinary/structured completions and negotiates worker `protocol_version=2`. `host/src/embedding_route.rs` selects the separate native Switchboard route from the existing `processing.json` CVCFG pointer. `vendor/reliquary/crates/reliquary-switchboard/src/protected_config.rs::ResolvedEmbeddingRoute` resolves only the embedding slot and referenced protected credential; `transport.rs::ConfiguredEmbeddingEndpoint` uses `OpenAiReady`, binds the endpoint hash, and sends distinct query/document modes. The broker carries completion and opt-in Perception requests. Embedding vectors and their provider credentials stay in the native host. [Inference protocol](protocol.md#hosted-inference)

Embedding support does not imply any of these separate host features:

- Automatic capture requires trusted native creation proof and the filtered completed-turn callback. Explicit history import uses the separate privacy-filtered history-export capability. The provider consumes the supported Hermes handoffs.
- Trusted session project attribution still gates dedicated routing; without it, new sessions use General and existing accepted bindings remain intact.
- A committed transcript-removal journal remains a separate authority for durable delete/rewind recovery; historical removal-pin evidence does not establish that stock v0.23.4 supplies it.
- Desktop native mutation admission and bounded byte-transport SDK support remain separate from completion and embedding availability; Web fallback, List and inspector retain their documented capability gates.

The stock v0.23.4 turn setup publishes the active transport to the runtime context before prefetch. Hermes carries that context to its provider workers, including post-turn sync. Reliquary uses this scope to skip App Server turns. [Turn setup](https://github.com/NousResearch/hermes-agent/blob/v0.23.4/agent/turn_context.py#L584-L607) · [Provider background callbacks](https://github.com/NousResearch/hermes-agent/blob/v0.23.4/agent/memory_manager.py#L496-L505)

The following historical probes use their own revisions for the MemoryProvider ABC, trusted history, and transcript-removal contracts.

### Historical authenticated inference extension

The independent embedding API is audited at Hermes `168a923023a7018be3dbf66530531dd20b1834b9`, submitted as [Hermes PR #154202](https://github.com/NousResearch/hermes-agent/pull/154202). `PluginContext.llm` supplies `complete_structured/acomplete_structured` and additive `embed/aembed`. The embedding selection belongs to `auxiliary.embedding`; override trust gates, profile-scoped credentials, pool recovery, and unsupported-grant rejection remain in Hermes. The upstream gate passed 359 distinct tests and all 16 repository checks using deterministic local models and test credentials.

Historically, `HERMES_INFERENCE_REVISION` pinned that extension audit separately from the history/ABC baseline below. That route checked `embed/aembed` and reported `embedding_unavailable` on older builds. These are extension-era facts, not prerequisites or error semantics for the current native embedding target. The dedicated completion worker still inherits its owning profile/secret context and a scope-free runtime lease. [Current inference protocol](protocol.md#hosted-inference)

The 2026-11-08 HP01-R1 audit repins the HP01 contract to stable Hermes v0.23.0. Local source probes exercise persistence, provider egress and committed lifecycle dispatch against synthetic history in isolated profiles.

## Pin and source authority

The audited Hermes revision is stable `v0.23.0` at `2bd378ed1b8d6bf2192cb26e0a55ff3091e6bd19` in the detached `hermes-agent-reliquary-hp01-v023` worktree. GitHub records the release as immutable, published on November 5, 2026 and neither a draft nor a prerelease. The annotated tag object is `df1774294af26285ae758c6114f3f2f60e2a602d`. [Upstream release](https://github.com/NousResearch/hermes-agent/releases/tag/v0.23.0)

Historical pin evidence comes from `cf4f3a7396814ffcaef69d9af09f7cfdade3ddbe` in the October canary worktree. The standalone contract started at `428f297604afc4fe43765001e9d4939bae617861` on `hp01/freeze-hermes-contract`. The native 2.1 implementation spec linked by the README governs this audit.

The observations below apply to the historical v0.23.0 stable SHA. Its `Discovery.validate` enforced a single exact host revision and protocol version. An upgrade requires a new audit and contract test run; the historical real-process probe verified that baseline and rejected the earlier canary pin. This is not evidence of current v0.23.4 discovery acceptance.

## Actual lifecycle surface

`agent/memory_provider.py::MemoryProvider` defines:

- Required `name`, `is_available`, `initialize(session_id, **kwargs)` and `get_tool_schemas`. `is_available` is configuration/dependency-only, with no network.
- `initialize` gets profile-scoped `hermes_home`, platform, and possibly `agent_context`, agent identity/workspace, parent session and user IDs. No default-home fallback is permitted.
- `prefetch(query, *, session_id='')` returns formatted context. `queue_prefetch` queues background recall. `recall_status` describes only the latest actual prefetch.
- `sync_turn(user_content, assistant_content, *, session_id='', messages=None, turn_author=None)` receives OpenAI-style messages and per-turn author `{id, name, is_bot}`. The callback supplies no explicit branch ID, source revision or durable Reliquary import receipt.
- Optional `on_turn_start`, `on_session_end`, `on_session_switch(new_session_id, *, parent_session_id='', reset=False, rewound=False, **kwargs)`, pre-compression and parent-side delegation hooks. A switch/rewind notification is not itself an authoritative source export.
- `get_config_schema`/`save_config` support provider setup. The generic setup path is `hermes memory setup` and supported `post_setup`, not a parallel Reliquary command.

`agent/memory_manager.py::initialize_all` injects `hermes_home` and binds each fresh provider instance to that profile. `agent/memory_caller_scope.py::caller_scope` fences tool and lifecycle calls to the owning home and refuses unresolved callers in multiplexed processes. The manager refuses a provider instance shared across profile homes. Reliquary loads settings and credentials from its explicit home and keeps attachment state on the instance. `sync_all` serializes background writes and forwards scrubbed transcript and tool content with supported `turn_author` metadata.

`agent/memory_provider.py::ctx_bound` and `spawn_context_thread` propagate caller contextvars. The manager uses these for worker/prefetch work. The test suite imports these real helpers from the pinned, dependency-free ABC module and verifies isolation across worker threads. No full Hermes application import is performed.

The profile-scoped plugin router exposes a separate pre-configuration API. The manifest imports the active profile's installed Python provider through Hermes `plugins.memory.import_provider_module`. The Desktop SDK registers a native sidebar route, exposes `pickOpenPath()` and sends `ctx.rest()` through the active profile's gateway. `hermes_cli/dashboard_auth/native_http.py` verifies one-use local native grants. At the stable pin, hosted forwarding carries ordinary Hermes authentication and drops the verified native admission. A compatible Hermes host binds the redeemed grant to the target worker's home, carries the decision over private IPC, and strips the native ticket. Reliquary accepts native worker mutations only when the request carries both hosted Hermes admission and verified native admission and has no Origin. Browser mutations continue to require same-origin admission.

HU06 derives `desktop_native_mutations` from the authenticated setup-status request in its active profile. Desktop uses that result to offer setup and writes on compatible hosts and supports reads on stock hosts. Web setup and writes use the browser admission path on both hosts. [Stock and fixed Hermes verification](verification.md#hu06-stock-and-fixed-hermes-acceptance)

The pinned `agent/turn_context.py` turn prologue calls `on_turn_start` before `MemoryManager.prefetch_all` and asks the manager to describe the returned recall for the indicator. The manager gives external prefetch an eight-second default budget. Provider tools register OpenAI-style schemas and return a JSON string through the manager's profile-scoped dispatch. Reliquary reserves a shorter loopback retrieval budget and resets recall state when the session or turn changes.

The lifecycle signatures and context helpers remain compatible. The ABC adds optional profile creation and rename hooks and provider-backed dashboard config methods. Reliquary uses its existing setup path and needs no adapter for those additions. The primary context owns ingestion. A delegation result enters through its parent-authorized path. Per-turn author and group metadata describe the source actor. The registered PHY supplies the stable Reliquary `user_id` at session admission. The host must also verify the author of each personal Memory's source turn.

## Project membership and provider admission

The pinned Hermes v0.23.0 checkout and the installed Hermes backend at `104a7c4158e98719750e32347cd4101a7b35bc8d` expose first-class projects through `hermes_cli.projects_db`. `projects.list` and `projects.create` in the gateway call that same profile-scoped registry. The dashboard workspace-discovery route also probes session-derived Git roots with scanning disabled. Reliquary reads the project registry directly through its Hermes module API.

Neither audited backend supplies a stable project ID for a conversation. Desktop's `desktopSessionCreateParams` and the gateway's `session.create` send and store a working directory. The Desktop project tree projects session placement from that directory and repository state. Moving a session calls `session.workspace.move` with a new directory. The web workspace picker sends only `cwd` to the PTY route. Provider initialization and switching have no canonical project membership to forward.

The project-routing capability requires a Hermes host to persist explicit first-class session membership, verify it against the owning profile's registry and forward its stable ID as `session_project_id` in MemoryProvider `initialize` and `on_session_switch`. A host that implements this contract can expose integer `SESSION_PROJECT_ATTRIBUTION_VERSION = 1` in `agent.memory_provider`. Reliquary accepts the lifecycle field only with that capability and sends it on the signed provider attach call. Both audited hosts lack it, so fresh sessions use General memory on those hosts. Previously accepted routes continue to apply. The project-routing gate requires a host change and live verification through its ordinary project-chat path. The REL role comes from the configured selection. Both General and dedicated roles accept every verified REL 2.1 header scope.

## Source identity and copy limitations

`agent/message_metadata.py` defines `message_uid` as the durable logical message ID, retained through host copies, rotation, compaction and rewrite, and restored unconditionally. `_row_id` is a physical row ID, reissued per copy and optionally exposed. A content hash is a revision witness, not a replacement message ID. Identical text can belong to different logical messages.

`agent/turn_finalizer.py::finalize_turn` persists the normal completed turn before passing the live `messages` list to `run_agent.py::_sync_external_memory_for_turn`. The batch persistence path mints each new `message_uid` and sets the stored timestamp in `hermes_state_messages.py::_insert_message_rows`. After commit, `agent/session_persistence.py::_db_flush_write` calls `agent/transcript_repair.py::sync_flushed_message_markers` to copy both fields onto the live messages. Stable persistence tracks already-durable logical IDs during rewrites. The turn-sync adapter forwards the list to `MemoryManager.sync_all`, whose egress scrubbing preserves the IDs and times. `tests/test_pinned_source.py` verifies that the stored rows, live messages and provider callback agree on both fields and that the callback scrubs secrets. The probe executes the source-defined adapter and real persistence and manager code without starting a model turn.

The stable finalizer skips memory sync for a vetoed turn. On a later completed turn, `sync_turn` can still carry an earlier vetoed prompt in a row's display metadata. The new withheld-prompt filtering in the manager applies to other hooks. `capture_snapshot` copies the placeholder content and discards display metadata, as verified by the stable probe.

The callback is a live handoff. The stable provider interface supplies no authorized catch-up export or cursor for missed turns or lifecycle events. The CLI session export is a separate backup surface with different redaction behavior. The state-store reader is used only as audit evidence. Messages missing required UID/time fail copy validation. Insomnia holds personal proposals when actor attribution is unverified. Missing branch and revision remain null, and the snapshot digest covers only the permitted copied view with its profile/session namespace, IDs, roles and times.

The [completed-turn attribution patch](../patches/hermes-168a923-copied-turn-attribution.patch) applies to clean Hermes `168a923023a7018be3dbf66530531dd20b1834b9`. It includes the HU08 history export contract for that revision and records native creation provenance when the local Gateway creates a chat or commits a reset. It adds `COPIED_TURN_ATTRIBUTION_VERSION = 1` and the optional `source_turn` callback keyword. It forwards the persisted UID only when Hermes can identify the exact row created for that turn in the existing filtered handoff. The owner flag requires an authenticated canonical local direct viewer admission from the profile owner. Explicit sender labels, bot turns, messaging participants and automation provide no profile-owner authority. The adapter preserves any available author label for that row as provenance.

The [live-admission patch](../patches/hermes-v023-live-memory-attribution.patch) supports Hermes v0.23.4 at `8fc0374447313e276f6b9a2764bfc750190c966a` and v0.23.5 at `a428f5344f777ccafe389c79d5b09384abef1437`. It exposes `COPIED_TURN_ATTRIBUTION_VERSION = 2`. Hermes reads its existing creation or reset receipt for the canonical local conversation and ties the completed user row to its admitted message ID. The callback conveys the session and start time, the exact saved user message UID, and the verified owner flag. When the dispatcher supplies a sender label, Hermes checks it against the authenticated local owner before setting the flag. The provider applies its persisted enrollment cutoff to the callback. Each older source row retains the attribution it had when admitted. [Ordinary-chat verification](verification.md#automatic-personal-memory-publication)

**Explicit saves on stock Hermes.** `pre_llm_call` exposes the turn ID and the user row's admission ID. The plugin checks Hermes' native viewer, owner admission and session metadata. `tool_execution` identifies the call in that turn. The provider persists the opaque request and call IDs before replying `pending_source`. `sync_turn` must contain both the exact saved user message and the persisted tool receipt in Hermes' redacted callback. The plugin uses the admission ID, so identical prompts remain distinct. This path covers explicit saves. [Turn hook](https://github.com/NousResearch/hermes-agent/blob/v0.23.4/agent/turn_context.py#L912-L938) · [Tool middleware](https://github.com/NousResearch/hermes-agent/blob/v0.23.4/hermes_cli/middleware.py#L144-L153) · [Verification](verification.md#explicit-memory-tool)

When stock Hermes lacks a committed removal journal, Reliquary records row IDs, logical UIDs and timestamps from eligible callbacks so resumed turns can reuse those fields. It keeps the copied view's metadata with the outbox job and compares the recorded rewind count with current canonical session metadata. Hermes' read-only persistence interface proves the visibility of each known row and identifies active compaction replacements. A proven suffix goes through the existing source rewind operation. An ambiguous cut blocks disclosure until Hermes can prove it. Message bodies still come only from the filtered provider callback. [Stock source adapter](../src/reliquary_hermes/stock_retention.py)

A queued callback is an input to the import workflow. The durable checkpoint is the accepted product import receipt.

## Archive and delete observer

Hermes exposes `on_session_delete` as a generic plugin observer. A standalone provider can register it alongside `register_memory_provider` through the provider collector's `register_hook` support in `plugins/memory/__init__.py`. The host emits committed deliberate archive and hard delete through the same observer with `reason="archive"` or `reason="delete"`. The payload includes `session_id`, `reason`, the store's profile, optional `deleted_ids` for a lineage or bulk operation and optional `sessions_dir`. It carries no transcript content.

`hermes_state_sessions.py::set_session_archived` and the canonical runtime sidebar mutation emit after archive commits. Gateway single-session DELETE calls the profile store's `delete_session`. Dashboard DELETE goes through the owner or offline runtime mutation. Both paths reach the same post-commit `emit_session_deleted` as bulk delete and retention. It binds observer dispatch to the affected store's profile. The local probe exercises deliberate archive, lineage archive and bulk delete through the real collector and hook dispatch. It reads every affected synthetic session on a separate read-only connection inside the observer to prove post-commit delivery and checks the dispatched profile and home. The cold-discovery probe exercises the ordinary entry point when no provider has initialized. The upstream canonical runtime regression passed against v0.23.0. It verifies the committed delete and archive paths, bulk affected IDs, sweeps and repeated archive. The Gateway HTTP handler was checked in source.

HU08 uses Hermes's read-only `SessionDB.get_session` for exact profile, creation, lineage and terminal metadata. The HU08 Hermes contract exposes `HISTORY_EXPORT_VERSION = 1` and native original-creation and root fields. Portable and move imports cannot write native creation proof. A resume preserves existing proof, including its absence on restored and legacy rows. Reliquary accepts this creation proof on Hermes versions that use the history-export path. The [local HU08 patch](../patches/hermes-104a7c4-hu08-history-export.patch) applies to the installed Hermes base `104a7c4158e98719750e32347cd4101a7b35bc8d`.

`SessionDB.export_history` verifies ownership, reads the current supported transcript, applies the installed whole-transcript provider scrubber and projects the durable message UID, timestamp, role and content. It omits display-only withheld prompts and other sidecars from the result. It refuses unsupported lineage, missing identity, and histories beyond the verified bound. The public text redactor alone lacks the provider's learned-secret behavior across rows.

The committed removal authority is audited at Hermes `4f1bf621049ebbf811ed4a3b1cc444c910db5d0f`.
Its profile-local `SessionDB.committed_transcript_removals` journal records explicit delete and rewind
in the transcript transaction. A rewind names the stored logical message UIDs and surviving anchor.
The `on_transcript_removal` hook wakes the observer after commit. The adapter also replays the
journal on restart and before copying, so a missed callback cannot lose a committed removal.
Archive and restore retain the copied knowledge. On the older host, the adapter accepts only
an explicit `reason="delete"` from the legacy post-commit hook.

## Plugin discovery and actual commands

`plugins/AGENTS.md` requires standalone memory providers; no new in-tree backend or Reliquary-specific core branches. `plugins/memory/__init__.py` supports memory-provider directory discovery and `hermes_agent.memory_providers` entry points with `register_memory_provider` capture. The collector adds an optional `hold_stream` argument to `register_hook`. The existing observer registration is compatible.

The real guide is `website/docs/developer-guide/memory-provider-plugin.md`. The older nested path mentioned by a routing guide is absent at this SHA. `website/docs/developer-guide/plugins/index.md` documents:

```text
hermes plugins doctor . --ci
hermes plugins validate /path/to/your-plugin --install-deps
```

These commands apply at HP06 against the packaged plugin in an isolated profile. HP01-R1 verifies local registration and setup through source and process tests.

The Hermes suite runner is `scripts/run_tests.sh`. Relevant suites include `tests/agent/test_memory_provider.py`, `test_memory_session_switch.py`, `test_memory_sync_redaction.py`, `tests/plugins/memory/test_discovery_sources.py`, `test_provider_threads_inherit_profile.py` and `tests/hermes_state/test_session_delete_hook.py`. The standalone tests use the pinned Hermes checkout and its local runtime dependencies for source probes, provider registration and setup. Their child profiles and synthetic databases live under the plugin test temp directory. See [verification.md](verification.md) for the standalone command.

## Pinned web-dashboard loader, SDK and auth

The web dashboard contract is distinct from native desktop `@hermes/plugin-sdk`. At this SHA, `web/src/plugins/registry.ts::SDK_CONTRACT_VERSION` is `1.1.0`; its runtime global is `window.__HERMES_PLUGIN_SDK__`. `sdk.d.ts` is the public typed surface. The host exposes its own React/hooks/components, `fetchJSON` and `authedFetch`; a bundle must use the host React instance rather than loading another one. `window.__HERMES_PLUGINS__.register` registers the tab; `PluginPage.tsx` waits for registration and reports load/no-register failures.

The canonical guide `website/docs/user-guide/features/extending-the-dashboard.md` defines `dashboard/manifest.json` with name/label/tab, prebuilt `entry`, optional CSS and optional `api=plugin_api.py`. Backend routes export a FastAPI router under `/api/plugins/<name>/`; no bundle/manifest/backend is shipped by HP01.

`hermes_cli/web_server_dashboard.py::_mount_one_plugin_api` applies enabled/disabled source trust gates and refuses project plugin backend auto-import. User backends must be enabled; the path remains within the plugin dashboard directory. The launch profile uses its configured in-process or hosted mode. An admitted request for a secondary profile's user plugin forwards to that profile's own plugin host, even if the plugin prefers in-process loading. The in-process dependency `_plugin_route_secret_scope` binds the effective profile and secrets. `web_server.py` applies dashboard authentication before plugin routes and rechecks disabled plugins at request time. The SDK handles the host's session-token and cookie modes. The manifest, router prefix, SDK version and globals are compatible with the prior audit. Stable tightens the local CORS policy and checks the core Host and Origin boundary before admitting plugin WebSockets.

These existing host gates provide the HU03 v1 dashboard authentication boundary. Reliquary owner authorization is derived server-side from the **verified Hermes profile scope plus that profile's existing configured Reliquary topology**; no separate dashboard owner-grant store or user-account system is required for the local v1 plugin. The active PHY stable ID is the UI/Reliquary user principal; the Hermes profile is routing scope only. The backend keeps the private service credential server-side and derives capabilities from owner kind plus actually implemented operations. A `?profile=` route selection, browser owner ID or browser principal cannot widen this set. Mutations still require authenticated same-origin/sensitive-route admission plus generation/cut/CAS checks. See [HU03 dashboard authorization](hu03-dashboard-authorization-2026-11-08.md). HU01-R1 verified the fixture bundle in the stable dashboard; HU03 uses the stable plugin route guard and request-scoped Hermes home for owner discovery, live reads and named Root writes. [HU01-R1 dashboard acceptance](verification.md#hu01-r1-dashboard-host-acceptance)

## Product boundary audit

The accepted G4 product exposes opaque owner handles, trusted host admission, management/maintenance and selected queue/host types. HP02 must expose narrow existing workflows through public Root/Gateway/Application operations. The temporary `HACK` receipt bridge belongs inside the Rust host at the selected-Memory result-return boundary. The standalone Python provider transport carries retrieval and source operations. The Rust host depends on public `reliquary-memory` for domain work.

## Stock Ego request hook

Hermes v0.23.0 calls `ContextEngine.select_context` after assembling the system prompt, transcript and prefill. The Reliquary directory plugin registers its engine through the general plugin API on opted-in profiles. The memory collector still recognizes the same standalone MemoryProvider entry point. The engine inherits the stock compressor and changes its request copy only. It reuses Hermes' SOUL loader for the exact prefix and preserves the existing prompt suffix. It uses a conservative UTF-8 byte counter, output reservation and tool allowance because the stock selection hook receives messages and the context window.

The audited stock releases call `MemoryProvider.on_profile_created` after publishing the profile directory and `on_profile_renamed` after moving it. The persistent-agent provider uses these hooks for registration and path relocation. The hook runs with the target profile's secret scope. The native owner registry checks both the registered profile identity and its current home before admitting a persistent-agent mount.


## Related docs

- [Documentation policy and ownership](documentation-policy.md)
- [Local service and setup](local-service.md)
- [Contract documentation index](INDEX.md)
- [Repository status and usage](../README.md)

## Notes

The Reliquary integration maintainers own this fixture contract. Reaudit the pinned source and update the matching tests before changing an authority or compatibility guarantee. Future production behavior must be labeled separately from deterministic fixture evidence.
