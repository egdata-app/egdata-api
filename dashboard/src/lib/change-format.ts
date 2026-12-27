export type ChangeType =
  | "added"
  | "changed"
  | "fixed"
  | "deprecated"
  | "removed"
  | "security";

export type ChangeCompatibility = "compatible" | "breaking";

export type ChangeDefaults = {
  type?: ChangeType;
  compatibility?: ChangeCompatibility;
  before?: string;
  after?: string;
  clientAction?: string;
};

export type ChangeEndpointInput = {
  apiVersion: string;
  operationId: string;
  method: string;
  path: string;
  type?: ChangeType;
  compatibility?: ChangeCompatibility;
  before?: string;
  after?: string;
  clientAction?: string;
  schemaFields?: string[];
  replaces?: string;
  replacement?: string | null;
};

export type ResolvedChangeEndpoint = {
  apiVersion: string;
  operationId: string;
  method: string;
  path: string;
  type: ChangeType;
  compatibility: ChangeCompatibility;
  before: string;
  after: string;
  clientAction: string;
  schemaFields?: string[];
  replaces?: string;
  replacement?: string | null;
};

export type InlineToken = {
  kind: "text" | "code" | "bold";
  value: string;
};

/**
 * Splits a string into plain text, inline `` `code` ``, and `**bold**` tokens.
 * Never produces HTML; unclosed markers remain literal text.
 */
export function tokenizeInlineMarkdown(input: string): InlineToken[] {
  const tokens: InlineToken[] = [];
  let cursor = 0;

  const pushText = (value: string) => {
    if (!value) return;
    const prev = tokens.at(-1);
    if (prev && prev.kind === "text") prev.value += value;
    else tokens.push({ kind: "text", value });
  };

  while (cursor < input.length) {
    const ch = input[cursor];

    if (ch === "`") {
      const end = input.indexOf("`", cursor + 1);
      if (end > cursor + 1) {
        tokens.push({ kind: "code", value: input.slice(cursor + 1, end) });
        cursor = end + 1;
        continue;
      }
      pushText(ch);
      cursor += 1;
      continue;
    }

    if (ch === "*" && input[cursor + 1] === "*") {
      const end = input.indexOf("**", cursor + 2);
      if (end > cursor + 2) {
        tokens.push({ kind: "bold", value: input.slice(cursor + 2, end) });
        cursor = end + 2;
        continue;
      }
      pushText("**");
      cursor += 2;
      continue;
    }

    const nextCode = input.indexOf("`", cursor);
    const nextBold = input.indexOf("**", cursor);
    let next = input.length;
    if (nextCode !== -1 && nextCode < next) next = nextCode;
    if (nextBold !== -1 && nextBold < next) next = nextBold;

    pushText(input.slice(cursor, next));
    cursor = next;
  }

  return tokens;
}

/**
 * Resolves an endpoint entry against optional record-level `defaults`.
 */
export function resolveEndpointChange(
  endpoint: ChangeEndpointInput,
  defaults?: ChangeDefaults,
): ResolvedChangeEndpoint {
  return {
    ...endpoint,
    type: endpoint.type ?? defaults?.type ?? "changed",
    compatibility:
      endpoint.compatibility ?? defaults?.compatibility ?? "compatible",
    before: endpoint.before ?? defaults?.before ?? "",
    after: endpoint.after ?? defaults?.after ?? "",
    clientAction: endpoint.clientAction ?? defaults?.clientAction ?? "",
  };
}

/**
 * Filters/partitions a change record's endpoints based on an explicit
 * single `operationId` or a set of `matchedOperationIds` (for alert cards).
 */
export function partitionMatchedEndpoints<T extends { operationId: string }>(
  endpoints: T[],
  options: {
    operationId?: string;
    matchedOperationIds?: string[];
  } = {},
): {
  visible: T[];
  all: T[];
  hiddenCount: number;
} {
  if (options.operationId) {
    const filtered = endpoints.filter(
      (e) => e.operationId === options.operationId,
    );
    return { visible: filtered, all: filtered, hiddenCount: 0 };
  }

  if (options.matchedOperationIds && options.matchedOperationIds.length > 0) {
    const matched = new Set(options.matchedOperationIds);
    const visible = endpoints.filter((e) => matched.has(e.operationId));
    if (visible.length > 0) {
      return {
        visible,
        all: endpoints,
        hiddenCount: endpoints.length - visible.length,
      };
    }
  }

  return { visible: endpoints, all: endpoints, hiddenCount: 0 };
}

export function formatUtcDate(timestamp: number): string {
  return new Date(timestamp).toISOString().slice(0, 10);
}
