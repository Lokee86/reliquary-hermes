# Reliquary integration roadmap

## Host shutdown and queue recovery

The native host exits gracefully after the last clean integration-runtime detach when no crash-reconciliation fence is outstanding. An active runtime lease or an outstanding recovery fence keeps the host available. Durable pending work resumes on the next authorized startup and owner reopen. [Runtime lease and recovery](local-service.md#lifecycle-and-recovery) · [HP04 recovery contract](hp04-crash-reconnect-lifecycle-2026-11-08.md#implementation-decisions)

## REL homogeneity

Core creation uses the neutral 2.1 header value. Hermes accepts any verified REL 2.1 as General or dedicated project memory and keeps the original owner identity and stored scope. Explicit configuration and trusted attribution supply the role and routing. The [local service guide](local-service.md#configuration-and-setup) describes setup and matching the Python and native revisions.

The [vendored Core revision](../vendor/reliquary/SOURCE-PROVENANCE.md) includes the durable REL dependency port. Those declarations belong to the owner files. Hermes project assignments belong to the profile configuration.

## Live owner switching

Setup can switch General and dedicated project RELs and the active PHY on a running service. Accepted sessions and queued imports keep their original owner bindings. See the [live switching design](hermes-live-owner-switching-spec-2026-11-18.md) and [verification](verification.md#live-owner-switching).

## Dashboard rebuild

The current dashboard uses the shared React interface and Warlock graph renderer in Web and Desktop. The rebuild retains the provider, Setup and Sources contracts. Graph-capable hosts use authenticated binary transport. See the [dashboard rebuild design](warlock-ui-hard-cut-rebuild-spec-2026-11-10.md) and [verification guide](verification.md).

## Purpose

Record the service lifecycle decision and the status of owner setup and the dashboard rebuild.

## Overview

Restart and owner reopen recover durable queued work. The local service and verification guides describe owner setup and the dashboard capabilities.

## Related docs

- [Local service guide](local-service.md)
- [Verification guide](verification.md)
- [Maintainer map](maintainer-map.md)

## Notes

See the local service and verification guides for the current owner setup contract and accepted checks.
