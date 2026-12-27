import { createFileRoute, Link } from "@tanstack/react-router";
import {
  AlertTriangle,
  Bell,
  BookOpen,
  CheckCheck,
  Clock,
  Eye,
  Info,
  KeyRound,
  Mail,
  Plus,
  RotateCcw,
  Save,
  Search,
  Send,
  Trash2,
  Webhook,
} from "lucide-react";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { EndpointHistory } from "../components/EndpointHistory";
import { Button } from "../components/ui/Button";
import { Switch, Tag } from "../components/ui/Controls";
import { Input } from "../components/ui/Field";
import { Select, SelectItem } from "../components/ui/Select";
import { Tab, TabList, TabPanel, Tabs } from "../components/ui/TableAndTabs";
import { notify } from "../components/ui/Toast";
import {
  type AlertPreferences,
  getAlertPreferences,
  getInbox,
  getProjectOperations,
  getWatchlist,
  type Inbox,
  type MatchedVia,
  notifyAlertsChanged,
  testAlertWebhook,
  unwatchEndpoint,
  updateAlertPreferences,
  watchEndpoint,
} from "../lib/alerts";
import { apiFetch, type DashboardApiKey, dashboardClient } from "../lib/api";
import { useDashboardAuth } from "../lib/auth-context";

export const Route = createFileRoute("/alerts")({
  validateSearch: (search: Record<string, unknown>): { endpoint?: string } => ({
    endpoint: typeof search.endpoint === "string" ? search.endpoint : undefined,
  }),
  component: AlertsPage,
});

const CHANGE_TYPE_OPTIONS = [
  { id: "all", label: "All change types" },
  { id: "added", label: "Added" },
  { id: "changed", label: "Changed" },
  { id: "fixed", label: "Fixed" },
  { id: "deprecated", label: "Deprecated" },
  { id: "removed", label: "Removed" },
  { id: "security", label: "Security" },
];

const COMPATIBILITY_OPTIONS = [
  { id: "all", label: "All compatibility" },
  { id: "compatible", label: "Compatible" },
  { id: "breaking", label: "Breaking" },
];

function matchedViaBadge(via?: MatchedVia): {
  label: string;
  tone: "neutral" | "accent" | "success" | "warning" | "danger";
} {
  switch (via) {
    case "watchlist":
      return { label: "Watched", tone: "accent" };
    case "both":
      return { label: "Used & Watched", tone: "success" };
    default:
      return { label: "Used", tone: "neutral" };
  }
}

function AlertsPage() {
  const { selectedProject } = useDashboardAuth();
  const { endpoint } = Route.useSearch();
  return selectedProject ? (
    <ProjectInbox
      key={`${selectedProject.id}:${endpoint ?? ""}`}
      projectId={selectedProject.id}
      endpoint={endpoint}
    />
  ) : (
    <div className="bg-epic-surface border border-dashed border-epic-border rounded-xl py-12 px-4 text-center space-y-2">
      <Bell className="w-8 h-8 text-epic-text-muted mx-auto" />
      <p className="text-sm font-medium text-epic-text">
        Select a project to view its alerts.
      </p>
    </div>
  );
}

