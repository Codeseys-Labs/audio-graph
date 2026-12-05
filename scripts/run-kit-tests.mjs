// The real-session kit's offline tests (docs/ops/real-session-runbook.md), one
// command for a developer and for CI: `bun run test:kit`. They play and record
// nothing and launch no app.
//
// Running nothing must not pass. A pattern that matches no file is a clean run
// for `node --test`, a file that declares no test or only an empty suite does
// not change that, and a skipped suite is missing from the skip total. So the
// files are listed here and every result is counted against its file. Every test
// runs on Windows, so a skip there means a tool is missing and fails too.
import { spawnSync } from "node:child_process";
import { readdirSync } from "node:fs";
import { basename, join } from "node:path";
import { run } from "node:test";
import { spec } from "node:test/reporters";
import { fileURLToPath } from "node:url";

const scripts = fileURLToPath(new URL("./", import.meta.url));
const root = join(scripts, "..");
const noSkips = process.platform === "win32";
const failures = new Set();

async function nodeTests() {
  const files = readdirSync(scripts)
    .filter((name) => /^real-session-.*\.test\.mjs$/.test(name))
    .sort()
    .map((name) => join(scripts, name));
  if (files.length === 0) return failures.add("node_no_test_files");

  // Tests that ran, by file name.
  const ran = new Map(files.map((file) => [basename(file), 0]));
  const count = { passed: 0, failed: 0, skipped: 0, todo: 0 };
  let skippedSuites = 0;
  const record = (outcome) => (event) => {
    const suite = event.details?.type === "suite";
    const skipped = event.skip !== undefined;
    const todo = event.todo !== undefined;
    if (outcome === "failed" && !todo) failures.add("node_tests_failed");
    if (suite) {
      if (skipped || todo) skippedSuites += 1;
      return;
    }
    // Node reports a file that declares nothing as one test named after it.
    const file = event.file && basename(event.file);
    if (event.nesting === 0 && basename(event.name) === file) return;
    count[skipped ? "skipped" : todo ? "todo" : outcome] += 1;
    if (!skipped && ran.has(file)) ran.set(file, ran.get(file) + 1);
  };
  const stream = run({ files, cwd: root, concurrency: true });
  stream.on("test:pass", record("passed"));
  stream.on("test:fail", record("failed"));
  for await (const chunk of stream.compose(spec)) process.stdout.write(chunk);

  console.log(
    `kit node: files=${files.length} passed=${count.passed} failed=${count.failed} skipped=${count.skipped} todo=${count.todo} skipped_suites=${skippedSuites}`,
  );
  if (count.passed === 0) failures.add("node_no_test_ran");
  const idle = [...ran].filter(([, tests]) => tests === 0);
  for (const [file] of idle) console.error(`no test ran in ${file}`);
  if (idle.length > 0) failures.add("node_file_without_tests");
  if (noSkips && count.skipped + count.todo + skippedSuites > 0)
    failures.add("node_tests_skipped");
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
  if (!python) return failures.add("python_unavailable");

  const result = spawnSync(python, ["-B", join(scripts, "test-notes-fixture.py")], {
    cwd: root,
    encoding: "utf8",
  });
  process.stdout.write(result.stdout ?? "");
  process.stderr.write(result.stderr ?? "");
  if (result.status !== 0) failures.add("python_tests_failed");

  // unittest's own summary: "Ran N tests in …", then "OK (skipped=K)".
  const tests = Number(result.stderr?.match(/^Ran (\d+) tests? in /m)?.[1] ?? 0);
  const skipped = Number(
    result.stderr?.match(/^(?:OK|FAILED) \(.*?\bskipped=(\d+)/m)?.[1] ?? 0,
  );
  console.log(`kit python: tests=${tests} skipped=${skipped}`);
  if (tests - skipped <= 0) failures.add("python_no_test_ran");
  if (noSkips && skipped > 0) failures.add("python_tests_skipped");
}

await nodeTests();
pythonTests();

if (failures.size > 0) {
  console.error(`kit tests failed: ${[...failures].join(", ")}`);
  process.exit(1);
}
