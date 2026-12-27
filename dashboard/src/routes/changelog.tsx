import { createFileRoute, Link } from "@tanstack/react-router";
import {
  AlertTriangle,
  Bell,
  Braces,
  ChevronLeft,
  ChevronRight,
  RotateCcw,
  Rss,
  Search,
} from "lucide-react";
import { useEffect, useState } from "react";
import { EndpointHistory } from "../components/EndpointHistory";
import { Button } from "../components/ui/Button";
import { Tag } from "../components/ui/Controls";
import { Input } from "../components/ui/Field";
import { Select, SelectItem } from "../components/ui/Select";
import {
  type ChangelogPageResponse,
  getChangelogPage,
  getInbox,
} from "../lib/alerts";
import { useDashboardAuth } from "../lib/auth-context";

export const Route = createFileRoute("/changelog")({
  component: ChangelogPage,
});

const COMPATIBILITY_OPTIONS = [
  { id: "all", label: "All compatibility" },
  { id: "true", label: "Breaking" },
  { id: "false", label: "Compatible" },
];

const CHANGE_TYPE_OPTIONS = [
  { id: "all", label: "All change types" },
  { id: "added", label: "Added" },
  { id: "changed", label: "Changed" },
  { id: "fixed", label: "Fixed" },
  { id: "deprecated", label: "Deprecated" },
  { id: "removed", label: "Removed" },
  { id: "security", label: "Security" },
];

const API_VERSION_OPTIONS = [
  { id: "all", label: "All API versions" },
  { id: "v1", label: "v1" },
  { id: "legacy", label: "Legacy" },
];

const PAGE_SIZE = 20;

