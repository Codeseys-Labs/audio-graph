// Offline tests for the run kit's reading of the projection job lines: why a
// Notes or Graph job failed (#614) and what each job spent (#613), and the lane
// the failure lines name. The kit's own code is extracted from the runbook and
// run on synthetic logs. Nothing is played, recorded or launched.
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";

const text = (path) => readFileSync(new URL(path, import.meta.url), "utf8").replaceAll("\r\n", "\n");
const runbook = text("../docs/ops/real-session-runbook.md");
const block = (name) => runbook.match(new RegExp(`<!-- kit: ${name.replaceAll(".", "\\.")} -->\\n\`{3}\\w+\\n([\\s\\S]*?)\\n\`{3}\\n`))[1];
const scanner = block("logscan.ts");
const summarizer = block("summarize.ts");
const canary = "synthetic-private-CANARY";

function dirFor(t) {
    const dir = mkdtempSync(join(tmpdir(), "ag-job-lines-"));
    t.after(() => rmSync(dir, { recursive: true, force: true }));
    return dir;
}
function bun(args) {
    const output = spawnSync("bun", args, { encoding: "utf8", timeout: 60000 });
    assert.equal(output.status, 0, output.error?.message ?? output.stderr);
    return JSON.parse(output.stdout);
}
const stamp = "2026-01-01 00:00:00.000";
const since = new Date(stamp.replace(" ", "T")).getTime();
const line = (message, level = "INFO", target = "audio_graph::speech") => `[${stamp} ${level.padEnd(5)} ${target}] ${message}`;
const warn = (message) => line(message, "WARN");
/** Scan `lines` as the app's log in a fresh data root. */
function scan(t, lines) {
    const dir = dirFor(t);
    const script = join(dir, "logscan.ts");
    writeFileSync(script, scanner);
    mkdirSync(join(dir, "data", "logs"), { recursive: true });
    writeFileSync(join(dir, "data", "logs", "audio-graph.log"), [line("synthetic heartbeat"), ...lines].join("\n"));
    return bun([script, join(dir, "data"), String(since)]);
}
function summarize(t, live) {
    const dir = dirFor(t);
    const script = join(dir, "summarize.ts");
    writeFileSync(script, summarizer);
    mkdirSync(join(dir, "evidence"));
    writeFileSync(join(dir, "evidence", "metrics.jsonl"), "");
    if (live !== null) writeFileSync(join(dir, "evidence", "log-live.json"), JSON.stringify(live));
    return bun([script, dir]);
}

// The three lines as #727's tests write them, and their Graph forms.
const generation = (lane = "notes", over = {}) => "Projection job generation failed " + fields({
    lane, error_code: "repair_exhausted", phase: "repair", provider_code: "none", status_class: "none", ...over });
const apply = (lane = "notes", over = {}) => "Projection job apply failed " + fields({
    lane, error_code: "patch_apply_failed", apply_cause: "missing_note", operation: "invalidate_note", ...over });
const tokens = (lane = "notes", over = {}) => "projection.job_tokens " + fields({
    lane, outcome: "accepted", calls: 2, repair_calls: 1, usage_reports: 2, input_tokens: 1900, output_tokens: 100,
    total_tokens: 2000, cached_input_tokens: "unknown", ...over });
function fields(record) {
    return Object.entries(record).map(([name, value]) => `${name}=${value}`).join(" ");
}

