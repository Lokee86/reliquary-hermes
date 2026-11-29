# Reliquary Hermes maintainer map

## Purpose

Catalog packaging is owned by the integration maintainers: root `plugin.yaml`, `__init__.py`, and `dashboard_api.py` unify provider and UI discovery; `inference_worker.py` and `host/src/hosted_inference.rs` own Hermes-backed inference; native source provenance and the public build workflow own reproducibility. Current installation and risk disclosures live in [README](../README.md).

Route integration changes to the owning contract, implementation boundary and verification suite.

## Overview

| Change area | Canonical documentation | Implementation and verification |
| --- | --- | --- |
| Hermes setup, pinned hooks and profile isolation | [Host audit](host-audit.md) and [local service](local-service.md) | `setup.py`, `projects.py`, `setup_paths.py`, `setup_dialog.py`, `setup_dialog_locality.py`, `provider.py`, `settings.py`, `capture_policy.py`, standalone registration and pinned provider tests |
| Native host selection and bundle cleanup | [Local service](local-service.md) and [verification](verification.md) | `native_host.py`, the authenticated startup in `client.py`, and the native CI matrix |
| Owner creation, live assignments and retained session bindings | [Local service](local-service.md), [protocol](protocol.md) | `setup.py`, `setup_wire.py`, `registry.rs` and `service.rs`. Native registry and signed Setup probes verify the same live service and restart recovery. |
| Authenticated transport and response correlation | [Protocol](protocol.md) | `client.py`, Rust service protocol and HTTP modules, local transport and process tests |
| Hermes-owned inference, identity and worker lifecycle | [Protocol](protocol.md) and [local service](local-service.md) | `inference_worker.py`, native inference broker, hosted Root construction, worker and isolated model/process tests |
| Owner grants, leases and durable routing | [Local service](local-service.md) | Rust registry and registry storage, Root-backed process and registry tests |
| Persistent-agent registration, profile movement and project retrieval | [Local service](local-service.md#persistent-agent-profiles), [protocol](protocol.md#context-retrieval) | `profile_lifecycle.py`, native registry and signed recall, and [stock profile and request probes](../tests/test_ego_context.py) |
| Manual Hermes history and selected source delivery | [Host audit](host-audit.md) and [protocol](protocol.md) | `history.py`, `manual_delivery.py`, `outbox.py`, shared Sources UI and installed HU08 proof |
| Copied source and exact Memory and Observation return | [Protocol](protocol.md) | Source and authority DTOs, `retrieval.rs`, `retrieval_hack.rs`, `source_ingest/retrieval.rs`, provider recall and signed source proofs |
| Context package delivery and same-turn exact tools | [Local service](local-service.md#memory-context-retrieval), [protocol](protocol.md#context-retrieval) | Python request middleware, native Context status store, and [stock turn capture](../tests/test_memory_context.py) |
| Automatic copied-source attribution and PHY publication | [Host audit](host-audit.md#source-identity-and-copy-limitations), [protocol](protocol.md#hp04-private-source-adapter), [local service](local-service.md#automatic-capture-and-phy-processing) | Hermes capability patches, `capture_policy.py`, `source_capture.py`, the signed outbox, registry worker grants and native source ingest and recall. The signed and ordinary-chat cases run in `test_automatic_phy_memory.py`. |
| Explicit Memory retention on stock Hermes | [Local service](local-service.md#explicit-memory-requests), [host audit](host-audit.md#source-identity-and-copy-limitations) | `stock_retention.py`, `provider.py`, and the source outbox. The ordinary stock chat case verifies saved receipts and rewind in `test_automatic_phy_memory.py`. |
| Ego on opted-in Hermes profiles | [Local service](local-service.md#ego-on-an-opted-in-profile), [host audit](host-audit.md#stock-ego-request-hook), [protocol](protocol.md#ego-request-assembly-and-controls) | `ego_context.py`, `ego_tools.py`, native Ego IPC and tokenizer bridge, Inspector section and stock outgoing request fixture |
| Dashboard DTOs and mutation expectations | [Dashboard contract](ui-contract.md) | `ui_schema.py`, `ui_contract.py`, schema export and contract tests |
| Acceptance, scope and later gates | [Verification](verification.md) | Pinned Python suite, locked offline Cargo tests and real local process witnesses |

The checker maps implementation paths to their documentation owners in `docs-standard.json`. Product-domain changes belong to the sibling Reliquary repository and enter this plugin through public Root. The implementation plan remains in the archived canonical planning tree linked by the README.

## Related docs

- [Documentation policy](documentation-policy.md)
- [Documentation index](INDEX.md)
- [Repository entry point](../README.md)

## Notes

The Reliquary integration maintainers own the service and provider. Hermes and Reliquary retain ownership of their respective source and product contracts.
