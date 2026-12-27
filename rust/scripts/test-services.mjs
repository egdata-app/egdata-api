// Every run owns its Compose project, TLS identity, published loopback ports and data volumes.
import { spawn, spawnSync } from "node:child_process";
import { randomUUID } from "node:crypto";
import { chmodSync, mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

const cwd = fileURLToPath(new URL("../", import.meta.url));
const project = "egdata-tests-" + randomUUID();
const composeArgs = ["compose", "-p", project, "-f", "compose.tests.yaml"];
const args = process.argv.slice(2);
const hasRunIgnored = args.some((arg, index) => {
  if (arg === "--run-ignored") {
    return ["all", "ignored-only", "only"].includes(args[index + 1]);
  }
  return /^--run-ignored=(all|ignored-only|only)$/.test(arg);
});
const search =
  !args.length ||
  args.includes("--ignored") ||
  args.includes("--include-ignored") ||
  hasRunIgnored;
const withOrigin = Boolean(process.env.EGDATA_TEST_ORIGIN_IMAGE);
if (withOrigin) composeArgs.push("--profile", "origin");
if (search) composeArgs.push("--profile", "search");

const isLlvmCov = args[0] === "llvm-cov";
const REPORT_VALUE_FLAGS = new Set([
  "--failure-mode",
  "--ignore-filename-regex",
  "--fail-under-functions",
  "--fail-under-lines",
  "--fail-under-file-lines",
  "--fail-under-regions",
  "--fail-uncovered-lines",
  "--fail-uncovered-regions",
  "--fail-uncovered-functions",
  "--output-path",
  "--output-dir",
]);
const REPORT_BOOL_FLAGS = new Set([
  "--json",
  "--lcov",
  "--cobertura",
  "--codecov",
  "--text",
  "--html",
  "--summary-only",
  "--show-instantiations",
  "--show-missing-lines",
  "--skip-functions",
  "--include-build-script",
  "--no-cfg-coverage",
  "--no-cfg-coverage-nightly",
  "--doctests",
]);

function splitLlvmCovArgs(rawArgs) {
  const isNextest = rawArgs[0] === "nextest";
  const rest = isNextest ? rawArgs.slice(1) : rawArgs;
  const reportFlags = [];
  const testArgs = [];
  const buildArgs = [];
  let noReport = false;
  let afterSeparator = false;

  for (let i = 0; i < rest.length; i += 1) {
    const arg = rest[i];
    if (arg === "--") {
      afterSeparator = true;
      testArgs.push(arg);
      continue;
    }
    if (afterSeparator) {
      testArgs.push(arg);
      continue;
    }
    if (arg === "--no-report") {
      noReport = true;
      continue;
    }
    if (arg === "--locked" || arg === "--frozen" || arg === "--offline") {
      reportFlags.push(arg);
      testArgs.push(arg);
      buildArgs.push(arg);
      continue;
    }
    const eqIndex = arg.indexOf("=");
    const flagName = eqIndex >= 0 ? arg.slice(0, eqIndex) : arg;
    if (REPORT_VALUE_FLAGS.has(flagName)) {
      reportFlags.push(arg);
      if (eqIndex < 0 && i + 1 < rest.length) {
        reportFlags.push(rest[++i]);
      }
      continue;
    }
    if (REPORT_BOOL_FLAGS.has(flagName)) {
      reportFlags.push(arg);
      continue;
    }
    if (flagName === "--run-ignored") {
      testArgs.push(arg);
      if (eqIndex < 0 && i + 1 < rest.length) {
        testArgs.push(rest[++i]);
      }
      continue;
    }
    testArgs.push(arg);
    buildArgs.push(arg);
  }

  return { isNextest, reportFlags, testArgs, buildArgs, noReport };
}

function parseShowEnv(stdout) {
  const parsed = {};
  for (const line of stdout.split(/\r?\n/)) {
    const match = line.match(/^([A-Z0-9_]+)=(.*)$/);
    if (!match) continue;
    let value = match[2];
    if (
      (value.startsWith("'") && value.endsWith("'")) ||
      (value.startsWith('"') && value.endsWith('"'))
    ) {
      value = value.slice(1, -1);
    }
    parsed[match[1]] = value;
  }
  return parsed;
}

function compose(subArgs, capture = false) {
  const result = spawnSync("docker", [...composeArgs, ...subArgs], {
    cwd,
    encoding: "utf8",
    stdio: capture ? ["ignore", "pipe", "inherit"] : "inherit",
  });
  if (result.error) throw result.error;
  if (result.status !== 0)
    throw new Error("Docker Compose failed during " + subArgs[0]);
  return result.stdout?.trim();
}

function spawnTask(command, commandArgs, options, label) {
  const child = spawn(command, commandArgs, options);
  const done = new Promise((resolve, reject) => {
    child.once("error", reject);
    child.once("close", (code, signal) => {
      if (code === 0) resolve();
      else {
        reject(
          new Error(
            `${label} failed (code=${code ?? "null"}, signal=${signal ?? "none"})`,
          ),
        );
      }
    });
  });
  return { child, done };
}

function runSync(command, commandArgs, options, label) {
  const result = spawnSync(command, commandArgs, options);
  if (result.error) throw result.error;
  if (result.status !== 0) {
    throw new Error(`${label} failed (code=${result.status ?? "null"})`);
  }
}

const certDir = mkdtempSync(join(tmpdir(), "egdata-test-certs-"));
let dockerStarted = false;
try {
  let covEnv;
  let llvmPlan;
  if (isLlvmCov) {
    llvmPlan = splitLlvmCovArgs(args.slice(1));
    const llvmTargetDir =
      process.env.CARGO_TARGET_DIR || join(cwd, "target", "llvm-cov-target");
    const baseCovEnv = { ...process.env, CARGO_TARGET_DIR: llvmTargetDir };
    const showEnvResult = spawnSync("cargo", ["llvm-cov", "show-env"], {
      cwd,
      env: baseCovEnv,
      encoding: "utf8",
      stdio: ["ignore", "pipe", "inherit"],
    });
    if (showEnvResult.error) throw showEnvResult.error;
    if (showEnvResult.status !== 0) {
      throw new Error("cargo llvm-cov show-env failed");
    }
    covEnv = { ...parseShowEnv(showEnvResult.stdout), CARGO_TARGET_DIR: llvmTargetDir };
    runSync(
      "cargo",
      ["llvm-cov", "clean", "--profraw-only"],
      { cwd, env: { ...process.env, ...covEnv }, stdio: "inherit" },
      "cargo llvm-cov clean --profraw-only",
    );

    // Overlap container startup with instrumented test compilation.
    dockerStarted = true;
    const dockerTask = spawnTask(
      "docker",
      [...composeArgs, "up", "--wait", "--wait-timeout", "150", "-d"],
      { cwd, stdio: "inherit" },
      "Docker Compose up",
    );
    const compileArgs = llvmPlan.isNextest
      ? ["nextest", "run", "--no-run", ...llvmPlan.buildArgs]
      : ["test", "--no-run", ...llvmPlan.buildArgs];
    const buildTask = spawnTask(
      "cargo",
      compileArgs,
      { cwd, env: { ...process.env, ...covEnv }, stdio: "inherit" },
      `cargo ${compileArgs.slice(0, 2).join(" ")} --no-run`,
    );

    const stopOther = (other) => {
      if (other.child.exitCode === null && !other.child.killed) {
        other.child.kill("SIGTERM");
      }
    };
    const [dockerOutcome, buildOutcome] = await Promise.allSettled([
      dockerTask.done.catch((error) => {
        stopOther(buildTask);
        throw error;
      }),
      buildTask.done.catch((error) => {
        stopOther(dockerTask);
        throw error;
      }),
    ]);
    if (dockerOutcome.status === "rejected") {
      if (search) compose(["logs", "--tail", "12", "search"]);
      throw dockerOutcome.reason;
    }
    if (buildOutcome.status === "rejected") {
      throw buildOutcome.reason;
    }
  } else {
    dockerStarted = true;
    try {
      compose(["up", "--wait", "--wait-timeout", "150", "-d"]);
    } catch (error) {
      if (search) compose(["logs", "--tail", "12", "search"]);
      throw error;
    }
  }

  const address = (service, port) =>
    compose(["port", service, String(port)], true);
  let origin;
  if (withOrigin) {
    origin = "http://" + address("origin", 4000);
    const headers = { "x-egdata-origin-token": "fixture-origin-token" };
    const deadline = Date.now() + 45_000;
    let health;
    while (Date.now() < deadline) {
      try {
        health = await (
          await fetch(origin + "/v1/health", {
            headers,
            signal: AbortSignal.timeout(2000),
          })
        ).json();
        if (health.data?.status === "ok") break;
      } catch {
        // Startup includes TLS authentication and additive catalog indexes.
      }
      await new Promise((resolve) => setTimeout(resolve, 250));
    }
    if (health?.data?.status !== "ok") {
      compose(["logs", "--tail", "15", "origin"]);
      throw new Error(
        "Packaged origin failed its MongoDB and Redis health check",
      );
    }
    const denied = await fetch(origin + "/v1/health");
    if (denied.status !== 403)
      throw new Error("Packaged origin accepted an untrusted request");
    await denied.body?.cancel();
    console.log(
      "Packaged origin ready with X.509 MongoDB, Redis and Postgres; gateway authentication verified.",
    );
  }
  const copyCert = (name) => {
    const path = join(certDir, name);
    compose(["cp", "mongo:/tmp/egdata-certs/" + name, path]);
    chmodSync(path, 0o600);
    return path;
  };
  const env = {
    ...process.env,
    ...(covEnv ?? {}),
    EGDATA_TEST_MONGO: "mongodb://" + address("mongo", 27017),
    EGDATA_TEST_MONGO_CA: copyCert("ca.pem"),
    EGDATA_TEST_MONGO_CERT: copyCert("client.pem"),
    EGDATA_TEST_REDIS: "redis://" + address("redis", 6379),
    EGDATA_TEST_PG:
      "postgresql://egdata_test:egdata_test@" +
      address("postgres", 5432) +
      "/egdata_test",
  };
  if (search) env.EGDATA_TEST_OPENSEARCH = "http://" + address("search", 9200);

  if (isLlvmCov) {
    const runArgs = llvmPlan.isNextest
      ? ["nextest", "run", ...llvmPlan.testArgs]
      : ["test", ...llvmPlan.testArgs];
    const testResult = spawnSync("cargo", runArgs, {
      cwd,
      env,
      stdio: "inherit",
    });
    if (testResult.error) throw testResult.error;
    if (testResult.status !== 0) {
      process.exitCode = testResult.status ?? 1;
    } else if (!llvmPlan.noReport) {
      const reportResult = spawnSync(
        "cargo",
        ["llvm-cov", "report", ...llvmPlan.reportFlags],
        {
          cwd,
          env: { ...process.env, ...covEnv },
          stdio: "inherit",
        },
      );
      if (reportResult.error) throw reportResult.error;
      process.exitCode = reportResult.status ?? 1;
    }
  } else {
    const result = spawnSync(
      "cargo",
      args.length
        ? args
        : ["test", "--locked", "--workspace", "--", "--ignored"],
      { cwd, env, stdio: "inherit" },
    );
    if (result.error) throw result.error;
    process.exitCode = result.status ?? 1;
  }
} finally {
  try {
    if (dockerStarted) {
      compose(["down", "-v", "--remove-orphans"]);
    }
  } finally {
    rmSync(certDir, { recursive: true, force: true });
  }
}