test("the literal lines of both lanes are the ones read", (t) => {
    const report = scan(t, [
        warn("Projection job generation failed lane=notes error_code=repair_exhausted phase=repair provider_code=none status_class=none"),
        line("projection.job_tokens lane=notes outcome=generation_failed calls=2 repair_calls=1 usage_reports=2 input_tokens=1900 output_tokens=100 total_tokens=2000 cached_input_tokens=unknown"),
        warn("Projection job apply failed lane=notes error_code=patch_apply_failed apply_cause=missing_note operation=invalidate_note"),
        line("projection.job_tokens lane=notes outcome=apply_failed calls=0 repair_calls=0 usage_reports=0 input_tokens=unknown output_tokens=unknown total_tokens=unknown cached_input_tokens=unknown"),
        warn("Projection job generation failed lane=graph error_code=provider_call_failed phase=draft provider_code=rate_limited status_class=client_error"),
        warn("Projection job apply failed lane=graph error_code=save_graph_failed apply_cause=none operation=none"),
        line("projection.job_tokens lane=graph outcome=accepted calls=1 repair_calls=0 usage_reports=1 input_tokens=7 output_tokens=3 total_tokens=10 cached_input_tokens=0"),
    ]).projectionJobs;
    assert.deepEqual(report.lines, { generation: 2, apply: 2, tokens: 3 });
    assert.deepEqual(report.findings, []);
    assert.deepEqual(report.lanes.notes.generationFailures,
        [{ error_code: "repair_exhausted", phase: "repair", provider_code: "none", status_class: "none", count: 1 }]);
    assert.deepEqual(report.lanes.graph.generationFailures,
        [{ error_code: "provider_call_failed", phase: "draft", provider_code: "rate_limited", status_class: "client_error", count: 1 }]);
    assert.deepEqual(report.lanes.notes.applyFailures,
        [{ error_code: "patch_apply_failed", apply_cause: "missing_note", operation: "invalidate_note", count: 1 }]);
    assert.deepEqual(report.lanes.graph.applyFailures,
        [{ error_code: "save_graph_failed", apply_cause: "none", operation: "none", count: 1 }]);
    const notes = report.lanes.notes.jobs;
    assert.deepEqual([notes.lines, notes.calls, notes.repair_calls, notes.usage_reports], [2, 2, 1, 2]);
    assert.deepEqual(notes.byOutcome, { accepted: 0, superseded: 0, stale_before_prompt: 0, stale_at_apply: 0, generation_failed: 1, apply_failed: 1, unfinished: 0 });
    // The job without a count is counted beside the sum, not added as zero.
    assert.deepEqual(notes.tokens.input_tokens, { sum: 1900, knownJobs: 1, unknownJobs: 1 });
    assert.deepEqual(notes.tokens.cached_input_tokens, { sum: null, knownJobs: 0, unknownJobs: 2 });
    const graph = report.lanes.graph.jobs;
    assert.deepEqual(graph.tokens.total_tokens, { sum: 10, knownJobs: 1, unknownJobs: 0 });
    // A reported zero is a count.
    assert.deepEqual(graph.tokens.cached_input_tokens, { sum: 0, knownJobs: 1, unknownJobs: 0 });
});

test("equal failures are counted together and sums run over every job with a count", (t) => {
    const report = scan(t, [warn(generation()), warn(generation()), warn(generation("notes", { phase: "draft" })),
        line(tokens()), line(tokens()), line(tokens("notes", { input_tokens: "unknown", total_tokens: 5 }))]).projectionJobs;
    assert.deepEqual(report.lanes.notes.generationFailures.map((row) => [row.phase, row.count]), [["draft", 1], ["repair", 2]]);
    const { tokens: sums } = report.lanes.notes.jobs;
    assert.deepEqual(sums.input_tokens, { sum: 3800, knownJobs: 2, unknownJobs: 1 });
    assert.deepEqual(sums.total_tokens, { sum: 4005, knownJobs: 3, unknownJobs: 0 });
    // The other lane ran nothing that was logged: not measured.
    assert.deepEqual([report.lanes.graph.jobs, report.lanes.graph.generationFailures], [null, []]);
});

// The closed sets as the scan lists them.
const list = (name) => {
    const body = scanner.match(new RegExp(`\\nconst ${name} = \\[([\\s\\S]*?)\\];\\n`))[1];
    return [...body.matchAll(/"([a-z_]+)"/g)].map((m) => m[1]);
};
const sets = [
    ["generation", generation, "error_code", list("GENERATION_CAUSES"), 16],
    ["generation", generation, "phase", list("CALL_PHASES"), 3],
    ["generation", generation, "provider_code", list("PROVIDER_CODES"), 18],
    ["generation", generation, "status_class", list("STATUS_CLASSES"), 4],
    ["apply", apply, "error_code", list("APPLY_CODES"), 15],
    ["apply", apply, "apply_cause", list("APPLY_CAUSES"), 20],
    ["apply", apply, "operation", list("APPLY_OPERATIONS"), 14],
    ["tokens", tokens, "outcome", list("JOB_OUTCOMES"), 7],
];
const build = { generation, apply, tokens };

