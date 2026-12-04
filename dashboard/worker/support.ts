import type { DashboardEnv } from "./types.js";

export const SUPPORT_DISCORD_PATH = "/_dashboard/api/support/discord";

const DISCORD_INVITE_HOSTS = new Set([
  "discord.com",
  "www.discord.com",
  "discordapp.com",
  "www.discordapp.com",
]);

export function resolveSupportDiscordUrl(
  env: Pick<DashboardEnv, "SUPPORT_DISCORD_URL">,
): string | null {
  const raw = env.SUPPORT_DISCORD_URL?.trim();
  if (!raw) return null;

  let parsed: URL;
  try {
    parsed = new URL(raw);
  } catch {
    return null;
  }

  if (parsed.protocol !== "https:") return null;
  if (parsed.username || parsed.password) return null;
  if (parsed.search || parsed.hash) return null;

  const host = parsed.hostname.toLowerCase();
  if (host === "discord.gg") {
    return /^\/[A-Za-z0-9-]+$/.test(parsed.pathname) ? parsed.toString() : null;
  }

  if (DISCORD_INVITE_HOSTS.has(host)) {
    return /^\/invite\/[A-Za-z0-9-]+$/.test(parsed.pathname)
      ? parsed.toString()
      : null;
  }

  return null;
}

export function isSupportDiscordConfigured(
  env: Pick<DashboardEnv, "SUPPORT_DISCORD_URL">,
): boolean {
  return resolveSupportDiscordUrl(env) !== null;
}