function ProjectInbox({
  projectId,
  endpoint,
}: {
  projectId: string;
  endpoint?: string;
}) {
  const [data, setData] = useState<Inbox | null>(null);
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);
  const [unread, setUnread] = useState(false);
  const [operation, setOperation] = useState(endpoint ?? "");
  const [operationPickerOpen, setOperationPickerOpen] = useState(false);
  const [type, setType] = useState("");
  const [compatibility, setCompatibility] = useState("");
  const [keyId, setKeyId] = useState("");
  const [keys, setKeys] = useState<DashboardApiKey[]>([]);
  const [knownOperations, setKnownOperations] = useState<string[]>([]);
  const [watchedOperations, setWatchedOperations] = useState<string[]>([]);
  const generation = useRef(0);
  const pickerRef = useRef<HTMLDivElement>(null);

  const breakingOnly = compatibility === "breaking";
  const hasFilters = Boolean(
    unread || operation || type || compatibility || keyId,
  );

  useEffect(() => {
    let active = true;
    void dashboardClient
      .getKeys(projectId)
      .then((res) => {
        if (active) setKeys(res.keys);
      })
      .catch(() => {
        if (active) setKeys([]);
      });
    void getProjectOperations(projectId)
      .then((res) => {
        if (!active) return;
        setKnownOperations(res.operations);
        setWatchedOperations(res.watched);
      })
      .catch(() => {
        if (!active) return;
        setKnownOperations([]);
        setWatchedOperations([]);
      });
    return () => {
      active = false;
    };
  }, [projectId]);

  useEffect(() => {
    function onPointerDown(e: MouseEvent) {
      if (pickerRef.current && !pickerRef.current.contains(e.target as Node)) {
        setOperationPickerOpen(false);
      }
    }
    document.addEventListener("mousedown", onPointerDown);
    return () => document.removeEventListener("mousedown", onPointerDown);
  }, []);

  const load = useCallback(
    async (before?: number) => {
      const request = ++generation.current;
      setBusy(true);
      setError("");
      try {
        const result = await getInbox(projectId, {
          ...(unread ? { unread: "true" } : {}),
          ...(operation ? { endpoint: operation } : {}),
          ...(type ? { type } : {}),
          ...(compatibility ? { compatibility } : {}),
          ...(keyId ? { keyId } : {}),
          ...(before ? { before: String(before) } : {}),
        });
        if (request !== generation.current) return;
        setData((previous) =>
          before && previous
            ? {
                ...result,
                cutoffToken: previous.cutoffToken,
                alerts: [...previous.alerts, ...result.alerts],
              }
            : result,
        );
      } catch (e) {
        if (request !== generation.current) return;
        setError(e instanceof Error ? e.message : "Alerts unavailable");
      } finally {
        if (request === generation.current) setBusy(false);
      }
    },
    [projectId, unread, operation, type, compatibility, keyId],
  );

  useEffect(() => {
    let active = true;
    setData(null);
    const timer = setTimeout(() => {
      if (active) void load();
    }, 0);
    return () => {
      active = false;
      generation.current++;
      clearTimeout(timer);
    };
  }, [load]);

  async function mark(recordId?: string) {
    if (!data) return;
    setBusy(true);
    try {
      await apiFetch(
        `/alerts/${encodeURIComponent(projectId)}/${recordId ? `${encodeURIComponent(recordId)}/read` : "read-all"}`,
        {
          method: "POST",
          body: JSON.stringify(
            recordId ? {} : { cutoffToken: data.cutoffToken },
          ),
        },
      );
      notifyAlertsChanged();
      await load();
    } catch (e) {
      setError(
        e instanceof Error ? e.message : "Read state could not be saved",
      );
    } finally {
      setBusy(false);
    }
  }

  function resetFilters() {
    setUnread(false);
    setOperation("");
    setType("");
    setCompatibility("");
    setKeyId("");
  }

  const keyOptions = useMemo(
    () => [
      { id: "all", label: "All project keys" },
      { id: `console_${projectId}`, label: "API console" },
      ...keys.map((k) => ({ id: k.id, label: `${k.name} (${k.keyPrefix})` })),
    ],
    [projectId, keys],
  );

  const watchedSet = useMemo(
    () => new Set(watchedOperations),
    [watchedOperations],
  );

  const filteredOperationOptions = useMemo(() => {
    const merged = [...new Set([...watchedOperations, ...knownOperations])].sort(
      (a, b) => a.localeCompare(b),
    );
    const q = operation.trim().toLowerCase();
    if (!q) return merged.slice(0, 40);
    return merged.filter((id) => id.toLowerCase().includes(q)).slice(0, 40);
  }, [knownOperations, watchedOperations, operation]);

  return (
    <div className="space-y-6">
      {/* Header */}
      <header className="flex flex-col sm:flex-row sm:items-center justify-between gap-4">
        <div className="space-y-1">
          <div className="flex flex-wrap items-center gap-2.5">
            <h1 className="text-2xl font-bold tracking-tight text-white">
              Alerts
            </h1>
            {data && data.unread > 0 && (
              <Tag tone="accent">{data.unread} unread</Tag>
            )}
          </div>
          <p className="text-sm text-epic-text-muted">
            Changes to v1 endpoints used by this project’s keys (last 30 UTC
            days ending on each merge date) or added to your watchlist.
          </p>
        </div>
        <div className="flex flex-wrap items-center gap-2">
          <Link
            to="/changelog"
            className="inline-flex items-center gap-1.5 h-9 px-3.5 rounded-lg border border-epic-border bg-epic-elevated hover:bg-epic-hover text-sm font-medium text-epic-text transition-colors"
          >
            <BookOpen className="w-4 h-4 text-epic-accent" />
            Changelog
          </Link>
          <Button
            variant="secondary"
            isDisabled={!data || busy || data.unread === 0}
            onPress={() => void mark()}
          >
            <CheckCheck className="w-4 h-4" />
            Mark all read ({data?.unread ?? "…"})
          </Button>
        </div>
      </header>

      <Tabs defaultSelectedKey="inbox">
        <TabList aria-label="Alerts sections">
          <Tab id="inbox">
            <span className="inline-flex items-center gap-2">
              <Bell className="w-4 h-4" />
              Inbox
              {data && data.unread > 0 && (
                <span className="text-[11px] font-mono px-1.5 py-0.2 rounded-full bg-epic-accent-muted text-epic-accent">
                  {data.unread}
                </span>
              )}
            </span>
          </Tab>
          <Tab id="settings">
            <span className="inline-flex items-center gap-2">
              <Webhook className="w-4 h-4" />
              Notifications &amp; Watchlist
              {watchedOperations.length > 0 && (
                <span className="text-[11px] font-mono px-1.5 py-0.2 rounded-full bg-epic-elevated text-epic-text-muted">
                  {watchedOperations.length}
                </span>
              )}
            </span>
          </Tab>
        </TabList>

        <TabPanel id="inbox">
          <div className="space-y-5">
            {/* Tracking Status Surface */}
            {data && (
              <div className="bg-epic-surface border border-epic-border rounded-xl p-4 space-y-2.5 text-xs">
                <div className="flex items-start gap-2.5 text-epic-text-muted">
                  {data.trackingStartedAt ? (
                    <Clock className="w-4 h-4 text-epic-accent shrink-0 mt-0.5" />
                  ) : (
                    <Info className="w-4 h-4 text-epic-text-muted shrink-0 mt-0.5" />
                  )}
                  <p className="leading-relaxed">
                    {data.trackingStartedAt ? (
                      <>
                        Tracking began{" "}
                        <code className="font-mono text-epic-text">
                          {data.trackingStartedAt}
                        </code>
                        . No earlier usage is inferred.
                      </>
                    ) : (
                      "Usage tracking has not started. No historical usage is fabricated."
                    )}
                  </p>
                </div>
                {!data.trackingEnabled && (
                  <div className="flex items-start gap-2.5 p-2.5 rounded-lg bg-epic-warning/10 border border-epic-warning/25 text-epic-warning">
                    <AlertTriangle className="w-4 h-4 shrink-0 mt-0.5" />
                    <p>Usage capture is disabled.</p>
                  </div>
                )}
                {data.trackingDegraded && (
                  <output className="flex items-start gap-2.5 p-2.5 rounded-lg bg-epic-warning/10 border border-epic-warning/25 text-epic-warning">
                    <AlertTriangle className="w-4 h-4 shrink-0 mt-0.5" />
                    <span>
                      Usage delivery is degraded. Relevant alerts may be
                      delayed; an empty inbox does not establish no impact.
                    </span>
                  </output>
                )}
              </div>
            )}

            {/* Filter Toolbar Surface */}
            <div className="bg-epic-surface border border-epic-border rounded-xl p-3.5 flex flex-wrap items-center justify-between gap-3">
              <div className="flex flex-wrap items-center gap-3 flex-1 min-w-0">
                {/* Searchable Operation Picker */}
                <div ref={pickerRef} className="relative flex-1 min-w-56 max-w-xs">
                  <Search
                    aria-hidden
                    className="w-4 h-4 text-epic-text-muted pointer-events-none absolute left-3 top-1/2 -translate-y-1/2"
                  />
                  <Input
                    aria-label="Filter by operation ID"
                    className="w-full pl-9 font-mono text-xs"
                    placeholder="Pick or type operation ID"
                    value={operation}
                    onFocus={() => setOperationPickerOpen(true)}
                    onChange={(e) => {
                      setOperation(e.target.value);
                      setOperationPickerOpen(true);
                    }}
                  />
                  {operationPickerOpen && (
                    <div className="absolute z-20 left-0 right-0 mt-1.5 rounded-xl border border-epic-border bg-epic-elevated shadow-2xl overflow-hidden max-h-64 overflow-y-auto p-1">
                      {operation && (
                        <button
                          type="button"
                          onClick={() => {
                            setOperation("");
                            setOperationPickerOpen(false);
                          }}
                          className="w-full text-left px-2.5 py-1.5 rounded-lg text-xs text-epic-text-muted hover:bg-epic-hover hover:text-white cursor-pointer"
                        >
                          Clear operation filter
                        </button>
                      )}
                      {filteredOperationOptions.length > 0 ? (
                        filteredOperationOptions.map((opId) => (
                          <button
                            key={opId}
                            type="button"
                            onClick={() => {
                              setOperation(opId);
                              setOperationPickerOpen(false);
                            }}
                            className="w-full flex items-center justify-between gap-2 text-left px-2.5 py-1.5 rounded-lg text-xs font-mono text-epic-text hover:bg-epic-hover cursor-pointer"
                          >
                            <span className="truncate">{opId}</span>
                            {watchedSet.has(opId) && (
                              <Tag tone="accent" className="shrink-0">
                                Watched
                              </Tag>
                            )}
                          </button>
                        ))
                      ) : (
                        <div className="px-2.5 py-2 text-xs text-epic-text-muted">
                          {operation
                            ? `Filter by "${operation}"`
                            : "No used or watched endpoints yet."}
                        </div>
                      )}
                    </div>
                  )}
                </div>

                <Select
                  aria-label="Filter by API key"
                  selectedKey={keyId || "all"}
                  onSelectionChange={(key) =>
                    key !== null && setKeyId(key === "all" ? "" : String(key))
                  }
                  items={keyOptions}
                  className="w-48"
                >
                  {(item) => (
                    <SelectItem id={item.id} textValue={item.label}>
                      {item.label}
                    </SelectItem>
                  )}
                </Select>

                <Select
                  aria-label="Change type"
                  selectedKey={type || "all"}
                  onSelectionChange={(key) =>
                    key !== null && setType(key === "all" ? "" : String(key))
                  }
                  items={CHANGE_TYPE_OPTIONS}
                  className="w-44"
                >
                  {(item) => (
                    <SelectItem id={item.id} textValue={item.label}>
                      {item.label}
                    </SelectItem>
                  )}
                </Select>

                <Select
                  aria-label="Compatibility"
                  selectedKey={compatibility || "all"}
                  onSelectionChange={(key) =>
                    key !== null &&
                    setCompatibility(key === "all" ? "" : String(key))
                  }
                  items={COMPATIBILITY_OPTIONS}
                  className="w-44"
                >
                  {(item) => (
                    <SelectItem id={item.id} textValue={item.label}>
                      {item.label}
                    </SelectItem>
                  )}
                </Select>
              </div>

              <div className="flex flex-wrap items-center gap-3">
                {hasFilters && (
                  <Button variant="quiet" size="sm" onPress={resetFilters}>
                    <RotateCcw className="w-3.5 h-3.5" />
                    Reset
                  </Button>
                )}
                <div className="pl-3 border-l border-epic-border flex flex-wrap items-center gap-4">
                  <Switch
                    isSelected={breakingOnly}
                    onChange={(checked) =>
                      setCompatibility(checked ? "breaking" : "")
                    }
                  >
                    Breaking only
                  </Switch>
                  <Switch isSelected={unread} onChange={setUnread}>
                    Unread only
                  </Switch>
                </div>
              </div>
            </div>

            {/* Error Banner */}
            {error && (
              <div
                role="alert"
                className="flex items-start gap-2.5 p-3.5 rounded-xl bg-epic-danger/15 border border-epic-danger/30 text-xs text-epic-danger"
              >
                <AlertTriangle className="w-4 h-4 shrink-0 mt-0.5" />
                <span>{error}</span>
              </div>
            )}

            {/* Loading Indicator */}
            {busy && !data && (
              <output className="block bg-epic-surface border border-epic-border rounded-xl py-12 px-4">
                <span className="flex items-center justify-center gap-2.5 text-sm text-epic-text-muted">
                  <span className="w-4 h-4 rounded-full border-2 border-epic-accent border-t-transparent motion-safe:animate-spin" />
                  Loading alerts…
                </span>
              </output>
            )}

            {/* Alerts List */}
            {data?.alerts.map((alert) => {
              const operationIds = [
                ...new Set(alert.matches.map((m) => m.operation_id)),
              ];
              const keyIds = [...new Set(alert.matches.map((m) => m.key_id))];
              const via = matchedViaBadge(alert.matchedVia);

              return (
                <section
                  key={alert.record.id}
                  className={`rounded-xl border bg-epic-surface overflow-hidden transition-colors ${
                    alert.read
                      ? "border-epic-border"
                      : "border-epic-accent/45 shadow-lg shadow-epic-accent/5"
                  }`}
                >
                  {/* Status Header Bar */}
                  <div className="flex flex-wrap items-center justify-between gap-3 px-5 py-3 bg-epic-elevated/60 border-b border-epic-border">
                    <div className="flex items-center gap-2.5">
                      {!alert.read && (
                        <span
                          aria-hidden
                          className="w-2 h-2 rounded-full bg-epic-accent shadow-[0_0_8px_var(--color-epic-accent)]"
                        />
                      )}
                      <Tag tone={alert.read ? "neutral" : "accent"}>
                        {alert.read ? "Read" : "Unread"}
                      </Tag>
                      <span className="text-xs font-mono text-epic-text-muted">
                        {alert.record.id}
                      </span>
                    </div>
                    {!alert.read && (
                      <Button
                        variant="secondary"
                        size="sm"
                        isDisabled={busy}
                        onPress={() => void mark(alert.record.id)}
                      >
                        <CheckCheck className="w-3.5 h-3.5" />
                        Mark read
                      </Button>
                    )}
                  </div>

                  {/* Record Body */}
                  <div className="p-5">
                    <EndpointHistory
                      entries={[alert]}
                      matchedOperationIds={operationIds}
                      deployedAt={alert.deployedAt}
                      deployedCommit={alert.deployedCommit}
                      embedded
                    />
                  </div>

                  {/* Matched Operations & Keys Footer */}
                  <div className="px-5 py-3 bg-epic-bg/50 border-t border-epic-border flex flex-wrap items-center gap-2 text-xs">
                    <Tag tone={via.tone}>
                      {alert.matchedVia === "watchlist" && (
                        <Eye className="w-3 h-3" />
                      )}
                      {via.label}
                    </Tag>
                    <span className="text-[11px] font-semibold uppercase tracking-wider text-epic-text-muted mx-1">
                      Matched
                    </span>
                    {operationIds.map((id) => (
                      <Link
                        key={id}
                        className="inline-flex items-center gap-1.5 font-mono text-xs px-2.5 py-1 rounded-md bg-epic-elevated hover:bg-epic-hover text-epic-accent border border-epic-border hover:border-epic-border-hover transition-colors"
                        to="/docs/$slug"
                        params={{ slug: id }}
                      >
                        <BookOpen className="w-3 h-3" />
                        {id}
                      </Link>
                    ))}
                    {keyIds.map((id) => (
                      <Link
                        key={id}
                        className="inline-flex items-center gap-1.5 text-xs px-2.5 py-1 rounded-md bg-epic-elevated hover:bg-epic-hover text-epic-text hover:text-white border border-epic-border hover:border-epic-border-hover transition-colors"
                        to={id.startsWith("console_") ? "/docs" : "/keys"}
                        search={id.startsWith("console_") ? {} : { keyId: id }}
                      >
                        <KeyRound className="w-3 h-3 text-epic-accent" />
                        {id.startsWith("console_") ? (
                          "API console"
                        ) : (
                          <>
                            Key <span className="font-mono">{id}</span>
                          </>
                        )}
                      </Link>
                    ))}
                  </div>
                </section>
              );
            })}

            {/* Empty State */}
            {data && !data.alerts.length && !busy && (
              <div className="bg-epic-surface border border-epic-border rounded-xl py-12 px-6 text-center space-y-3">
                <div className="w-10 h-10 rounded-full bg-epic-elevated border border-epic-border flex items-center justify-center mx-auto">
                  <Bell className="w-5 h-5 text-epic-text-muted" />
                </div>
                <div className="text-sm font-medium text-epic-text">
                  No matching alerts
                </div>
                <p className="text-xs text-epic-text-muted max-w-md mx-auto leading-relaxed">
                  Alerts persist after qualifying usage ages out. Undated
                  historical notes never generate alerts.
                </p>
                {hasFilters && (
                  <div className="pt-1">
                    <Button variant="secondary" size="sm" onPress={resetFilters}>
                      <RotateCcw className="w-3.5 h-3.5" />
                      Clear filters
                    </Button>
                  </div>
                )}
              </div>
            )}

            {/* Pagination */}
            {data?.nextBefore != null && (
              <div className="flex justify-center pt-2">
                <Button
                  variant="secondary"
                  isDisabled={busy}
                  isPending={busy}
                  onPress={() => {
                    if (data.nextBefore != null) void load(data.nextBefore);
                  }}
                >
                  Load more alerts
                </Button>
              </div>
            )}
          </div>
        </TabPanel>

        <TabPanel id="settings">
          <NotificationsAndWatchlistPanel
            projectId={projectId}
            knownOperations={knownOperations}
            onWatchlistChange={(next) => {
              setWatchedOperations(next);
              void load();
            }}
          />
        </TabPanel>
      </Tabs>
    </div>
  );
}