test("every listed value of every closed set is read", (t) => {
    const lines = sets.flatMap(([, make, field, values, size]) => {
        assert.equal(values.length, size, field);
        return values.map((value) => warn(make("graph", { [field]: value })));
    });
    const report = scan(t, lines).projectionJobs;
    assert.deepEqual(report.findings, []);
    assert.equal(Object.values(report.lines).reduce((s, n) => s + n, 0), lines.length);
});

test("one unlisted value of each closed set is a finding and nothing of the line is counted", (t) => {
    const cases = [...sets.map(([name, , field]) => [name, field, "synthetic_unlisted"]),
        // stale_basis is a code elsewhere and never one of these.
        ["generation", "error_code", "stale_basis"], ["apply", "apply_cause", "stale_basis"],
        ["generation", "lane", "audio"], ["apply", "lane", "audio"], ["tokens", "lane", "audio"],
        ...["calls", "repair_calls", "usage_reports"].flatMap((field) => [["tokens", field, "unknown"], ["tokens", field, "-1"]]),
        ...["input_tokens", "output_tokens", "total_tokens", "cached_input_tokens"].flatMap((field) =>
            [["tokens", field, "1.5"], ["tokens", field, "007"], ["tokens", field, canary]])];
    for (const [name, field, value] of cases) {
        const report = scan(t, [warn(build[name]("notes", { [field]: value }))]).projectionJobs;
        const lane = field === "lane" ? "unknown" : "notes";
        assert.deepEqual(report.findings, [{ line: name, lane, finding: "unlisted_value", field, count: 1 }], `${name} ${field}=${value}`);
        assert.deepEqual(report.lanes.notes, { generationFailures: [], applyFailures: [], jobs: null }, `${name} ${field}`);
        assert.doesNotMatch(JSON.stringify(report), /synthetic|CANARY|audio|stale_basis|1\.5|007/);
    }
});

test("a missing, moved or added field is its own finding", (t) => {
    const drop = (message, field) => message.replace(new RegExp(` ${field}=\\S+`), "");
    const swap = (message) => message.replace(/ (phase=\S+) (provider_code=\S+)/, " $2 $1");
    const cases = [
        [drop(generation(), "status_class"), "generation", "notes", "missing_field", "status_class"],
        [drop(apply("graph"), "operation"), "apply", "graph", "missing_field", "operation"],
        [drop(tokens(), "usage_reports"), "tokens", "notes", "missing_field", "usage_reports"],
        [drop(tokens(), "lane"), "tokens", "unknown", "missing_field", "lane"],
        // The forms an older build writes.
        ["Projection job generation failed lane=notes", "generation", "notes", "missing_field", "error_code"],
        ["Projection job apply failed lane=graph error_code=patch_apply_failed", "apply", "graph", "missing_field", "apply_cause"],
        ["Projection job generation failed kind=Notes", "generation", "unknown", "missing_field", "lane"],
        ["Projection job generation failed", "generation", "unknown", "missing_field", "lane"],
        [swap(generation()), "generation", "notes", "field_order", "phase"],
        [`${generation()} detail=${canary}`, "generation", "notes", "unexpected_text", "none"],
        [`${apply()} ${canary}`, "apply", "notes", "unexpected_text", "none"],
        [`${tokens()} calls=2`, "tokens", "notes", "unexpected_text", "none"],
        [`${tokens()} `, "tokens", "notes", "unexpected_text", "none"],
        [tokens().replace("projection.job_tokens ", "projection.job_tokens: "), "tokens", "notes", "unexpected_text", "none"],
    ];
    for (const [message, name, lane, finding, field] of cases) {
        const report = scan(t, [warn(message)]).projectionJobs;
        assert.deepEqual(report.findings, [{ line: name, lane, finding, field, count: 1 }], message);
        assert.deepEqual([report.lines[name], report.lanes.notes.jobs, report.lanes.graph.jobs], [1, null, null], message);
        assert.deepEqual([report.lanes.notes.applyFailures, report.lanes.graph.applyFailures], [[], []], message);
        assert.doesNotMatch(JSON.stringify(report), /CANARY|detail/, message);
    }
});

