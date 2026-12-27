import { useEffect, useState } from "react";
import type { MergedRecord } from "../components/EndpointHistory";
import { apiFetch } from "./api";

export type AlertMatch = {
  operation_id: string;
  key_id: string;
  first_used_at: number;
};

export type MatchedVia = "usage" | "watchlist" | "both";

export type AlertItem = MergedRecord & {
  sequence: number;
  read: boolean;
  matches: AlertMatch[];
  label: string;
  matchedVia?: MatchedVia;
};

export type Inbox = {
  alerts: AlertItem[];
  unread: number;
  cutoffToken: string;
  trackingStartedAt: string | null;
  trackingEnabled: boolean;
  trackingDegraded: boolean;
  nextBefore: number | null;
  label?: string;
};

export type InboxFilters = {
  unread?: string;
  endpoint?: string;
  type?: string;
  compatibility?: string;
  before?: string;
  keyId?: string;
};

export type AlertSummary = {
  unread: number;
  unreadBreaking: number;
  trackingDegraded: boolean;
};

export type ProjectOperationsResponse = {
  operations: string[];
  watched: string[];
};

export type AlertPreferences = {
  emailBreakingEnabled: boolean;
  emailDigestEnabled: boolean;
  webhookUrl: string | null;
  webhookSecretConfigured: boolean;
  webhookBreakingOnly: boolean;
  updatedAt: number | null;
};

export type UpdateAlertPreferencesInput = {
  emailBreakingEnabled: boolean;
  emailDigestEnabled: boolean;
  webhookUrl?: string | null;
  webhookSecret?: string | null;
  webhookBreakingOnly: boolean;
};

export type TestWebhookResponse = {
  ok: boolean;
  status?: number;
  error?: string;
};

export type WatchlistResponse = {
  operationIds: string[];
};

export type UpdateWatchlistResponse = {
  ok: true;
  operationIds: string[];
};

export type EndpointRegistryRow = {
  apiVersion: string;
  operationId: string;
  method: string;
  path: string;
  status: string;
};

export type ReferenceHistorySummary = {
  endpoints: EndpointRegistryRow[];
  counts: Record<string, number>;
  operationCounts: Record<string, number>;
  totalRecords: number;
  latestMergedAt: number | null;
  label: string;
};

export type ReferenceHistoryOperation = {
  endpoints: EndpointRegistryRow[];
  records: MergedRecord[];
  total: number;
  label: string;
};

export type ChangelogPageResponse = {
  records: MergedRecord[];
  total: number;
  page: number;
  limit: number;
  totalPages: number;
  label: string;
};

export type ChangelogFilters = {
  page?: number;
  limit?: number;
  breaking?: "true" | "false";
  type?: string;
  apiVersion?: "v1" | "legacy";
  q?: string;
  projectId?: string;
};

function toSearchParams(
  filters: Record<string, string | number | undefined>,
): string {
  const params = new URLSearchParams();
  for (const [key, value] of Object.entries(filters)) {
    if (value !== undefined && value !== "") {
      params.set(key, String(value));
    }
  }
  const qs = params.toString();
  return qs ? `?${qs}` : "";
}

export function getInbox(projectId: string, filters: InboxFilters = {}) {
  return apiFetch<Inbox>(
    `/alerts/${encodeURIComponent(projectId)}/inbox${toSearchParams(filters)}`,
  );
}

export function getAlertSummary(projectId: string) {
  return apiFetch<AlertSummary>(
    `/alerts/${encodeURIComponent(projectId)}/summary`,
  );
}

export function getProjectOperations(projectId: string) {
  return apiFetch<ProjectOperationsResponse>(
    `/alerts/${encodeURIComponent(projectId)}/operations`,
  );
}

export async function getAlertPreferences(
  projectId: string,
): Promise<AlertPreferences> {
  const res = await apiFetch<{ preferences: AlertPreferences }>(
    `/alerts/${encodeURIComponent(projectId)}/preferences`,
  );
  return res.preferences;
}

export async function updateAlertPreferences(
  projectId: string,
  payload: UpdateAlertPreferencesInput,
): Promise<AlertPreferences> {
  const res = await apiFetch<{ preferences: AlertPreferences }>(
    `/alerts/${encodeURIComponent(projectId)}/preferences`,
    {
      method: "PUT",
      body: JSON.stringify(payload),
    },
  );
  return res.preferences;
}

export function testAlertWebhook(projectId: string) {
  return apiFetch<TestWebhookResponse>(
    `/alerts/${encodeURIComponent(projectId)}/preferences/test-webhook`,
    { method: "POST" },
  );
}

