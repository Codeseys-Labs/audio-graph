// The real-session kit's offline tests (docs/ops/real-session-runbook.md), one
// command for a developer and for CI: `bun run test:kit`. They play and record
// nothing and launch no app.
//
// Running nothing must not pass. `node --test` exits 0 for a pattern that
// matches no file, and counts a file that declares no test as one passing test.
// The files are therefore listed here, and both summaries are read back. Every
// test runs on Windows, so a skip there means a tool is missing and fails too.
import { spawnSync } from "node:child_process";
import { mkdtempSync, readdirSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, relative } from "node:path";
import { fileURLToPath } from "node:url";

const scripts = fileURLToPath(new URL("./", import.meta.url));
const root = join(scripts, "..");
const noSkips = process.platform === "win32";
const failures = [];

function nodeTests() {
  const files = readdirSync(scripts)
    .filter((name) => /^real-session-.*\.test\.mjs$/.test(name))
    .sort()
    .map((name) => relative(root, join(scripts, name)));
  if (files.length === 0) return failures.push("node_no_test_files");

  const dir = mkdtempSync(join(tmpdir(), "ag-kit-tests-"));
  const tap = join(dir, "summary.tap");
  try {
    const run = spawnSync(
      process.execPath,
      [
        "--test",
        "--test-reporter=spec",
        "--test-reporter-destination=stdout",
        "--test-reporter=tap",
        `--test-reporter-destination=${tap}`,
        ...files,
      ],
      { cwd: root, stdio: "inherit" },
    );
    if (run.status !== 0) failures.push("node_tests_failed");

    let report = "";
    try {
      report = readFileSync(tap, "utf8");
    } catch {
      return failures.push("node_summary_missing");
    }
    const count = (name) =>
      Number(report.match(new RegExp(`^# ${name} (\\d+)`, "m"))?.[1] ?? 0);
    const [tests, passed, skipped, todo] = [
      "tests",
      "pass",
      "skipped",
      "todo",
    ].map(count);
    console.log(
      `kit node: files=${files.length} tests=${tests} passed=${passed} failed=${count("fail")} cancelled=${count("cancelled")} skipped=${skipped} todo=${todo}`,
    );
    if (passed === 0) failures.push("node_no_test_ran");
    // A top-level entry named after a file is that file declaring no test.
    if (/^ok \d+ - .*\.test\.mjs$/m.test(report))
      failures.push("node_file_without_tests");
    if (noSkips && skipped + todo > 0) failures.push("node_tests_skipped");
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}

function pythonTests() {
  // The same floor and search order as the Node tests that start Python.
  const python = ["python3", "python", "py"].find(
    (command) =>
      spawnSync(command, [
        "-I",
        "-S",
        "-c",
        "import sys; sys.exit(sys.version_info < (3, 10))",
      ]).status === 0,
  );
  if (!python) return failures.push("python_unavailable");

  const run = spawnSync(python, ["-B", join("scripts", "test-notes-fixture.py")], {
    cwd: root,
    encoding: "utf8",
  });
  process.stdout.write(run.stdout ?? "");
  process.stderr.write(run.stderr ?? "");
  if (run.status !== 0) failures.push("python_tests_failed");

  // unittest's own summary: "Ran N tests in …", then "OK (skipped=K)".
  const tests = Number(run.stderr?.match(/^Ran (\d+) tests? in /m)?.[1] ?? 0);
  const skipped = Number(
    run.stderr?.match(/^(?:OK|FAILED) \(.*?\bskipped=(\d+)/m)?.[1] ?? 0,
  );
  console.log(`kit python: tests=${tests} skipped=${skipped}`);
  if (tests - skipped <= 0) failures.push("python_no_test_ran");
  if (noSkips && skipped > 0) failures.push("python_tests_skipped");
}

nodeTests();
pythonTests();

if (failures.length > 0) {
  console.error(`kit tests failed: ${failures.join(", ")}`);
  process.exit(1);
}