test("the summary says whether the lines and the token lines could be read", (t) => {
    const read = (lines) => summarize(t, scan(t, lines)).projectionJobs;
    const good = read([warn(generation()), line(tokens())]);
    assert.deepEqual([good.format, good.tokens, good.jobsInLog], ["pass", "pass", true]);
    assert.equal(good.lanes.notes.jobs.lines, 1);
    // An older build: jobs ran and failed, and no job_tokens line was written.
    const older = read([warn("Projection job generation failed lane=notes"),
        line("Projection job applied job_id=1 kind=Graph outcome=Accepted")]);
    assert.deepEqual([older.format, older.tokens, older.jobsInLog], ["fail", "not_testable", true]);
    assert.deepEqual([older.lanes.notes.jobs, older.lanes.graph.jobs], [null, null]);
    // Jobs that all went well under an older build: nothing to read, not a pass.
    const quiet = read([line("Projection job applied job_id=1 kind=Graph outcome=Accepted")]);
    assert.deepEqual([quiet.format, quiet.tokens, quiet.jobsInLog], ["not_testable", "not_testable", true]);
    const none = read([]);
    assert.deepEqual([none.format, none.tokens, none.jobsInLog], ["not_testable", "not_testable", false]);
    // A bad token line fails the token part; a bad failure line does not.
    assert.deepEqual([read([line(tokens("notes", { outcome: "done" }))]).format, read([line(tokens("notes", { outcome: "done" }))]).tokens], ["fail", "fail"]);
    const badFailure = read([warn(apply("notes", { operation: "drop" })), line(tokens())]);
    assert.deepEqual([badFailure.format, badFailure.tokens], ["fail", "pass"]);
    // Without a counted log there is nothing to report.
    assert.equal(summarize(t, { unavailable: "no_run_log_file" }).projectionJobs, null);
    assert.equal(summarize(t, null).projectionJobs, null);
});

test("a job whose worker unwound is read as unfinished", (t) => {
    const report = scan(t, [line("projection.job_tokens lane=notes outcome=unfinished calls=1 repair_calls=0 usage_reports=0 input_tokens=unknown output_tokens=unknown total_tokens=unknown cached_input_tokens=unknown")]).projectionJobs;
    assert.deepEqual(report.findings, []);
    const { jobs } = report.lanes.notes;
    assert.deepEqual([jobs.lines, jobs.calls, jobs.byOutcome.unfinished], [1, 1, 1]);
});

// ── The lane a failure line names ──────────────────────────────────────────
test("the failure lines the source writes are filed under their lane", (t) => {
    const speech = text("../src-tauri/src/speech/mod.rs");
    const formats = [...speech.matchAll(/"(Projection job (?:apply|generation) failed [^"\n]*)",\n/g)].map((m) => m[1]);
    assert.equal(formats.length, 2, "the two failure lines of run_projection_job");
    for (const [lane, kind] of [["notes", "Notes"], ["graph", "Graph"]]) {
        // The first placeholder of each line is its lane.
        const written = formats.map((format) => format.replace("{}", lane).replace(/\{\w*\}/g, "value"));
        const report = scan(t, written.map(warn));
        assert.deepEqual(Object.keys(report.projectionProblemsBefore).sort().map((key) => key.split(" error_code=")[0]),
            [`projection_apply_failed kind=${kind}`, `projection_generation_failed kind=${kind}`], lane);
        assert.deepEqual(Object.keys(report.problems).filter((key) => !key.endsWith(` kind=${kind}`)), [], lane);
    }
});

