# Vendored `quinn-proto` 0.11.13

This vendored copy pins `quinn-proto` 0.11.13 (required by the transitive `lore-transport` dependency) with two upstream security fixes backported:

- Transport-parameter parser fix: https://github.com/quinn-rs/quinn/pull/2559
- Stream reassembly memory-bound fix (`GHSA-4w2j-m93h-cj5j`): https://github.com/quinn-rs/quinn/commit/fed0321a9a672819662caab37f5662f1ad91308e

## Important notice for downstream Rust consumers

Cargo ignores `[patch.crates-io]` entries inside non-root dependency manifests. Any external workspace depending on `reliquary-memory` MUST add the matching `[patch.crates-io]` override in its own root `Cargo.toml` until the upstream `lore` dependency is updated past `quinn-proto 0.11.13`:

```toml
[patch.crates-io]
quinn-proto = { path = "<path-to-reliquary>/vendor/quinn-proto" }
```

## Removal criterion

Delete this directory and its `[patch.crates-io]` entries once `lore` upgrades to a `quinn-proto` release that includes both upstream fixes.
