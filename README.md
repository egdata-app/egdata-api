# egdata API

Rust REST API and GraphQL server for Epic Games Store data used by egdata.app.

## Development

Install workspace tooling dependencies (used by OpenAPI, changelog, docs, and dashboard):

```sh
pnpm install
```

Run the Rust API locally (reusing an existing `.env` file):

```powershell
node rust/scripts/dev.mjs --env-file ".env" --port 4001
```

See [`rust/README.md`](rust/README.md) for the full local runtime guide, required environment variables, and gateway headers.

Start Redis when working with routes that depend on cache:

```sh
sudo service redis-server start
```

Response caches can use a separate Redis on the API's private network (`CACHE_REDIS_HOST`, `CACHE_REDIS_PORT`, `CACHE_REDIS_PASSWORD`, optional `CACHE_REDIS_USER`/`CACHE_REDIS_TLS`). Without `CACHE_REDIS_HOST`, response caching continues to use `REDISHOST` / `REDISPORT` / `REDISPASSWORD`.

Offer, item, and achievement regeneration routes submit signed jobs to the Temporal job API (`JOB_API_BASE_URL`, `JOB_API_KEY_ID`, `JOB_API_SECRET`).

Natural-language offer search uses Cloudflare Workers AI / Vectorize (`CLOUDFLARE_ACCOUNT_ID`, `CLOUDFLARE_API_TOKEN`, optional `VECTORIZE_INDEX_NAME`).

Search backend routing and Scry shadow testing are controlled by `SEARCH_BACKEND` (`opensearch` | `scry` | `shadow`), `SCRY_URL`, `SCRY_PRIMARY_TIMEOUT_MS`, `SCRY_SHADOW_SAMPLE_RATE`, and `SCRY_SHADOW_TIMEOUT_MS`.

## Versioned v1 API

`/v1` is the versioned read-only REST contract served at `https://devs.egdata.app/proxy/v1` and `https://api.egdata.app`. It requires API keys and exact per-key quotas at the Cloudflare Worker, uses `{ data, meta }` responses, signed forward cursors, and RFC 9457 Problem Details.

Maintainer checks:

```bash
pnpm openapi:generate   # regenerates legacy + v1 OpenAPI and the Worker route table
pnpm openapi:check      # rejects undocumented v1 handlers and unexplained public coverage gaps
pnpm docs:check
pnpm changelog:generate
pnpm release:check --base origin/main
```

Origin operators must apply `pnpm v1:indexes` and `pnpm v1:search-mappings` before enabling affected v1 search endpoints. Cursor signing uses `V1_CURSOR_SECRET`; Worker provenance uses `V1_WORKER_TOKEN`/`ORIGIN_AUTH_TOKEN`.

## OpenAPI And Docs

The Rust workspace (`rust/crates/egdata-openapi` + `rust/crates/egdata-api`) generates the committed OpenAPI contracts in `openapi/`.

```sh
pnpm openapi:generate
pnpm openapi:check
pnpm docs:dev
pnpm docs:build
pnpm docs:check
```

The Fumadocs app lives in `apps/docs` and the developer dashboard lives in `dashboard/`.

## Testing

From `rust/`:

```sh
cargo test --workspace
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
```

From the repository root:

```sh
# Release-policy and changelog unit tests
pnpm test

# Dashboard tests and build
pnpm dashboard:test
pnpm dashboard:build

# Public production smoke checks, no credentials required
pnpm test:live
```

## Release Notes

Public API behavior changes need validated records in `changes/records/`, with every affected stable operation ID (or shared `defaults` across multi-endpoint records), concrete before/after behavior, client actions, and verification. Use `pnpm changelog:new`, `pnpm changelog:generate`, and `pnpm changelog:check --base origin/main`. API/gateway/shared code also needs an impact assessment (`pnpm changelog:assess --base origin/main`), including explicit no-impact reasons. Documentation-only and unrelated maintenance need no public entries. See [release policy](docs/release-policy.md).
