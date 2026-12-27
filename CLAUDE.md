# CLAUDE.md

This file provides guidance to AI coding agents when working with code in this repository.

## Project Overview

egdata-api is a **Rust** REST API and GraphQL server for Epic Games Store data, serving https://egdata.app. The legacy TypeScript/Node API has been removed; the root `package.json` exists strictly as the pnpm workspace root for `apps/docs`, `dashboard`, and release/OpenAPI tooling scripts.

## Development Commands

### Rust (from `rust/`)
```bash
cargo test --workspace
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo run -p egdata-api --bin generate-openapi -- --check --require-handlers
```

Run locally from the repository root:
```powershell
node rust/scripts/dev.mjs --env-file ".env" --port 4001
```

### Workspace Tooling (from repo root)
```bash
pnpm install
pnpm test
pnpm openapi:generate
pnpm openapi:check
pnpm docs:build
pnpm docs:check
pnpm dashboard:test
pnpm dashboard:build
pnpm changelog:generate
pnpm changelog:assess --base origin/main
pnpm release:check --base origin/main
```

## Architecture

- `rust/crates/egdata-core` — Domain logic (catalog, builds, pricing, abuse, `/v1` query/pagination/serialization)
- `rust/crates/egdata-infra` — Service adapters (MongoDB, Redis, OpenSearch/MeiliSearch, Postgres Better Auth sessions, Epic client, notifications, Job API, Takumi OG rendering with embedded fonts under `assets/fonts/`)
- `rust/crates/egdata-graphql` — `async-graphql` schema (`src/schema.graphql`), resolvers, persisted queries, validation
- `rust/crates/egdata-api-state` — `AppState`, `ApiConfig`, SSR telemetry buffering
- `rust/crates/egdata-http-core` — Shared middleware stack, `/v1` request context, CORS, ETag, compression
- `rust/crates/egdata-openapi` — OpenAPI document builders and contract diffing
- `rust/crates/egdata-routes-v1` — `/v1` handlers and route inventory
- `rust/crates/egdata-routes-legacy` — Active unversioned handlers (`/health`, `/robots.txt`, sitemaps, OG images, `/auth/*`, `/push/*`)
- `rust/crates/egdata-api` — Binary, runtime wiring, GraphQL HTTP bridge, tooling CLI
- `dashboard/` — Cloudflare Worker API gateway, D1 database, React developer portal (`devs.egdata.app`)
- `apps/docs/` — Fumadocs public documentation site
- `changes/` — Release-policy records, endpoint registry, assessments, generated histories
- `openapi/` — Published OpenAPI contracts and declarative sources