export async function getWatchlist(
  projectId: string,
): Promise<WatchlistResponse> {
  const res = await apiFetch<{ watched: string[] }>(
    `/alerts/${encodeURIComponent(projectId)}/watchlist`,
  );
  return { operationIds: res.watched };
}

export async function watchEndpoint(
  projectId: string,
  operationId: string,
): Promise<UpdateWatchlistResponse> {
  const res = await apiFetch<{ ok: true; watched: string[] }>(
    `/alerts/${encodeURIComponent(projectId)}/watchlist/${encodeURIComponent(operationId)}`,
    { method: "PUT" },
  );
  return { ok: true, operationIds: res.watched };
}

export async function unwatchEndpoint(
  projectId: string,
  operationId: string,
): Promise<UpdateWatchlistResponse> {
  const res = await apiFetch<{ ok: true; watched: string[] }>(
    `/alerts/${encodeURIComponent(projectId)}/watchlist/${encodeURIComponent(operationId)}`,
    { method: "DELETE" },
  );
  return { ok: true, operationIds: res.watched };
}

async function referenceFetch<T>(
  url: string,
  signal?: AbortSignal,
): Promise<T> {
  const response = await fetch(url, { signal, cache: "no-store" });
  if (!response.ok) {
    throw new Error("Merged history is unavailable.");
  }
  return (await response.json()) as T;
}

export function getReferenceHistorySummary(signal?: AbortSignal) {
  return referenceFetch<ReferenceHistorySummary>(
    "/_dashboard/reference/history?summary=true",
    signal,
  );
}

export function getReferenceHistoryForOperation(
  operationId: string,
  signal?: AbortSignal,
) {
  return referenceFetch<ReferenceHistoryOperation>(
    `/_dashboard/reference/history${toSearchParams({ operationId })}`,
    signal,
  );
}

export function getChangelogPage(
  filters: ChangelogFilters = {},
  signal?: AbortSignal,
) {
  return referenceFetch<ChangelogPageResponse>(
    `/_dashboard/reference/history${toSearchParams({
      page: filters.page,
      limit: filters.limit,
      breaking: filters.breaking,
      type: filters.type,
      apiVersion: filters.apiVersion,
      q: filters.q,
      projectId: filters.projectId,
    })}`,
    signal,
  );
}

export function notifyAlertsChanged() {
  window.dispatchEvent(new Event("egdata:alerts-changed"));
}

export function useAlertSummary(projectId?: string): {
  unread: number | null;
  unreadBreaking: number;
  trackingDegraded: boolean;
  loading: boolean;
} {
  const [state, setState] = useState<{
    projectId?: string;
    unread: number | null;
    unreadBreaking: number;
    trackingDegraded: boolean;
    loading: boolean;
  }>({
    unread: null,
    unreadBreaking: 0,
    trackingDegraded: false,
    loading: Boolean(projectId),
  });

  useEffect(() => {
    let alive = true;
    const refresh = () => {
      if (!projectId) {
        if (alive) {
          setState({
            projectId: undefined,
            unread: null,
            unreadBreaking: 0,
            trackingDegraded: false,
            loading: false,
          });
        }
        return;
      }
      void getAlertSummary(projectId)
        .then((data) => {
          if (alive) {
            setState({
              projectId,
              unread: data.unread,
              unreadBreaking: data.unreadBreaking,
              trackingDegraded: data.trackingDegraded,
              loading: false,
            });
          }
        })
        .catch(() => {
          if (alive) {
            setState({
              projectId,
              unread: null,
              unreadBreaking: 0,
              trackingDegraded: false,
              loading: false,
            });
          }
        });
    };
    refresh();
    window.addEventListener("egdata:alerts-changed", refresh);
    window.addEventListener("focus", refresh);
    return () => {
      alive = false;
      window.removeEventListener("egdata:alerts-changed", refresh);
      window.removeEventListener("focus", refresh);
    };
  }, [projectId]);

  if (state.projectId !== projectId) {
    return {
      unread: null,
      unreadBreaking: 0,
      trackingDegraded: false,
      loading: Boolean(projectId),
    };
  }
  return {
    unread: state.unread,
    unreadBreaking: state.unreadBreaking,
    trackingDegraded: state.trackingDegraded,
    loading: state.loading,
  };
}

export function useUnreadAlerts(projectId?: string) {
  return useAlertSummary(projectId).unread;
}
