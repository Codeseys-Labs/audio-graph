import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";

const runbookPath = new URL("../docs/ops/real-session-runbook.md", import.meta.url);
const runbook = readFileSync(runbookPath, "utf8").replaceAll("\r\n", "\n");
const [, summarizer] = runbook.match(/<!-- kit: summarize\.ts -->\n```ts\n([\s\S]*?)\n```\n/);
const busy = { error: "session_artifact_busy" };

for (const [scenario, graph, result, missingLive = [], postStopGraph] of [
    ["busy between successful reads", [0, 2, 3, busy, 5], "pass"],
    ["decline across a gap", [0, 4, 5, busy, 4, 6], "fail"],
    ["actual zero", [0, 2, 3, 0, 5], "fail"],
    ["successful read of an absent graph", [0, 2, 3, null, 5], "fail"],
    ["missing midpoint", [0, 2, busy, 4, 4], "not_testable"],
    ["missing last live read", [0, 2, 3, 4, busy], "not_testable"],
    ["all reads busy", Array(5).fill(busy), "not_testable"],
    ["no growth after midpoint", [0, 2, 3, busy, 3], "fail"],
    ["missing live snapshot between reads", [0, 2, 3, 4, 5], "pass", [1]],
    ["missing live midpoint", [0, 2, 3, 4, 5], "not_testable", [2]],
    ["observed decline with missing live midpoint", [0, 2, 3, 2, 5], "fail", [2]],
    ["missing post-stop graph after fully observed growth", [1, 2, 3, 4, 5], "pass", [], busy],
]) {
    test(`graph growth with ${scenario}`, (t) => {
        const dir = mkdtempSync(join(tmpdir(), "audio-graph-summary-"));
        t.after(() => rmSync(dir, { recursive: true, force: true }));
        const script = join(dir, "summarize.ts");
        writeFileSync(script, summarizer);
        mkdirSync(join(dir, "evidence"));
        const samples = graph.map((count, index) => ({
            phase: "live",
            stage: "live",
            kind: "sample",
            transcript: { lastEnd: index },
            graph: missingLive.includes(index) ? busy : { nodes: index + 1 },
            materializedGraph: typeof count === "number" ? { nodes: count } : count,
        }));
        if (postStopGraph) {
            samples.push({
                ...samples.at(-1),
                stage: "post-stop+120s",
                graph: postStopGraph,
            });
        }
        writeFileSync(join(dir, "evidence", "metrics.jsonl"), samples.map((s) => JSON.stringify(s)).join("\n"));
        const report = JSON.parse(execFileSync("bun", [script, dir], { encoding: "utf8" }));
        assert.equal(report.checks.e.result, result);
        assert.equal(report.checks.e.missingLiveSamples, missingLive.length);
        assert.equal(report.checks.e.missingMaterializedSamples, graph.filter((s) => s === busy).length);
    });
}
