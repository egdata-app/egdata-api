import {
  AlertTriangle,
  ArrowUpRight,
  CheckCircle2,
  ChevronDown,
  ChevronUp,
  GitCommit,
} from "lucide-react";
import { useState } from "react";
import {
  type ChangeDefaults,
  type ChangeEndpointInput,
  type ChangeType,
  formatUtcDate,
  partitionMatchedEndpoints,
  resolveEndpointChange,
  tokenizeInlineMarkdown,
} from "../lib/change-format";
import { Tag } from "./ui/Controls";

export type ChangeRecordView = {
  id: string;
  recordedDate: string;
  title: string;
  corrects?: string;
  verification: string[];
  defaults?: ChangeDefaults;
  endpoints: ChangeEndpointInput[];
};

export type MergedRecord = {
  record: ChangeRecordView;
  mergeCommit: string;
  mergedAt: number;
  deployedAt?: number | null;
  deployedCommit?: string | null;
};

export const sourceRepository = "https://github.com/egdata-app/egdata-api";

function methodBadgeStyles(method: string) {
  switch (method.toUpperCase()) {
    case "POST":
      return "bg-emerald-500/15 text-emerald-400 border-emerald-500/30";
    case "DELETE":
      return "bg-epic-danger/15 text-epic-danger border-epic-danger/30";
    case "PUT":
    case "PATCH":
      return "bg-epic-warning/15 text-epic-warning border-epic-warning/30";
    default:
      return "bg-epic-accent-muted text-epic-accent border-epic-accent/30";
  }
}

function changeTypeTone(
  type: ChangeType,
): "neutral" | "accent" | "success" | "warning" | "danger" {
  switch (type) {
    case "added":
      return "success";
    case "fixed":
      return "accent";
    case "deprecated":
      return "warning";
    case "removed":
    case "security":
      return "danger";
    default:
      return "neutral";
  }
}

function InlineText({ text }: { text: string }) {
  const tokens = tokenizeInlineMarkdown(text);
  return (
    <>
      {tokens.map((token, index) => {
        if (token.kind === "code") {
          return (
            <code
              key={index}
              className="font-mono text-[0.92em] px-1 py-0.5 rounded bg-epic-elevated text-epic-text border border-epic-border/70"
            >
              {token.value}
            </code>
          );
        }
        if (token.kind === "bold") {
          return (
            <strong key={index} className="font-semibold text-white">
              {token.value}
            </strong>
          );
        }
        return <span key={index}>{token.value}</span>;
      })}
    </>
  );
}

