---
title: API explorer and endpoint alerts
description: Inspect deployed v1 operations, merged changelog entries, alerts, watchlists, email digests, and signed webhooks.
---

The [developer API Reference](/docs) provides search, resource grouping, permission
scopes, parameters, request bodies, response schemas, examples, and a history
panel. Detail URLs use stable operation IDs, for example `/docs/getOffer`.
Production client requests use `https://api.egdata.app/v1`.

The executable reference comes from the deployed v1 OpenAPI document. Histories
come from validated merged records and can be ahead of deployment. Each record
has a recorded date, concrete before/after behavior, compatibility, client action,
verification, and source links. Recorded dates are not deployment dates.
Added and removed endpoints keep history pages. An operation absent from the
deployed contract cannot be executed.

## Public changelog and feeds

Browse all merged API changes across `v1` and legacy operations on the
[API Changelog](/changelog). Filter by search query, compatibility (breaking or
compatible), change type, and API version. When signed in with a selected project,
records that match your project are highlighted.

Subscribe programmatically using the public feeds:

- **Atom / RSS**: `/_dashboard/reference/changelog.xml`
- **JSON Feed 1.1**: `/_dashboard/reference/changelog.json`

Every record displays its deployment verification status:

- **Live since `<UTC date>`**: deployment of the merge commit has been verified.
- **Merged — pending deployment**: the record is merged in source control, but
  deployment verification has not yet completed.

## Try it

Select your project in the dashboard and click **Start 10-minute session** to run
operations with a short-lived, project-scoped console session, or paste an existing
API key into the temporary key field. Stored hashes cannot recover an existing
secret. Credentials stay in page memory, clear on logout or project change, and
are excluded from copied examples. Scalar assets are hosted by egdata; neither
schemas nor credentials are sent to an external documentation service.

Explorer requests go through the dashboard's same-origin `https://devs.egdata.app/proxy/v1`
gateway and retain ordinary key validation, scopes, IP/origin/path restrictions,
and quotas. The console accepts only registered operations. It displays status,
headers, duration, JSON and Problem Details, XML/text, images, and downloadable
binary responses. Responses over 8 MiB are not previewed. Redirects are displayed
rather than followed with credentials.

## Problem Details

v1 errors use RFC 9457 `application/problem+json`, including `type`, `title`,
`status`, `detail`, stable `code`, and `requestId`. `instance` and field-level
`errors` may add context. See the [v1 error standard](/docs/versioned-api) and
[v1 Problem Details](/docs/v1-problems). Handle `code`, and include `requestId`
in support reports. Quota denials return `429` and `Retry-After`; uncertain quota
admission returns `503`.

## Project alerts

Sign in and select a project to open its [Alerts inbox](/alerts). A merged change
is relevant when either:

- A project key attempted a known v1 operation during the 30 UTC calendar dates
  ending on the merge date, at or before the merge timestamp (**Used**).
- You manually subscribed to the operation via the project watchlist
  (**Watched**).

Admitted requests that return errors count; authentication failures, permission
failures, quota denials, unknown paths, and preflights do not. Explorer requests
count too.

One alert groups every matching operation and key for a project and record.
Revoking a key after qualifying use does not erase relevance. Delayed usage can
produce a delayed alert against the original merge window. First calling an
operation after its change merged does not produce a retrospective alert based on
usage alone. Each alert badge shows whether it matched via **Used**, **Watched**,
or **Used & Watched**.

Filter by unread, **Breaking only**, endpoint operation ID (searchable picker),
API key, change type, or compatibility. Multi-endpoint records show matched
endpoints by default with a toggle to reveal all affected endpoints. Mark
individual alerts read or use mark-all-read with its server-issued cutoff so
newer alerts remain unread. Read state belongs to the signed-in user and project.

Usage buckets retain only internal key ID, project ID, operation ID, UTC date,
and first-use timestamp for 35 days. Persistent alerts and read state outlive
usage retention. The inbox shows when tracking began, whether it is enabled,
and known delivery failures. No earlier usage is inferred. Undated historical
notes never produce alerts.

## Notifications and watchlists

Open the **Notifications & Watchlist** tab inside [Alerts](/alerts) to
configure proactive delivery for a project:

- **Breaking change emails**: receive an instant email when a breaking change
  matches your project.
- **Weekly email digest**: receive a weekly summary of compatible and breaking
  changes affecting your project.
- **Signed webhooks**: register an `https://` endpoint and optional HMAC signing
  secret to receive JSON payloads whenever matching changes are published. Toggle
  **Breaking changes only** to filter webhook noise, and use **Test webhook** to
  verify delivery. Leaving the secret blank preserves any existing stored secret;
  clearing it removes signing.
- **Endpoint watchlist**: subscribe to specific operation IDs even before your
  project has called them, or remove watched operations at any time.

Repository and public documentation histories cover legacy and v1 operations.
The dashboard explorer covers v1 operations.
