import { readdirSync, readFileSync } from "node:fs";
import { describe, expect, it, vi } from "vitest";
import type { SessionResponse } from "../src/lib/api";
import {
  DISCORD_SUPPORT_PATH,
  getDiscordSupportHref,
} from "../src/lib/support";
import { sha256Hex, signHmacToken } from "../worker/crypto";
import worker from "../worker/index";
import {
  isSupportDiscordConfigured,
  resolveSupportDiscordUrl,
  SUPPORT_DISCORD_PATH,
} from "../worker/support";
import type { DashboardEnv } from "../worker/types";
import { sqliteD1 } from "./fixtures/sqlite";

const ORIGIN = "https://devs.egdata.app";
const SESSION_SECRET = "support-discord-test-secret-32-chars";
const FAKE_INVITE_URL = "https://discord.gg/exampleInvite123";

const context = {
  waitUntil: vi.fn(),
  passThroughOnException: vi.fn(),
} as unknown as ExecutionContext;

function createTestEnv(supportDiscordUrl?: string): DashboardEnv {
  const { db, sqlite } = sqliteD1();
  sqlite.exec("PRAGMA foreign_keys=ON");
  for (const file of readdirSync("migrations")
    .filter((x) => x.endsWith(".sql"))
    .sort()) {
    sqlite.exec(readFileSync(`migrations/${file}`, "utf8"));
  }
  sqlite.exec(
    "INSERT INTO users(epic_account_id,display_name) VALUES('owner','Owner'); INSERT INTO projects(id,owner_epic_id,name,slug) VALUES('project','owner','Project','project')",
  );

  return {
    DB: db,
    DASHBOARD_SESSION_SECRET: SESSION_SECRET,
    DASHBOARD_ORIGIN: ORIGIN,
    SUPPORT_DISCORD_URL: supportDiscordUrl,
  } as unknown as DashboardEnv;
}

async function createLegalActiveEnv(supportDiscordUrl?: string) {
  const env = createTestEnv(supportDiscordUrl);
  const termsHash = await sha256Hex("Test terms");
  const privacyHash = await sha256Hex("Test privacy");
  await env.DB.prepare(
    "INSERT INTO legal_documents VALUES('terms','1.0','edition-1',?,'Test terms',?)",
  )
    .bind(termsHash, Date.now())
    .run();
  await env.DB.prepare(
    "INSERT INTO legal_documents VALUES('privacy','1.0','',?,'Test privacy',?)",
  )
    .bind(privacyHash, Date.now())
    .run();
  await env.DB.prepare(
    "INSERT INTO legal_rollout VALUES(1,'revision-1','1.0','1.0')",
  ).run();
  return env;
}

async function sessionCookieHeader(epicAccountId = "owner"): Promise<string> {
  const now = Date.now();
  const token = await signHmacToken(
    {
      user: {
        epicAccountId,
        displayName: "Owner",
        avatarUrl: "",
        preferredLanguage: "en",
      },
      iat: now,
      exp: now + 60_000,
    },
    SESSION_SECRET,
  );
  return `egdata_dash_session=${encodeURIComponent(token)}`;
}

describe("resolveSupportDiscordUrl", () => {
  it("accepts valid HTTPS Discord invite URLs and trims whitespace", () => {
    expect(
      resolveSupportDiscordUrl({ SUPPORT_DISCORD_URL: FAKE_INVITE_URL }),
    ).toBe(FAKE_INVITE_URL);
    expect(
      resolveSupportDiscordUrl({
        SUPPORT_DISCORD_URL: `  ${FAKE_INVITE_URL}  `,
      }),
    ).toBe(FAKE_INVITE_URL);
    expect(
      resolveSupportDiscordUrl({
        SUPPORT_DISCORD_URL: "https://discord.com/invite/example-99",
      }),
    ).toBe("https://discord.com/invite/example-99");
    expect(
      resolveSupportDiscordUrl({
        SUPPORT_DISCORD_URL: "https://www.discordapp.com/invite/example99",
      }),
    ).toBe("https://www.discordapp.com/invite/example99");
    expect(
      isSupportDiscordConfigured({ SUPPORT_DISCORD_URL: FAKE_INVITE_URL }),
    ).toBe(true);
  });

  it.each([
    undefined,
    "",
    "   ",
    "not-a-url",
    "http://discord.gg/exampleInvite123",
    "https://evil.example/exampleInvite123",
    "https://discord.com/channels/123/456",
    "https://discord.gg/",
    "https://discord.gg/a/b",
    "https://user:pass@discord.gg/exampleInvite123",
    "https://discord.gg/exampleInvite123?from=bot",
    "https://discord.gg/exampleInvite123#frag",
  ])("rejects invalid Discord URL %s", (value) => {
    expect(
      resolveSupportDiscordUrl({ SUPPORT_DISCORD_URL: value }),
    ).toBeNull();
    expect(
      isSupportDiscordConfigured({ SUPPORT_DISCORD_URL: value }),
    ).toBe(false);
  });
});

describe("frontend support helper", () => {
  it("returns direct endpoint when authenticated and Epic login redirect when unauthenticated", () => {
    expect(DISCORD_SUPPORT_PATH).toBe(SUPPORT_DISCORD_PATH);
    expect(getDiscordSupportHref(true)).toBe("/_dashboard/api/support/discord");
    expect(getDiscordSupportHref(false)).toBe(
      "/_dashboard/api/auth/epic/login?redirect=%2F_dashboard%2Fapi%2Fsupport%2Fdiscord",
    );
  });
});