function NotificationsAndWatchlistPanel({
  projectId,
  knownOperations,
  onWatchlistChange,
}: {
  projectId: string;
  knownOperations: string[];
  onWatchlistChange: (operationIds: string[]) => void;
}) {
  const [prefs, setPrefs] = useState<AlertPreferences | null>(null);
  const [emailBreakingEnabled, setEmailBreakingEnabled] = useState(false);
  const [emailDigestEnabled, setEmailDigestEnabled] = useState(false);
  const [webhookUrl, setWebhookUrl] = useState("");
  const [webhookSecret, setWebhookSecret] = useState("");
  const [clearSecret, setClearSecret] = useState(false);
  const [webhookBreakingOnly, setWebhookBreakingOnly] = useState(true);
  const [savingPrefs, setSavingPrefs] = useState(false);
  const [testingWebhook, setTestingWebhook] = useState(false);
  const [prefsError, setPrefsError] = useState("");

  const [watchlist, setWatchlist] = useState<string[]>([]);
  const [newWatchOp, setNewWatchOp] = useState("");
  const [watchBusy, setWatchBusy] = useState(false);
  const [watchError, setWatchError] = useState("");

  useEffect(() => {
    let active = true;
    void getAlertPreferences(projectId)
      .then((res) => {
        if (!active) return;
        setPrefs(res);
        setEmailBreakingEnabled(res.emailBreakingEnabled);
        setEmailDigestEnabled(res.emailDigestEnabled);
        setWebhookUrl(res.webhookUrl ?? "");
        setWebhookBreakingOnly(res.webhookBreakingOnly);
      })
      .catch((err) => {
        if (active) {
          setPrefsError(
            err instanceof Error
              ? err.message
              : "Could not load notification preferences.",
          );
        }
      });
    void getWatchlist(projectId)
      .then((res) => {
        if (active) setWatchlist(res.operationIds);
      })
      .catch((err) => {
        if (active) {
          setWatchError(
            err instanceof Error ? err.message : "Could not load watchlist.",
          );
        }
      });
    return () => {
      active = false;
    };
  }, [projectId]);

  async function savePreferences() {
    setSavingPrefs(true);
    setPrefsError("");
    try {
      const trimmedUrl = webhookUrl.trim();
      const updated = await updateAlertPreferences(projectId, {
        emailBreakingEnabled,
        emailDigestEnabled,
        webhookUrl: trimmedUrl || null,
        ...(clearSecret
          ? { webhookSecret: "" }
          : webhookSecret
            ? { webhookSecret }
            : {}),
        webhookBreakingOnly,
      });
      setPrefs(updated);
      setWebhookUrl(updated.webhookUrl ?? "");
      setWebhookSecret("");
      setClearSecret(false);
      notify({
        title: "Notification preferences saved",
        tone: "success",
      });
    } catch (err) {
      setPrefsError(
        err instanceof Error
          ? err.message
          : "Could not save notification preferences.",
      );
    } finally {
      setSavingPrefs(false);
    }
  }

  async function sendTestWebhook() {
    setTestingWebhook(true);
    setPrefsError("");
    try {
      const res = await testAlertWebhook(projectId);
      if (res.ok) {
        notify({
          title: "Test webhook delivered",
          description: res.status ? `HTTP ${res.status}` : undefined,
          tone: "success",
        });
      } else {
        setPrefsError(
          res.error ??
            `Webhook test failed${res.status ? ` (HTTP ${res.status})` : ""}.`,
        );
      }
    } catch (err) {
      setPrefsError(
        err instanceof Error ? err.message : "Webhook test failed.",
      );
    } finally {
      setTestingWebhook(false);
    }
  }

  async function handleAddWatch() {
    const trimmed = newWatchOp.trim();
    if (!trimmed) return;
    setWatchBusy(true);
    setWatchError("");
    try {
      const res = await watchEndpoint(projectId, trimmed);
      setWatchlist(res.operationIds);
      setNewWatchOp("");
      onWatchlistChange(res.operationIds);
      notify({
        title: `Watching ${trimmed}`,
        tone: "success",
      });
    } catch (err) {
      setWatchError(
        err instanceof Error ? err.message : "Could not add endpoint.",
      );
    } finally {
      setWatchBusy(false);
    }
  }

  async function handleRemoveWatch(opId: string) {
    setWatchBusy(true);
    setWatchError("");
    try {
      const res = await unwatchEndpoint(projectId, opId);
      setWatchlist(res.operationIds);
      onWatchlistChange(res.operationIds);
      notify({
        title: `Removed ${opId} from watchlist`,
        tone: "info",
      });
    } catch (err) {
      setWatchError(
        err instanceof Error ? err.message : "Could not remove endpoint.",
      );
    } finally {
      setWatchBusy(false);
    }
  }

  const suggestionOps = knownOperations.filter((op) => !watchlist.includes(op));

  return (
    <div className="grid lg:grid-cols-2 gap-6 items-start">
      {/* Notification Preferences Card */}
      <section className="bg-epic-surface border border-epic-border rounded-xl p-5 space-y-5">
        <div className="space-y-1">
          <h2 className="text-base font-semibold text-white">
            Email &amp; Webhook Notifications
          </h2>
          <p className="text-xs text-epic-text-muted">
            Choose how this project receives alerts when matching API changes
            are merged.
          </p>
        </div>

        {prefsError && (
          <div
            role="alert"
            className="flex items-start gap-2.5 p-3 rounded-lg bg-epic-danger/15 border border-epic-danger/30 text-xs text-epic-danger"
          >
            <AlertTriangle className="w-4 h-4 shrink-0 mt-0.5" />
            <span>{prefsError}</span>
          </div>
        )}

        {/* Email Toggles */}
        <div className="space-y-3 pt-1">
          <div className="flex items-center gap-2 text-xs font-semibold uppercase tracking-wider text-epic-text-muted">
            <Mail className="w-3.5 h-3.5" />
            Email alerts
          </div>
          <div className="rounded-lg border border-epic-border bg-epic-bg/60 p-3.5 space-y-3">
            <Switch
              isSelected={emailBreakingEnabled}
              onChange={setEmailBreakingEnabled}
            >
              Instant email on breaking changes
            </Switch>
            <Switch
              isSelected={emailDigestEnabled}
              onChange={setEmailDigestEnabled}
            >
              Weekly email digest
            </Switch>
          </div>
        </div>

        {/* Webhook Configuration */}
        <div className="space-y-3 pt-2 border-t border-epic-border/70">
          <div className="flex items-center justify-between gap-2">
            <span className="inline-flex items-center gap-2 text-xs font-semibold uppercase tracking-wider text-epic-text-muted">
              <Webhook className="w-3.5 h-3.5" />
              Signed webhook
            </span>
            {prefs?.webhookSecretConfigured && !clearSecret && (
              <Tag tone="success">Secret configured</Tag>
            )}
          </div>

          <label className="block space-y-1.5">
            <span className="text-xs font-medium text-epic-text">
              Webhook URL
            </span>
            <Input
              className="w-full font-mono text-xs"
              placeholder="https://example.com/webhooks/egdata"
              value={webhookUrl}
              onChange={(e) => setWebhookUrl(e.target.value)}
            />
          </label>

          <label className="block space-y-1.5">
            <span className="text-xs font-medium text-epic-text">
              HMAC signing secret{" "}
              <span className="text-epic-text-muted font-normal">
                (optional)
              </span>
            </span>
            <Input
              type="password"
              autoComplete="off"
              className="w-full font-mono text-xs"
              placeholder={
                prefs?.webhookSecretConfigured && !clearSecret
                  ? "Leave blank to keep existing secret"
                  : "whsec_…"
              }
              disabled={clearSecret}
              value={webhookSecret}
              onChange={(e) => setWebhookSecret(e.target.value)}
            />
            {prefs?.webhookSecretConfigured && (
              <button
                type="button"
                onClick={() => {
                  setClearSecret((prev) => !prev);
                  setWebhookSecret("");
                }}
                className="text-[11px] text-epic-warning hover:underline cursor-pointer"
              >
                {clearSecret
                  ? "Keep existing signing secret"
                  : "Clear existing signing secret on save"}
              </button>
            )}
          </label>

          <Switch
            isSelected={webhookBreakingOnly}
            onChange={setWebhookBreakingOnly}
          >
            Webhook breaking changes only
          </Switch>
        </div>

        <div className="flex flex-wrap items-center gap-2.5 pt-2 border-t border-epic-border/70">
          <Button
            variant="primary"
            isPending={savingPrefs}
            isDisabled={savingPrefs}
            onPress={() => void savePreferences()}
          >
            <Save className="w-4 h-4" />
            Save preferences
          </Button>
          <Button
            variant="secondary"
            isPending={testingWebhook}
            isDisabled={testingWebhook || !prefs?.webhookUrl}
            onPress={() => void sendTestWebhook()}
          >
            <Send className="w-4 h-4" />
            Test webhook
          </Button>
        </div>
      </section>

      {/* Manual Endpoint Watchlist Card */}
      <section className="bg-epic-surface border border-epic-border rounded-xl p-5 space-y-4">
        <div className="space-y-1">
          <h2 className="text-base font-semibold text-white">
            Endpoint Watchlist
          </h2>
          <p className="text-xs text-epic-text-muted">
            Subscribe to specific v1 operation IDs even before your project
            calls them.
          </p>
        </div>

        {watchError && (
          <div
            role="alert"
            className="flex items-start gap-2.5 p-3 rounded-lg bg-epic-danger/15 border border-epic-danger/30 text-xs text-epic-danger"
          >
            <AlertTriangle className="w-4 h-4 shrink-0 mt-0.5" />
            <span>{watchError}</span>
          </div>
        )}

        <form
          className="flex items-center gap-2"
          onSubmit={(e) => {
            e.preventDefault();
            void handleAddWatch();
          }}
        >
          <Input
            aria-label="Operation ID to watch"
            className="flex-1 font-mono text-xs"
            list="egdata-watch-suggestions"
            placeholder="e.g. getOffer"
            value={newWatchOp}
            onChange={(e) => setNewWatchOp(e.target.value)}
          />
          <datalist id="egdata-watch-suggestions">
            {suggestionOps.map((op) => (
              <option key={op} value={op} />
            ))}
          </datalist>
          <Button
            type="submit"
            variant="secondary"
            isDisabled={watchBusy || !newWatchOp.trim()}
          >
            <Plus className="w-4 h-4" />
            Watch
          </Button>
        </form>

        {watchlist.length === 0 ? (
          <div className="rounded-lg border border-dashed border-epic-border bg-epic-bg/50 py-8 px-4 text-center text-xs text-epic-text-muted">
            No manually watched endpoints yet. Usage-based alerts still apply
            automatically.
          </div>
        ) : (
          <ul className="space-y-2">
            {watchlist.map((opId) => (
              <li
                key={opId}
                className="flex items-center justify-between gap-2 rounded-lg border border-epic-border bg-epic-bg px-3 py-2"
              >
                <Link
                  to="/docs/$slug"
                  params={{ slug: opId }}
                  className="font-mono text-xs text-epic-accent hover:underline truncate"
                >
                  {opId}
                </Link>
                <Button
                  variant="quiet"
                  size="sm"
                  aria-label={`Stop watching ${opId}`}
                  isDisabled={watchBusy}
                  onPress={() => void handleRemoveWatch(opId)}
                >
                  <Trash2 className="w-3.5 h-3.5 text-epic-danger" />
                </Button>
              </li>
            ))}
          </ul>
        )}
      </section>
    </div>
  );
}
