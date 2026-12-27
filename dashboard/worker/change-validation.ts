import schema from "../../changes/record.schema.json";

export type ChangeEndpointType =
  | "added"
  | "changed"
  | "fixed"
  | "deprecated"
  | "removed"
  | "security";

export type ChangeCompatibility = "compatible" | "breaking";

export type ChangeHttpMethod =
  | "GET"
  | "HEAD"
  | "POST"
  | "PUT"
  | "PATCH"
  | "DELETE"
  | "OPTIONS";

export type ChangeRecordDefaults = {
  type?: ChangeEndpointType;
  compatibility?: ChangeCompatibility;
  before?: string;
  after?: string;
  clientAction?: string;
};

export type ChangeRecordEndpointBase = {
  apiVersion: "legacy" | "v1";
  operationId: string;
  method: ChangeHttpMethod;
  path: string;
  schemaFields?: string[];
  replaces?: string;
  replacement?: string | null;
};

export type ChangeRecordEndpoint = ChangeRecordEndpointBase &
  ChangeRecordDefaults;

export type ResolvedChangeRecordEndpoint = ChangeRecordEndpointBase & {
  type: ChangeEndpointType;
  compatibility: ChangeCompatibility;
  before: string;
  after: string;
  clientAction: string;
};

export type ChangeRecord = {
  id: string;
  recordedDate: string;
  title: string;
  corrects?: string;
  verification: string[];
  defaults?: ChangeRecordDefaults;
  endpoints: ChangeRecordEndpoint[];
};

export type ResolvedChangeRecord = Omit<
  ChangeRecord,
  "defaults" | "endpoints"
> & {
  endpoints: ResolvedChangeRecordEndpoint[];
};

const VALID_ENDPOINT_TYPES = new Set<string>([
  "added",
  "changed",
  "fixed",
  "deprecated",
  "removed",
  "security",
]);

const VALID_COMPATIBILITIES = new Set<string>(["compatible", "breaking"]);

type Rule = {
  type?: string | string[];
  enum?: unknown[];
  pattern?: string;
  minLength?: number;
  maxLength?: number;
  format?: string;
  minItems?: number;
  uniqueItems?: boolean;
  items?: Rule;
  required?: string[];
  additionalProperties?: boolean;
  properties?: Record<string, Rule>;
};

function mergeEndpointDefaults(
  defaults: ChangeRecordDefaults | undefined,
  endpoint: ChangeRecordEndpoint,
): ResolvedChangeRecordEndpoint {
  const merged = {
    ...(defaults ?? {}),
    ...endpoint,
  };
  if (
    typeof merged.type !== "string" ||
    !VALID_ENDPOINT_TYPES.has(merged.type)
  ) {
    throw new Error("Invalid record.endpoints[].type");
  }
  if (
    typeof merged.compatibility !== "string" ||
    !VALID_COMPATIBILITIES.has(merged.compatibility)
  ) {
    throw new Error("Invalid record.endpoints[].compatibility");
  }
  if (typeof merged.before !== "string" || merged.before.trim().length < 8) {
    throw new Error("Invalid record.endpoints[].before");
  }
  if (typeof merged.after !== "string" || merged.after.trim().length < 8) {
    throw new Error("Invalid record.endpoints[].after");
  }
  if (
    typeof merged.clientAction !== "string" ||
    merged.clientAction.trim().length < 4
  ) {
    throw new Error("Invalid record.endpoints[].clientAction");
  }
  if (
    merged.compatibility === "breaking" &&
    /^(none|n\/a|no action)[.!]?$/i.test(merged.clientAction.trim())
  ) {
    throw new Error("Migration instructions required");
  }
  if (merged.path === "/graphql" && !merged.schemaFields?.length) {
    throw new Error("GraphQL schema fields required");
  }
  if (merged.type === "removed" && !Object.hasOwn(merged, "replacement")) {
    throw new Error("Removal replacement required");
  }
  return merged as ResolvedChangeRecordEndpoint;
}

