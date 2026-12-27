# AGENTS.md

This file provides guidance to AI coding agents working in this repository.

## Project Overview

egdata-api serves Epic Games Store data (offers, items, prices, profiles, free games, search) for https://egdata.app. The API is implemented in **Rust (`rust/`)**; the legacy TypeScript/Node API has been removed.

- **Rust (`rust/`)** — Cargo workspace serving the `/v1` API, active legacy routes (`/health`, `/robots.txt`, sitemaps, OG cards, `/auth/*`, `/push/*`), and `/graphql`.
- **Root `package.json`** — pnpm workspace root for `apps/docs`, `dashboard`, and OpenAPI / changelog / release-policy scripts.

## Repository Layout

| Path | Contents |
| --- | --- |
| `rust/` | **API implementation.** Cargo workspace, pinned toolchain (`rust/rust-toolchain.toml`), static regression fixtures (`rust/crates/egdata-api/tests/fixtures/`, `rust/oracles/*.{json,pem}`) |
| `apps/docs/` | Public docs site (Fumadocs); generated from the OpenAPI contract |
| `dashboard/` | Cloudflare Worker API gateway, D1 database, React developer portal (`devs.egdata.app`) |
| `openapi/` | Published OpenAPI contracts; declarative sources in `openapi/source/` |
| `changes/` | Release-policy records, assessments, endpoint registry (append-only) |
| `docs/` | Internal policy and rollout documentation (`docs/release-policy.md` is the source of truth) |
| `scripts/` | Changelog, OpenAPI, release-check, and publication tooling (run via tsx) |
| `tests/` | Vitest suites for release-policy tooling (`endpoint-changes.test.ts`) and live smoke checks (`live-smoke.test.ts`) |

## Development Commands

### Rust (from `rust/` so the pinned toolchain is selected)

Run the local Rust origin from the repository root:

```powershell
node rust/scripts/dev.mjs --env-file ".env" --port 4001
```

Cargo commands:

```powershell
cargo test --workspace
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo run -p egdata-api --bin generate-openapi -- --check --require-handlers
```

Ops commands (from the root): `pnpm v1:indexes`, `pnpm v1:search-mappings`, `pnpm anti-abuse:ops` (invoke `rust/scripts/ops.mjs`). `pnpm v1:indexes` is a slow administrative provisioning step that must not run in the HTTP startup path.

### Workspace Tooling (from the root)

```bash
pnpm test
pnpm openapi:generate
pnpm openapi:check
pnpm docs:build
pnpm docs:check
pnpm readme:check
pnpm release:check --base origin/main
pnpm dashboard:test
pnpm dashboard:typecheck
pnpm dashboard:build
```

## CI and Quality Gates

The `Test` workflow (`.github/workflows/test.yml`) runs parallel jobs:
- **rust**: Clippy with warnings denied, `cargo llvm-cov nextest` against disposable services (MongoDB, Redis, Postgres, OpenSearch) with **minimum 98% lines and 98% regions**, and exports `tooling-manifest.json`.
- **docs**: `pnpm docs:build` (`vite build && tsc --noEmit`).
- **dashboard**: `pnpm dashboard:test && pnpm dashboard:build`.
- **contracts-and-policy**: consumes `tooling-manifest.json` via `EGDATA_RUST_TOOLING_MANIFEST` (no duplicate Rust compile) and runs `pnpm test`, `pnpm openapi:check`, `pnpm readme:check`, `pnpm release:check`.
- **lint-typecheck-build**: aggregator gate job preserving the required GitHub branch ruleset check name.

## Release Policy

Every public behavior change needs a validated, dated JSON record in `changes/records/` enumerating all affected stable operation IDs (multi-endpoint records may use top-level `defaults` to avoid repeating identical `type`/`compatibility`/`before`/`after`/`clientAction`); GraphQL entries enumerate affected `Type.field` names. Merged records and endpoint identities are immutable; corrections append a new record with `corrects`. There is no bypass label.

Workflow (`docs/release-policy.md`):
1. `pnpm changelog:new <unique-id> [--scope v1|legacy|all | v1:<operationId> ...]`
2. Describe concrete before/after behavior, compatibility, client action, and test/contract references.
3. Structural endpoint changes must update `apps/docs/` and OpenAPI in `openapi/` / `rust/crates/egdata-openapi/`.
4. Run `pnpm changelog:assess --base <base-ref>` (preserves existing non-TODO reasons on refresh).
5. Before handoff: `pnpm openapi:generate && pnpm changelog:generate && pnpm docs:check && pnpm release:check --base <base-ref>`.

## Rust Workspace

| Crate | Responsibility |
| --- | --- |
| `egdata-core` | Domain logic: catalog, builds, pricing, abuse, and `/v1` query/pagination/cursor/serialization helpers |
| `egdata-infra` | Service adapters: MongoDB, Redis, OpenSearch/MeiliSearch, Postgres (Better Auth sessions), Epic client, notifications, job API, Takumi OG rendering (`assets/fonts/`) |
| `egdata-graphql` | `async-graphql` schema (`src/schema.graphql`), resolvers, persisted queries, validation |
| `egdata-api-state` | `AppState`, `ApiConfig`, SSR telemetry buffering |
| `egdata-http-core` | Middleware stack, `/v1` request context, and handler helpers shared by both surfaces |
| `egdata-openapi` | OpenAPI document builders and contract diffing (no routes) |
| `egdata-routes-v1` | `/v1` handlers and route inventory |
| `egdata-routes-legacy` | Active unversioned (`/health`, `/robots.txt`, sitemaps, OG, `/auth/*`, `/push/*`) handlers |
| `egdata-api` | Binary, runtime wiring, GraphQL HTTP bridge, tooling CLI |
| `egdata-api-test-support`, `egdata-api-oracle` | Test-only doubles and fixture-oracle replay |

**Layering rule**: `egdata-routes-v1` and `egdata-routes-legacy` must not depend on each other — shared helpers go in `egdata-http-core`.

Workspace lints deny all warnings (`[workspace.lints]` in `rust/Cargo.toml`). Keep production code free of `.unwrap()`/`.expect()` panic paths.