// ── The closed sets are the product's ──────────────────────────────────────
const same = (listed, source, what) => assert.deepEqual([...listed].sort(), [...new Set(source)].sort(), what);
const between = (source, from, to) => {
    const start = source.indexOf(from);
    assert.notEqual(start, -1, from);
    const end = source.indexOf(to, start + from.length);
    assert.notEqual(end, -1, to);
    return source.slice(start, end);
};
const strings = (source) => [...source.matchAll(/"([a-z][a-z_]*)"/g)].map((m) => m[1]);

test("the provider codes, status classes and apply codes are the source's", () => {
    const diagnostic = text("../src-tauri/crates/ipc-contract/src/runtime_diagnostic.rs");
    same(list("PROVIDER_CODES"), [...strings(between(diagnostic, "pub enum RuntimeErrorCode =>", "\n    }\n")), "credential_store", "none"], "provider codes");
    same(list("STATUS_CLASSES"), [...strings(between(diagnostic, "pub enum RuntimeStatusClass =>", "\n    }\n")), "none"], "status classes");
    const speech = text("../src-tauri/src/speech/mod.rs");
    const arms = between(speech, "let error_code = match &error {", "log::warn!(");
    // "none" there belongs to the cause and the operation, never to the code.
    same(list("APPLY_CODES"), strings(arms).filter((code) => code !== "none"), "apply codes");
});

// The causes, outcomes and line formats come from the app change that writes
// them. A source without that change writes no job_tokens line to be read.
test("the causes, outcomes and line formats are the source's", () => {
    const speech = text("../src-tauri/src/speech/mod.rs");
    const path = new URL("../src-tauri/src/llm/projection_job_log.rs", import.meta.url);
    if (!existsSync(path)) {
        assert.doesNotMatch(speech, /job_tokens/);
        return;
    }
    const log = text("../src-tauri/src/llm/projection_job_log.rs");
    // The strings `code()` returns in one type's impl block.
    const codes = (type) => strings(between(`${between(log, `impl ${type} {`, "\n}\n")}\n`, "fn code(", "\n    }\n"));
    same(list("GENERATION_CAUSES"), codes("ProjectionGenerationCause").filter((code) => code !== "stale_basis"), "generation causes");
    same(list("JOB_OUTCOMES"), codes("ProjectionJobOutcome"), "outcomes");
    same(list("CALL_PHASES"), [...codes("ProjectionCallPhase"), "none"], "phases");
    const projections = text("../src-tauri/src/projections.rs");
    const causeArms = between(projections, "pub fn log_cause(&self)", "pub fn rejected_operation(");
    // The other strings in that function are the patterns it matches on.
    const logged = [...causeArms.matchAll(/(?:=>|=> \{)\s*"([a-z_]+)"/g)].map((m) => m[1]);
    same(list("APPLY_CAUSES"), [...logged.filter((code) => code !== "stale_basis"), "none"], "apply causes");
    const operations = between(projections, "const APPLY_ERROR_OPERATIONS", "];");
    const fixed = between(projections, "pub fn rejected_operation(", "\n    }\n}\n");
    same(list("APPLY_OPERATIONS"), [...strings(operations), ...strings(fixed)], "operations");
    // The field names, in order.
    const names = (format) => [...format.matchAll(/([a-z_]+)=/g)].map((m) => m[1]);
    const rules = (make) => names(make());
    const display = (of) => between(log, `impl fmt::Display for ${of} {`, "\n}\n").match(/write!\(\s*f,\s*"([\s\S]*?)",/)[1];
    assert.deepEqual(["lane", ...names(display("ProjectionGenerationFailure"))], rules(generation));
    assert.deepEqual(names(speech.match(/"(Projection job apply failed [^"\n]*)",\n/)[1]), rules(apply));
    assert.deepEqual(["lane", "outcome", ...names(display("ProjectionJobUsage"))], rules(tokens));
});
