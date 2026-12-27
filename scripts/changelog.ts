import { mkdirSync, writeFileSync } from "node:fs";
import { dirname, resolve } from "node:path";
import {
  checkChanges,
  generatedOutputs,
  impact,
  type Assessment,
} from "./changelog/core.js";
import { baseOption, root, snapshot } from "./changelog/io.js";

const [command, ...args] = process.argv.slice(2);

try {
  const head = snapshot();
  if (command === "generate") {
    for (const [p, content] of generatedOutputs(head)) {
      mkdirSync(dirname(resolve(root, p)), { recursive: true });
      writeFileSync(resolve(root, p), content);
    }
    console.log(
      "Generated changelog, manifest, endpoint registry, and documentation histories.",
    );
  } else if (command === "check") {
    const baseCommit = baseOption(args);
    const base = snapshot(baseCommit);
    const { errors } = checkChanges(base, head, baseCommit);
    for (const [p, content] of generatedOutputs(head)) {
      if (head.get(p) !== content) {
        errors.push(
          `Stale generated output: ${p}; run pnpm changelog:generate`,
        );
      }
    }
    if (errors.length) throw new Error(errors.join("\n"));
    console.log("Strict endpoint changelog check passed (read-only).");
  } else if (command === "assess") {
    const baseCommit = baseOption(args);
    const result = impact(snapshot(baseCommit), head);
    const id = args.includes("--id")
      ? args[args.indexOf("--id") + 1]
      : "current";
    if (!id || !/^[a-z0-9]+(?:-[a-z0-9]+)*$/.test(id)) {
      throw new Error("Assessment ID must be kebab-case");
    }
    const existingRaw = head.get(`changes/assessments/${id}.json`);
    let existing: Partial<Assessment> = {};
    if (existingRaw) {
      try {
        existing = JSON.parse(existingRaw) as Partial<Assessment>;
      } catch {
        existing = {};
      }
    }
    const prevOps = new Map(
      (existing.operations ?? [])
        .filter((o) => !/TODO:/.test(o.reason))
        .map((o) => [o.endpoint, o]),
    );
    const prevFiles = new Map(
      (existing.unknownFiles ?? [])
        .filter((f) => !/TODO:/.test(f.reason))
        .map((f) => [f.file, f]),
    );
    const assessment: Assessment = {
      baseCommit,
      diffHash: result.diffHash,
      operations: result.candidates.map((endpoint) => {
        const prev = prevOps.get(endpoint);
        return (
          prev ?? {
            endpoint,
            impact: "none",
            reason: "TODO: explain concretely why public behavior is preserved",
            records: [],
          }
        );
      }),
      unknownFiles: result.unknown.map((file) => {
        const prev = prevFiles.get(file);
        return (
          prev ?? {
            file,
            reason:
              "TODO: classify this source file and enumerate affected operations",
            endpoints: [],
          }
        );
      }),
    };
    const p = resolve(root, "changes/assessments", `${id}.json`);
    mkdirSync(dirname(p), { recursive: true });
    writeFileSync(p, JSON.stringify(assessment, null, 2) + "\n");
    const todos =
      assessment.operations.filter((o) => /TODO:/.test(o.reason)).length +
      assessment.unknownFiles.filter((f) => /TODO:/.test(f.reason)).length;
    console.log(
      `Wrote ${p}; preserved ${prevOps.size + prevFiles.size} previous entries, ${todos} TODO remaining.`,
    );
  } else if (command === "new") {
    const id = args[0];
    if (!id || !/^[a-z0-9]+(?:-[a-z0-9]+)*$/.test(id)) {
      throw new Error(
        "Usage: pnpm changelog:new <unique-kebab-id> [--scope v1|legacy|all | <version:operationId> ...]",
      );
    }
    const registry = JSON.parse(head.get("changes/endpoints.json") ?? "[]");
    const scopeIdx = args.indexOf("--scope");
    let targets: Array<{
      apiVersion: string;
      operationId: string;
      method: string;
      path: string;
    }>;
    if (scopeIdx >= 0) {
      const scope = args[scopeIdx + 1];
      if (!scope || !["v1", "legacy", "all"].includes(scope)) {
        throw new Error("--scope must be one of: v1, legacy, all");
      }
      targets = registry.filter(
        (e: any) =>
          e.status === "active" &&
          (scope === "all" || e.apiVersion === scope),
      );
    } else {
      targets = args.slice(1).map((key) => {
        const e = registry.find(
          (e: any) => `${e.apiVersion}:${e.operationId}` === key,
        );
        if (!e) throw new Error(`Unknown endpoint: ${key}`);
        return e;
      });
    }
    if (!targets.length) throw new Error("Enumerate at least one operation");
    const useDefaults = targets.length > 1;
    const body = useDefaults
      ? {
          id,
          recordedDate: new Date().toISOString().slice(0, 10),
          title: "TODO: describe the public behavior change",
          defaults: {
            type: "changed",
            compatibility: "compatible",
            before: "TODO: concrete prior behavior",
            after: "TODO: concrete resulting behavior",
            clientAction: "None",
          },
          endpoints: targets.map((e) => ({
            apiVersion: e.apiVersion,
            operationId: e.operationId,
            method: e.method,
            path: e.path,
          })),
          verification: ["TODO: relevant test or contract check"],
        }
      : {
          id,
          recordedDate: new Date().toISOString().slice(0, 10),
          title: "TODO: describe the public behavior change",
          endpoints: targets.map((e) => ({
            apiVersion: e.apiVersion,
            operationId: e.operationId,
            method: e.method,
            path: e.path,
            type: "changed",
            compatibility: "compatible",
            before: "TODO: concrete prior behavior",
            after: "TODO: concrete resulting behavior",
            clientAction: "None",
          })),
          verification: ["TODO: relevant test or contract check"],
        };
    const p = resolve(root, `changes/records/${id}.json`);
    mkdirSync(dirname(p), { recursive: true });
    writeFileSync(p, JSON.stringify(body, null, 2) + "\n", { flag: "wx" });
    console.log(p);
  } else throw new Error("Expected new, generate, check, or assess");
} catch (error) {
  console.error(error instanceof Error ? error.message : error);
  process.exitCode = 1;
}