describe("session and Discord support redirect endpoint", () => {
  it("exposes only supportDiscordConfigured boolean in /_dashboard/api/auth/session and never leaks the URL", async () => {
    const envWithSecret = await createLegalActiveEnv(FAKE_INVITE_URL);
    const anonRes = await worker.fetch(
      new Request(`${ORIGIN}/_dashboard/api/auth/session`),
      envWithSecret,
      context,
    );
    expect(anonRes.status).toBe(200);
    const anonBody = await anonRes.text();
    expect(anonBody).not.toContain(FAKE_INVITE_URL);
    expect(anonBody).not.toContain("exampleInvite123");
    expect(JSON.parse(anonBody).supportDiscordConfigured).toBe(true);

    const authRes = await worker.fetch(
      new Request(`${ORIGIN}/_dashboard/api/auth/session`, {
        headers: { cookie: await sessionCookieHeader() },
      }),
      envWithSecret,
      context,
    );
    expect(authRes.status).toBe(200);
    const authBody = await authRes.text();
    expect(authBody).not.toContain(FAKE_INVITE_URL);
    expect(authBody).not.toContain("exampleInvite123");
    expect(JSON.parse(authBody).supportDiscordConfigured).toBe(true);

    const envWithoutSecret = await createLegalActiveEnv(undefined);
    const missingRes = await worker.fetch(
      new Request(`${ORIGIN}/_dashboard/api/auth/session`),
      envWithoutSecret,
      context,
    );
    expect(missingRes.status).toBe(200);
    expect(
      ((await missingRes.json()) as SessionResponse).supportDiscordConfigured,
    ).toBe(false);

    const envWithInvalidSecret = await createLegalActiveEnv(
      "https://evil.example/invite",
    );
    const invalidRes = await worker.fetch(
      new Request(`${ORIGIN}/_dashboard/api/auth/session`),
      envWithInvalidSecret,
      context,
    );
    expect(invalidRes.status).toBe(200);
    expect(
      ((await invalidRes.json()) as SessionResponse).supportDiscordConfigured,
    ).toBe(false);
  });

  it("blocks unauthenticated requests to /_dashboard/api/support/discord without leaking the invite", async () => {
    const env = await createLegalActiveEnv(FAKE_INVITE_URL);
    const res = await worker.fetch(
      new Request(`${ORIGIN}${SUPPORT_DISCORD_PATH}`),
      env,
      context,
    );
    expect(res.status).toBe(401);
    expect(res.headers.get("location")).toBeNull();
    expect(res.headers.get("cache-control")).toBe("no-store");
    expect(res.headers.get("x-robots-tag")).toBe("noindex, nofollow");
    const body = await res.text();
    expect(body).not.toContain(FAKE_INVITE_URL);
    expect(body).not.toContain("exampleInvite123");
  });

  it("redirects authenticated users (including onboarding-blocked users) with no-store, no-referrer, and noindex", async () => {
    const env = await createLegalActiveEnv(FAKE_INVITE_URL);
    const res = await worker.fetch(
      new Request(`${ORIGIN}${SUPPORT_DISCORD_PATH}`, {
        headers: { cookie: await sessionCookieHeader() },
      }),
      env,
      context,
    );
    expect(res.status).toBe(302);
    expect(res.headers.get("location")).toBe(FAKE_INVITE_URL);
    expect(res.headers.get("cache-control")).toBe("no-store");
    expect(res.headers.get("referrer-policy")).toBe("no-referrer");
    expect(res.headers.get("x-robots-tag")).toBe("noindex, nofollow");
  });

  it("returns 503 SUPPORT_UNAVAILABLE when secret is missing or invalid", async () => {
    const cookie = await sessionCookieHeader();

    const missingEnv = await createLegalActiveEnv(undefined);
    const missingRes = await worker.fetch(
      new Request(`${ORIGIN}${SUPPORT_DISCORD_PATH}`, {
        headers: { cookie },
      }),
      missingEnv,
      context,
    );
    expect(missingRes.status).toBe(503);
    expect(
      ((await missingRes.json()) as { error: { code: string } }).error.code,
    ).toBe("SUPPORT_UNAVAILABLE");
    expect(missingRes.headers.get("cache-control")).toBe("no-store");
    expect(missingRes.headers.get("x-robots-tag")).toBe("noindex, nofollow");

    const invalidEnv = await createLegalActiveEnv("http://discord.gg/bad");
    const invalidRes = await worker.fetch(
      new Request(`${ORIGIN}${SUPPORT_DISCORD_PATH}`, {
        headers: { cookie },
      }),
      invalidEnv,
      context,
    );
    expect(invalidRes.status).toBe(503);
    expect(
      ((await invalidRes.json()) as { error: { code: string } }).error.code,
    ).toBe("SUPPORT_UNAVAILABLE");
  });

  it("rejects requests from non-dashboard origins", async () => {
    const env = await createLegalActiveEnv(FAKE_INVITE_URL);
    const res = await worker.fetch(
      new Request(`https://other.example${SUPPORT_DISCORD_PATH}`, {
        headers: { cookie: await sessionCookieHeader() },
      }),
      env,
      context,
    );
    expect(res.status).toBe(403);
    expect(res.headers.get("location")).toBeNull();
  });
});
