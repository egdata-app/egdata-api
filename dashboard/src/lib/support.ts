export const DISCORD_SUPPORT_PATH = "/_dashboard/api/support/discord";

export function getDiscordSupportHref(authenticated: boolean): string {
  if (authenticated) return DISCORD_SUPPORT_PATH;
  return `/_dashboard/api/auth/epic/login?redirect=${encodeURIComponent(DISCORD_SUPPORT_PATH)}`;
}