/** Expand top-level `defaults` onto every endpoint and omit `defaults` from the copy. */
export function resolveChangeRecord(
  record: ChangeRecord,
): ResolvedChangeRecord {
  const { defaults, endpoints, ...rest } = record;
  return {
    ...rest,
    endpoints: endpoints.map((e) => mergeEndpointDefaults(defaults, e)),
  };
}

// Interprets the checked-in schema without eval/new Function (Workers forbid it).
// Only the draft-07 keywords used by our schema are supported; reject unknown keywords.
export function validateChangeRecord(value: unknown): ChangeRecord {
  function check(rule: Rule, value: unknown, path: string) {
    const supported = new Set([
      "$schema",
      "$id",
      "type",
      "additionalProperties",
      "required",
      "properties",
      "enum",
      "pattern",
      "minLength",
      "maxLength",
      "format",
      "minItems",
      "uniqueItems",
      "items",
    ]);
    for (const key of Object.keys(rule)) {
      if (!supported.has(key)) {
        throw new Error(`Unsupported schema keyword: ${key}`);
      }
    }
    const types = Array.isArray(rule.type)
      ? rule.type
      : rule.type
        ? [rule.type]
        : [];
    const type =
      value === null ? "null" : Array.isArray(value) ? "array" : typeof value;
    if (types.length && !types.includes(type)) {
      throw new Error(`Invalid ${path}`);
    }
    if (rule.enum && !rule.enum.includes(value)) {
      throw new Error(`Invalid ${path}`);
    }
    if (typeof value === "string") {
      if (
        value.trim().length < (rule.minLength ?? 0) ||
        value.length > (rule.maxLength ?? Infinity) ||
        (rule.pattern && !new RegExp(rule.pattern).test(value)) ||
        value.includes("TODO:")
      ) {
        throw new Error(`Invalid ${path}`);
      }
      if (
        rule.format === "date" &&
        (!/^\d{4}-\d{2}-\d{2}$/.test(value) ||
          !Number.isFinite(Date.parse(value)) ||
          new Date(value).toISOString().slice(0, 10) !== value)
      ) {
        throw new Error(`Invalid date ${path}`);
      }
    }
    if (Array.isArray(value)) {
      if (
        value.length < (rule.minItems ?? 0) ||
        (rule.uniqueItems &&
          new Set(value.map((v) => JSON.stringify(v))).size !== value.length)
      ) {
        throw new Error(`Invalid ${path}`);
      }
      for (const v of value) if (rule.items) check(rule.items, v, `${path}[]`);
    } else if (value && typeof value === "object") {
      const fields = value as Record<string, unknown>;
      for (const key of rule.required ?? []) {
        if (!Object.hasOwn(fields, key)) {
          throw new Error(`Missing ${path}.${key}`);
        }
      }
      for (const [key, v] of Object.entries(fields)) {
        if (rule.additionalProperties === false && !rule.properties?.[key]) {
          throw new Error(`Unknown ${path}.${key}`);
        }
        if (rule.properties?.[key]) {
          check(rule.properties[key], v, `${path}.${key}`);
        }
      }
    }
  }
  check(schema, value, "record");
  const record = value as ChangeRecord;
  const seen = new Set<string>();
  for (const e of record.endpoints) {
    const key = `${e.apiVersion}:${e.operationId}`;
    if (seen.has(key)) throw new Error("Duplicate operation");
    seen.add(key);
    mergeEndpointDefaults(record.defaults, e);
  }
  return record;
}

export function canonicalJson(value: unknown): string {
  return JSON.stringify(value, (_key, val) =>
    val && typeof val === "object" && !Array.isArray(val)
      ? Object.fromEntries(
          Object.keys(val)
            .sort()
            .map((key) => [key, val[key]]),
        )
      : val,
  );
}
