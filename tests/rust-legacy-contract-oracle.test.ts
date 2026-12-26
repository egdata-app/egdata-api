import { readFileSync } from "node:fs";
import { describe, expect, it } from "vitest";
import { buildOpenApiDocument } from "../src/openapi/index.js";
import { buildV1OpenApiDocument } from "../src/openapi/v1.js";

const RUST_ONLY_V1_PATHS = [
  "/v1/technologies",
  "/v1/technologies/transitions",
  "/v1/builds/{id}/inspect",
  "/v1/offers/{id}/tech-audit",
  "/v1/offers/{id}/eneba",
  "/v1/offers/{id}/compatibility",
  "/v1/offers/{id}/dependencies",
  "/v1/sales/history",
  "/v1/radar",
  "/v1/hardware",
  "/v1/hardware/{id}",
  "/v1/hardware/{id}/offers",
  "/v1/hardware/{id}/items",
  "/v1/blog",
  "/v1/blog/sitemap.xml",
  "/v1/blog/{slug}",
  "/v1/play/pool",
  "/v1/play/daily",
  "/v1/play/image",
  "/v1/play/guess",
  "/v1/play/stats",
  "/v1/play/sync",
];

const RUST_ONLY_V1_TAGS = ["Blog", "Play"];

const RUST_ONLY_V1_SCHEMAS = [
  "BlogArticleGame",
  "BlogArticlePromotion",
  "BlogArticleSource",
  "BlogArticleSummary",
  "BlogArticle",
];

describe("the public Rust-generated documents preserve the Node origin contracts", () => {
  for (const [filename, build] of [
    ["egdata.openapi.json", buildOpenApiDocument],
    ["egdata.v1.openapi.json", buildV1OpenApiDocument],
  ] as const) {
    it(filename, () => {
      const published = readFileSync(new URL("../openapi/" + filename, import.meta.url), "utf8");
      if (filename === "egdata.v1.openapi.json") {
        const doc = JSON.parse(published) as {
          paths: Record<string, unknown>;
          tags: Array<{ name: string }>;
          components: { schemas: Record<string, unknown> };
        };
        for (const path of RUST_ONLY_V1_PATHS) {
          expect(doc.paths).toHaveProperty(path);
          delete doc.paths[path];
        }
        for (const tagName of RUST_ONLY_V1_TAGS) {
          expect(doc.tags.some((t) => t.name === tagName)).toBe(true);
        }
        doc.tags = doc.tags.filter((t) => !RUST_ONLY_V1_TAGS.includes(t.name));
        for (const schemaName of RUST_ONLY_V1_SCHEMAS) {
          expect(doc.components.schemas).toHaveProperty(schemaName);
          delete doc.components.schemas[schemaName];
        }
        expect(JSON.stringify(doc, null, 2)).toBe(JSON.stringify(build(), null, 2));
        return;
      }
      expect(published.trimEnd()).toBe(JSON.stringify(build(), null, 2));
    });
  }
});