function HistoryArticle({
  entry,
  operationId,
  matchedOperationIds,
  deployedAt,
  deployedCommit,
  embedded,
}: {
  entry: MergedRecord;
  operationId?: string;
  matchedOperationIds?: string[];
  deployedAt?: number | null;
  deployedCommit?: string | null;
  embedded: boolean;
}) {
  const [expanded, setExpanded] = useState(false);
  const { record, mergeCommit, mergedAt } = entry;
  const effectiveDeployedAt = entry.deployedAt ?? deployedAt ?? null;
  const effectiveDeployedCommit =
    entry.deployedCommit ?? deployedCommit ?? null;

  const { visible, all, hiddenCount } = partitionMatchedEndpoints(
    record.endpoints,
    { operationId, matchedOperationIds },
  );
  const displayedEndpoints = expanded ? all : visible;
  const matchedSet = matchedOperationIds
    ? new Set(matchedOperationIds)
    : null;

  return (
    <article
      className={
        embedded
          ? "space-y-4"
          : "rounded-xl border border-epic-border bg-epic-surface p-5 space-y-4"
      }
    >
      <div className="flex flex-wrap items-start justify-between gap-3">
        <div className="space-y-1">
          <h3 className="font-semibold text-base text-white">{record.title}</h3>
          <div className="flex flex-wrap items-center gap-x-2 gap-y-1 text-xs text-epic-text-muted">
            <span>
              Recorded{" "}
              <span className="font-mono text-epic-text">
                {record.recordedDate}
              </span>
            </span>
            <span>·</span>
            <span>
              Merged{" "}
              <span className="font-mono text-epic-text">
                {formatUtcDate(mergedAt)}
              </span>
            </span>
            <span>·</span>
            <a
              target="_blank"
              rel="noreferrer"
              className="inline-flex items-center gap-1 font-mono text-epic-accent hover:text-epic-accent-hover transition-colors"
              href={`${sourceRepository}/commit/${mergeCommit}`}
            >
              <GitCommit className="w-3.5 h-3.5" />
              {mergeCommit.slice(0, 8)}
            </a>
            {effectiveDeployedCommit && (
              <>
                <span>·</span>
                <a
                  target="_blank"
                  rel="noreferrer"
                  className="inline-flex items-center gap-1 font-mono text-epic-success hover:underline"
                  href={`${sourceRepository}/commit/${effectiveDeployedCommit}`}
                >
                  deploy {effectiveDeployedCommit.slice(0, 8)}
                </a>
              </>
            )}
          </div>
        </div>
        {effectiveDeployedAt != null ? (
          <Tag tone="success">
            <CheckCircle2 className="w-3 h-3" />
            Live since {formatUtcDate(effectiveDeployedAt)}
          </Tag>
        ) : (
          <Tag tone="warning">
            <AlertTriangle className="w-3 h-3" />
            Merged — pending deployment
          </Tag>
        )}
      </div>

      <div className="space-y-3">
        {displayedEndpoints.map((raw) => {
          const e = resolveEndpointChange(raw, record.defaults);
          const isMatched =
            hiddenCount > 0 && matchedSet?.has(e.operationId);

          return (
            <div
              key={`${e.apiVersion}:${e.operationId}`}
              className={`rounded-lg border p-4 space-y-3 ${
                isMatched
                  ? "border-epic-accent/40 bg-epic-bg/80"
                  : "border-epic-border/70 bg-epic-bg/60"
              }`}
            >
              <div className="flex flex-wrap items-center justify-between gap-2">
                <div className="flex flex-wrap items-center gap-2">
                  <span className="text-[11px] font-mono uppercase tracking-wider px-1.5 py-0.5 rounded bg-epic-elevated text-epic-text-muted border border-epic-border">
                    {e.apiVersion}
                  </span>
                  <span
                    className={`text-xs font-mono font-bold px-2 py-0.5 rounded border ${methodBadgeStyles(
                      e.method,
                    )}`}
                  >
                    {e.method}
                  </span>
                  <code className="text-xs font-mono text-epic-text break-all">
                    {e.path}
                  </code>
                </div>
                <div className="flex flex-wrap items-center gap-1.5">
                  <Tag tone={changeTypeTone(e.type)}>{e.type}</Tag>
                  <Tag
                    tone={e.compatibility === "breaking" ? "danger" : "success"}
                  >
                    {e.compatibility === "breaking" ? (
                      <AlertTriangle className="w-3 h-3" />
                    ) : (
                      <CheckCircle2 className="w-3 h-3" />
                    )}
                    {e.compatibility}
                  </Tag>
                </div>
              </div>

              <dl className="grid sm:grid-cols-2 gap-3 text-xs">
                <div className="rounded-md bg-epic-surface/70 border border-epic-border/60 p-3 space-y-1">
                  <dt className="text-[11px] font-semibold uppercase tracking-wider text-epic-text-muted">
                    Before
                  </dt>
                  <dd className="text-epic-text leading-relaxed">
                    <InlineText text={e.before} />
                  </dd>
                </div>
                <div className="rounded-md bg-epic-surface/70 border border-epic-border/60 p-3 space-y-1">
                  <dt className="text-[11px] font-semibold uppercase tracking-wider text-epic-text-muted">
                    After
                  </dt>
                  <dd className="text-epic-text leading-relaxed">
                    <InlineText text={e.after} />
                  </dd>
                </div>
              </dl>

              <div className="flex flex-wrap items-baseline gap-x-4 gap-y-1.5 text-xs pt-0.5">
                <div>
                  <span className="font-semibold text-epic-text-muted">
                    Client action:{" "}
                  </span>
                  <span className="text-epic-text">
                    <InlineText text={e.clientAction} />
                  </span>
                </div>
                {e.replacement && (
                  <div>
                    <span className="font-semibold text-epic-text-muted">
                      Replacement:{" "}
                    </span>
                    <code className="font-mono text-epic-accent">
                      {e.replacement}
                    </code>
                  </div>
                )}
                {e.schemaFields && e.schemaFields.length > 0 && (
                  <div>
                    <span className="font-semibold text-epic-text-muted">
                      Schema fields:{" "}
                    </span>
                    <code className="font-mono text-epic-text">
                      {e.schemaFields.join(", ")}
                    </code>
                  </div>
                )}
              </div>
            </div>
          );
        })}

        {hiddenCount > 0 && (
          <button
            type="button"
            onClick={() => setExpanded((prev) => !prev)}
            className="inline-flex items-center gap-1.5 text-xs font-medium text-epic-accent hover:text-epic-accent-hover px-2.5 py-1.5 rounded-lg border border-epic-border bg-epic-elevated/60 hover:bg-epic-elevated transition-colors cursor-pointer"
          >
            {expanded ? (
              <>
                <ChevronUp className="w-3.5 h-3.5" />
                Show only matched endpoints
              </>
            ) : (
              <>
                <ChevronDown className="w-3.5 h-3.5" />
                Show all {all.length} affected endpoints
              </>
            )}
          </button>
        )}
      </div>

      {record.corrects && (
        <p className="text-xs text-epic-text-muted">
          Corrects record{" "}
          <code className="font-mono text-epic-text">{record.corrects}</code>.
        </p>
      )}

      <div className="flex flex-wrap items-center justify-between gap-2 pt-2 border-t border-epic-border/70 text-xs text-epic-text-muted">
        <span className="truncate">
          Verification:{" "}
          <span className="font-mono text-epic-text/90">
            {record.verification.join("; ")}
          </span>
        </span>
        <a
          target="_blank"
          rel="noreferrer"
          className="inline-flex items-center gap-1 font-medium text-epic-accent hover:text-epic-accent-hover transition-colors shrink-0"
          href={`${sourceRepository}/blob/${mergeCommit}/changes/records/${record.id}.json`}
        >
          Source record
          <ArrowUpRight className="w-3.5 h-3.5" />
        </a>
      </div>
    </article>
  );
}

export function EndpointHistory({
  entries,
  operationId,
  matchedOperationIds,
  deployedAt,
  deployedCommit,
  embedded = false,
}: {
  entries: MergedRecord[];
  operationId?: string;
  matchedOperationIds?: string[];
  deployedAt?: number | null;
  deployedCommit?: string | null;
  embedded?: boolean;
}) {
  return (
    <div className="space-y-4">
      {entries.map((entry) => (
        <HistoryArticle
          key={entry.record.id}
          entry={entry}
          operationId={operationId}
          matchedOperationIds={matchedOperationIds}
          deployedAt={deployedAt}
          deployedCommit={deployedCommit}
          embedded={embedded}
        />
      ))}
      {!entries.length && (
        <div className="rounded-xl border border-dashed border-epic-border bg-epic-surface/50 py-10 px-4 text-center text-xs text-epic-text-muted">
          No dated merged changes for this endpoint. Undated historical notes
          are excluded.
        </div>
      )}
    </div>
  );
}