function ChangelogPage() {
  const { authenticated, selectedProject } = useDashboardAuth();
  const [searchInput, setSearchInput] = useState("");
  const [query, setQuery] = useState("");
  const [breaking, setBreaking] = useState<"" | "true" | "false">("");
  const [type, setType] = useState("");
  const [apiVersion, setApiVersion] = useState<"" | "v1" | "legacy">("");
  const [page, setPage] = useState(1);

  const [data, setData] = useState<ChangelogPageResponse | null>(null);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState("");
  const [matchedRecordIds, setMatchedRecordIds] = useState<Set<string>>(
    () => new Set(),
  );

  // Debounce search input
  useEffect(() => {
    const timer = window.setTimeout(() => {
      setQuery(searchInput.trim());
      setPage(1);
    }, 250);
    return () => window.clearTimeout(timer);
  }, [searchInput]);

  useEffect(() => {
    const controller = new AbortController();
    setLoading(true);
    setError("");
    void getChangelogPage(
      {
        page,
        limit: PAGE_SIZE,
        ...(breaking ? { breaking } : {}),
        ...(type ? { type } : {}),
        ...(apiVersion ? { apiVersion } : {}),
        ...(query ? { q: query } : {}),
      },
      controller.signal,
    )
      .then((res) => {
        if (!controller.signal.aborted) setData(res);
      })
      .catch((err) => {
        if (!controller.signal.aborted) {
          setError(
            err instanceof Error ? err.message : "Changelog is unavailable.",
          );
        }
      })
      .finally(() => {
        if (!controller.signal.aborted) setLoading(false);
      });
    return () => controller.abort();
  }, [page, breaking, type, apiVersion, query]);

  // Cross-check active project's matched record IDs when signed in
  useEffect(() => {
    if (!authenticated || !selectedProject?.id) {
      setMatchedRecordIds(new Set());
      return;
    }
    let alive = true;
    void getInbox(selectedProject.id)
      .then((inbox) => {
        if (!alive) return;
        setMatchedRecordIds(new Set(inbox.alerts.map((a) => a.record.id)));
      })
      .catch(() => {
        if (alive) setMatchedRecordIds(new Set());
      });
    return () => {
      alive = false;
    };
  }, [authenticated, selectedProject?.id]);

  const hasFilters = Boolean(searchInput || query || breaking || type || apiVersion);

  function resetFilters() {
    setSearchInput("");
    setQuery("");
    setBreaking("");
    setType("");
    setApiVersion("");
    setPage(1);
  }

  return (
    <div className="space-y-6">
      {/* Header */}
      <header className="flex flex-col sm:flex-row sm:items-end justify-between gap-4">
        <div className="space-y-1">
          <div className="flex flex-wrap items-center gap-2.5">
            <h1 className="text-2xl font-bold tracking-tight text-white">
              API Changelog
            </h1>
            {data && (
              <Tag tone="neutral">
                {data.total} {data.total === 1 ? "record" : "records"}
              </Tag>
            )}
          </div>
          <p className="text-sm text-epic-text-muted">
            Dated merged changes across v1 and legacy endpoints, with deployment
            verification status.
          </p>
        </div>

        <div className="flex flex-wrap items-center gap-2">
          <a
            href="/_dashboard/reference/changelog.xml"
            target="_blank"
            rel="noreferrer"
            className="inline-flex items-center gap-1.5 h-8 px-3 rounded-lg border border-epic-border bg-epic-elevated hover:bg-epic-hover text-xs font-medium text-epic-text transition-colors"
          >
            <Rss className="w-3.5 h-3.5 text-epic-accent" />
            RSS / Atom
          </a>
          <a
            href="/_dashboard/reference/changelog.json"
            target="_blank"
            rel="noreferrer"
            className="inline-flex items-center gap-1.5 h-8 px-3 rounded-lg border border-epic-border bg-epic-elevated hover:bg-epic-hover text-xs font-medium text-epic-text transition-colors"
          >
            <Braces className="w-3.5 h-3.5 text-epic-accent" />
            JSON Feed
          </a>
        </div>
      </header>

      {/* Filter Bar */}
      <div className="bg-epic-surface border border-epic-border rounded-xl p-3.5 flex flex-wrap items-center justify-between gap-3">
        <div className="flex flex-wrap items-center gap-3 flex-1 min-w-0">
          <div className="relative flex-1 min-w-52 max-w-sm">
            <Search
              aria-hidden
              className="w-4 h-4 text-epic-text-muted pointer-events-none absolute left-3 top-1/2 -translate-y-1/2"
            />
            <Input
              aria-label="Search changelog"
              className="w-full pl-9 text-xs"
              placeholder="Search title, operationId, path…"
              value={searchInput}
              onChange={(e) => setSearchInput(e.target.value)}
            />
          </div>

          <Select
            aria-label="Compatibility"
            selectedKey={breaking || "all"}
            onSelectionChange={(key) => {
              if (key !== null) {
                setBreaking(key === "all" ? "" : (String(key) as "true" | "false"));
                setPage(1);
              }
            }}
            items={COMPATIBILITY_OPTIONS}
            className="w-40"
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
            onSelectionChange={(key) => {
              if (key !== null) {
                setType(key === "all" ? "" : String(key));
                setPage(1);
              }
            }}
            items={CHANGE_TYPE_OPTIONS}
            className="w-40"
          >
            {(item) => (
              <SelectItem id={item.id} textValue={item.label}>
                {item.label}
              </SelectItem>
            )}
          </Select>

          <Select
            aria-label="API version"
            selectedKey={apiVersion || "all"}
            onSelectionChange={(key) => {
              if (key !== null) {
                setApiVersion(
                  key === "all" ? "" : (String(key) as "v1" | "legacy"),
                );
                setPage(1);
              }
            }}
            items={API_VERSION_OPTIONS}
            className="w-40"
          >
            {(item) => (
              <SelectItem id={item.id} textValue={item.label}>
                {item.label}
              </SelectItem>
            )}
          </Select>
        </div>

        {hasFilters && (
          <Button variant="quiet" size="sm" onPress={resetFilters}>
            <RotateCcw className="w-3.5 h-3.5" />
            Reset
          </Button>
        )}
      </div>

      {/* Error */}
      {error && (
        <div
          role="alert"
          className="flex items-start gap-2.5 p-3.5 rounded-xl bg-epic-danger/15 border border-epic-danger/30 text-xs text-epic-danger"
        >
          <AlertTriangle className="w-4 h-4 shrink-0 mt-0.5" />
          <span>{error}</span>
        </div>
      )}

      {/* Loading */}
      {loading && !data && (
        <output className="block bg-epic-surface border border-epic-border rounded-xl py-12 px-4">
          <span className="flex items-center justify-center gap-2.5 text-sm text-epic-text-muted">
            <span className="w-4 h-4 rounded-full border-2 border-epic-accent border-t-transparent motion-safe:animate-spin" />
            Loading changelog…
          </span>
        </output>
      )}

      {/* Records */}
      {data && data.records.length > 0 && (
        <div className="space-y-4">
          {data.records.map((entry) => {
            const affectsProject = matchedRecordIds.has(entry.record.id);
            return (
              <div
                key={entry.record.id}
                className={
                  affectsProject
                    ? "rounded-xl border border-epic-accent/55 bg-epic-surface overflow-hidden shadow-lg shadow-epic-accent/5"
                    : "rounded-xl border border-epic-border bg-epic-surface overflow-hidden"
                }
              >
                {affectsProject && (
                  <div className="flex flex-wrap items-center justify-between gap-2 px-5 py-2.5 bg-epic-accent-muted/60 border-b border-epic-accent/30 text-xs">
                    <span className="inline-flex items-center gap-1.5 font-medium text-epic-accent">
                      <Bell className="w-3.5 h-3.5" />
                      Affects this project
                    </span>
                    <Link
                      to="/alerts"
                      className="text-epic-accent hover:underline font-medium"
                    >
                      Open in Alerts
                    </Link>
                  </div>
                )}
                <div className="p-5">
                  <EndpointHistory entries={[entry]} embedded />
                </div>
              </div>
            );
          })}
        </div>
      )}

      {/* Empty */}
      {data && data.records.length === 0 && !loading && (
        <div className="bg-epic-surface border border-epic-border rounded-xl py-12 px-6 text-center space-y-3">
          <p className="text-sm font-medium text-epic-text">
            No changelog records match these filters.
          </p>
          {hasFilters && (
            <Button variant="secondary" size="sm" onPress={resetFilters}>
              <RotateCcw className="w-3.5 h-3.5" />
              Clear filters
            </Button>
          )}
        </div>
      )}

      {/* Pagination */}
      {data && data.totalPages > 1 && (
        <div className="flex flex-wrap items-center justify-between gap-3 pt-2 text-xs text-epic-text-muted">
          <span>
            Page <strong className="text-epic-text">{data.page}</strong> of{" "}
            <strong className="text-epic-text">{data.totalPages}</strong> ·{" "}
            {data.total} records
          </span>
          <div className="flex items-center gap-2">
            <Button
              variant="secondary"
              size="sm"
              isDisabled={page <= 1 || loading}
              onPress={() => setPage((p) => Math.max(1, p - 1))}
            >
              <ChevronLeft className="w-4 h-4" />
              Previous
            </Button>
            <Button
              variant="secondary"
              size="sm"
              isDisabled={page >= data.totalPages || loading}
              onPress={() => setPage((p) => Math.min(data.totalPages, p + 1))}
            >
              Next
              <ChevronRight className="w-4 h-4" />
            </Button>
          </div>
        </div>
      )}
    </div>
  );
}
