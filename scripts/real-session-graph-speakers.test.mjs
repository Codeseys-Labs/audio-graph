// Offline tests for the run kit's reading of the saved graph per rename target
// (#735, #748): the in-page reducer, the per-target verdicts of check c, the
// fold rule of check e, the log lines this goal added, and the items of the
// #663 regrade. The kit's own code is extracted from the runbook and run on
// stand-in replies, hand-built metrics and synthetic logs. Nothing is played,
// recorded or launched.
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { createRequire } from "node:module";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";

const text = (path) => readFileSync(new URL(path, import.meta.url), "utf8").replaceAll("\r\n", "\n");
const runbook = text("../docs/ops/real-session-runbook.md");
const block = (name) => runbook.match(new RegExp(`<!-- kit: ${name.replaceAll(".", "\\.")} -->\\n\`{3}\\w+\\n([\\s\\S]*?)\\n\`{3}\\n`))[1];
const driver = block("session.e2e.ts");
const scanner = block("logscan.ts");
const summarizer = block("summarize.ts");
const runSh = block("run.sh");
const canary = "synthetic-private-CANARY";

function dirFor(t) {
    const dir = mkdtempSync(join(tmpdir(), "ag-graph-speakers-"));
    t.after(() => rmSync(dir, { recursive: true, force: true }));
    return dir;
}
function bun(args, env = {}) {
    const output = spawnSync("bun", args, { encoding: "utf8", timeout: 60000, env: { ...process.env, ...env } });
    assert.equal(output.status, 0, output.error?.message ?? output.stderr);
    return output.stdout;
}

// ── The in-page reducer ────────────────────────────────────────────────────
const origin = (speaker_id, timeline_id = "system") => ({ provider: "deepgram", timeline_id, speaker_id });
const H = origin("0");
const G = origin("1");
const O = origin("2");
// A speaker of the replacement connection, linked into the host's group.
const L = origin("0:connection-1", "system:connection-1");
// An origin no cluster names.
const U = origin("99");
const canaryName = `Name A ${canary}`;
const targets = [["host", H], ["guest", G]];

const anonymousList = [
    { cluster: H, label: "Speaker 1", span_count: 5, state: "anonymous", merged_speakers: [] },
    { cluster: G, label: "Speaker 2", span_count: 4, state: "anonymous", merged_speakers: [] },
    { cluster: O, label: "Speaker 3", span_count: 1, state: "anonymous", merged_speakers: [] },
];
const renamedList = [
    { cluster: H, label: "E1 Host", span_count: 9, state: "user_confirmed",
        merged_speakers: [{ cluster: L, original_label: "Speaker 5", connection_number: 1, span_count: 3 }] },
    { cluster: G, label: "E1 Guest", span_count: 4, state: "user_confirmed", merged_speakers: [] },
    { cluster: O, label: "Speaker 3", span_count: 1, state: "anonymous", merged_speakers: [] },
];
const node = (id, name, entity_type, extra = {}) => ({ id, name, entity_type, description: canary, confidence: 0.9,
    valid_from_ms: 0, updated_by_sequence: 4, updated_at_ms: 1, basis: {}, provenance: {}, ...extra });
const edge = (id, source, target, extra = {}) => ({ id, source, target, relation_type: "mentions", label: canary,
    weight: 1, confidence: 1, valid_from_ms: 0, updated_by_sequence: 4, updated_at_ms: 1, ...extra });
const graphBefore = {
    session_id: "fixture", last_sequence: 2,
    nodes: [node("n-host", "Speaker 1", "Person", { speaker_origin: H, updated_by_sequence: 2 }),
        node("n-guest", "Speaker 2", "Person", { speaker_origin: G, updated_by_sequence: 2 })],
    edges: [edge("e0", "n-host", "n-guest")],
};
// After the renames and the link: a resolved read.
const graphAfter = {
    session_id: "fixture", last_sequence: 4, transcript_coverage: "complete",
    nodes: [
        // The node the fold kept for the host's group carries the linked member's origin.
        node("n-host", "E1 Host", "Person", { speaker_origin: L, updated_by_sequence: 2 }),
        node("n-host-old", "Speaker 1", "Person", { speaker_origin: H, valid_until_ms: 50, updated_by_sequence: 1 }),
        // Not resolved: still the anonymous label.
        node("n-guest", "Speaker 2", "Person", { speaker_origin: G, updated_by_sequence: 3 }),
        node("n-untied", "E1 Host", "Person"),
        node("n-old", "Speaker 1", "Topic"),
        node("n-unknown", canaryName, "Person", { speaker_origin: U }),
        node("n-other", "Speaker 5", "Person"),
    ],
    edges: [
        edge("e1", "n-host", "n-old"),
        edge("e2", "n-guest", "n-untied"),
        edge("e3", "n-host", "n-guest", { valid_until_ms: 60 }),
        edge("e4", "n-unknown", "n-untied"),
        edge("e5", "n-other", "n-unknown"),
    ],
};
const expectedHost = { tiedNodes: 1, tiedNamed: 1, tiedAnonymous: 0, tiedEdges: 1, tiedUpdatedBySequence: 2,
    oldLabelNodes: 2, oldLabelEdges: 2, oldLabelTied: 0, untiedPersonNamed: 1 };
const expectedGuest = { tiedNodes: 1, tiedNamed: 0, tiedAnonymous: 1, tiedEdges: 1, tiedUpdatedBySequence: 3,
    oldLabelNodes: 1, oldLabelEdges: 1, oldLabelTied: 1, untiedPersonNamed: 0 };
const expectedGraph = { nodes: 7, edges: 5, lastSequence: 4, coverage: "complete", labelNodes: [true, false], tied: 4, tiedUnknownOrigin: 1 };
// The verified speaker history an export holds for the same session.
const bundle = {
    session_id: "fixture",
    diarization_events: [
        { span_id: "s1", ...H, speaker_label: "Speaker 1" },
        { span_id: "s2", ...G, speaker_label: "Speaker 2" },
        { span_id: "s3", ...O, speaker_label: "Speaker 3" },
        { span_id: "s4", ...L, speaker_label: "Speaker 5" },
        { span_id: "s1", ...H, speaker_label: "E1 Host", identity: { state: "user_confirmed", cluster_ref: H, person_ref: canary } },
        { span_id: "s2", ...G, speaker_label: "E1 Guest", identity: { state: "user_confirmed", cluster_ref: G, person_ref: canary } },
        { span_id: "s4", ...L, speaker_label: "E1 Host", identity: { state: "user_confirmed", cluster_ref: H, person_ref: canary } },
    ],
};

// Import from the exact extracted driver. Re-evaluate the transpiled reducer the
// way WebdriverIO does, so an accidental dependency on driver scope fails.
const launcher = [
    'import { readFileSync } from "node:fs";',
    'globalThis.describe = () => {};',
    'globalThis.window = {};',
    'const kit = await import(process.argv[2]);',
    'const { steps, targets, before } = JSON.parse(readFileSync(process.argv[3], "utf8"));',
    'const probe = new Function("return (" + kit.collectGraphEvidence.toString() + ")")();',
    'const out = [];',
    'for (const { replies, args } of steps) {',
    '  const invoke = async (cmd) => { if (!(cmd in replies)) throw { code: "synthetic_refusal" }; return replies[cmd]; };',
    '  const evidence = await probe({ core: { invoke } }, args);',
    '  const recorded = kit.savedGraphRecord(evidence, targets);',
    '  out.push({ recorded, scrubbed: kit.scrub(recorded), groups: evidence.groups });',
    '  if (before) kit.graphHistory.push({ t: out.length, sinceStartS: out.length * 10, lastSequence: recorded?.lastSequence ?? null,',
    '    tied: recorded?.tied ?? null, tiedUnknownOrigin: recorded?.tiedUnknownOrigin ?? null, groups: evidence.groups });',
    '}',
    'if (before) kit.recordGraphBefore();',
    'console.log(JSON.stringify({ out, redactedCanary: kit.scrub({ name: "Name A ' + canary + '" }), redactedKitName: kit.scrub("Kit Speaker A") }));',
].join("\n");

function reduce(t, steps, { before = false, state = {} } = {}) {
    const dir = dirFor(t);
    mkdirSync(join(dir, "evidence"));
    mkdirSync(join(dir, "private"));
    writeFileSync(join(dir, "private", "state.json"), JSON.stringify(state));
    const file = join(dir, "session.e2e.ts");
    writeFileSync(file, `${driver}\nexport { collectGraphEvidence, savedGraphRecord, scrub, graphHistory, recordGraphBefore };\n`);
    writeFileSync(join(dir, "launch.mjs"), launcher);
    writeFileSync(join(dir, "input.json"), JSON.stringify({ steps, targets, before }));
    const stdout = bun([join(dir, "launch.mjs"), file, join(dir, "input.json")], { RS_RUN: dir, RS_PHASE: "live", RS_APP: "fixture" });
    let metrics = "";
    try {
        metrics = readFileSync(join(dir, "evidence", "metrics.jsonl"), "utf8");
    } catch {}
    return { ...JSON.parse(stdout), metrics };
}
const live = (graph, list) => ({ replies: { load_session_graph_artifact_cmd: graph, list_session_speaker_clusters: list },
    args: { sessionId: "fixture", labels: ["E1 Host", "E1 Guest"], source: "clusters" } });

test("the reducer counts each target's tied, old-label and untied nodes, and no text leaves the page", (t) => {
    const { out, redactedCanary, redactedKitName } = reduce(t, [live(graphBefore, anonymousList), live(graphAfter, renamedList)]);
    const [before, after] = out.map((step) => step.recorded);
    // Before the rename: the tied node shows the anonymous label; no name to count.
    assert.deepEqual(before.speakers.host, { tiedNodes: 1, tiedNamed: 0, tiedAnonymous: 1, tiedEdges: 1, tiedUpdatedBySequence: 2,
        oldLabelNodes: 1, oldLabelEdges: 1, oldLabelTied: 1, untiedPersonNamed: 0 });
    const { speakers, ...graph } = after;
    assert.deepEqual(graph, expectedGraph);
    // The linked member's origin and anonymous label belong to the host's group;
    // the invalidated node and edge are not counted.
    assert.deepEqual(speakers, { host: expectedHost, guest: expectedGuest });
    // Only numbers, booleans and closed words: the allow-list redacts nothing.
    for (const step of out) assert.deepEqual(step.scrubbed, step.recorded);
    const recorded = JSON.stringify(out.map((step) => step.recorded));
    assert.doesNotMatch(recorded, /CANARY|Name A|Speaker \d|E1 |deepgram|system/);
    // A string outside the allow-list is still redacted.
    assert.deepEqual(redactedCanary, { name: "<redacted>" });
    assert.equal(redactedKitName, "<redacted>");
});

test("after the relaunch the groups come from the verified speaker history in the export", (t) => {
    const exported = { replies: { load_session_graph_artifact_cmd: graphAfter, export_session_bundle: bundle },
        args: { sessionId: "fixture", labels: ["E1 Host", "E1 Guest"], source: "export" } };
    const [{ recorded }] = reduce(t, [exported]).out;
    const { speakers, ...graph } = recorded;
    assert.deepEqual(graph, expectedGraph);
    assert.deepEqual(speakers, { host: expectedHost, guest: expectedGuest });
    // An export of another session, or none, gives no groups and so no target rows.
    const other = { ...exported, replies: { ...exported.replies, export_session_bundle: { ...bundle, session_id: "other" } } };
    const refused = { ...exported, replies: { load_session_graph_artifact_cmd: graphAfter } };
    for (const step of reduce(t, [other, refused]).out) {
        assert.equal(step.recorded.speakers, null);
        assert.equal(step.recorded.tiedUnknownOrigin, null);
        assert.equal(step.recorded.nodes, 7);
    }
});

test("a build without speaker_origin, a refused read and an absent graph", (t) => {
    const untied = { ...graphAfter, nodes: graphAfter.nodes.map(({ speaker_origin, ...rest }) => rest) };
    const { out } = reduce(t, [live(graphBefore, anonymousList), live(untied, renamedList),
        live(undefined, renamedList), { ...live(null, renamedList) }]);
    const plain = out[1].recorded;
    assert.equal(plain.tied, 0);
    assert.equal(plain.tiedUnknownOrigin, 0);
    assert.deepEqual([plain.speakers.host.tiedNodes, plain.speakers.guest.tiedNodes], [0, 0]);
    assert.equal(plain.speakers.host.untiedPersonNamed, 2);
    // No reply for the graph: a failed read, no sample.
    assert.deepEqual(out[2].recorded, { error: "synthetic_refusal" });
    // A successful read of an absent graph.
    assert.equal(out[3].recorded, null);
});

test("a target's rows from before its rename are recorded once it is known", (t) => {
    const state = { renameTargets: [{ slot: 0, cluster: H }, { slot: 1, cluster: G }], reconnectTarget: O };
    const { metrics } = reduce(t, [live(graphBefore, anonymousList), live(graphAfter, renamedList)], { before: true, state });
    const rows = metrics.trim().split("\n").map((line) => JSON.parse(line));
    assert.deepEqual(rows.map((row) => [row.kind, row.target]),
        [["graphSpeakerBefore", "host"], ["graphSpeakerBefore", "guest"], ["graphSpeakerBefore", "kit_speaker"]]);
    assert.deepEqual(rows[0].rows.map((row) => row.speaker.tiedAnonymous), [1, 0]);
    assert.deepEqual(rows[0].rows.map((row) => [row.t, row.sinceStartS, row.lastSequence, row.tied]), [[1, 10, 2, 2], [2, 20, 4, 4]]);
    // The third target had no tied node in either sample.
    assert.deepEqual(rows[2].rows.map((row) => row.speaker.tiedNodes), [0, 0]);
    assert.doesNotMatch(metrics, /CANARY|<redacted>|deepgram/);
});

// The driver's two reads around a rename, with stand-in replies that change in between.
const renameLauncher = [
    'import { readFileSync } from "node:fs";',
    'globalThis.describe = () => {};',
    'globalThis.window = {};',
    'const { before, after, cluster } = JSON.parse(readFileSync(process.argv[3], "utf8"));',
    'let replies = before;',
    'globalThis.browser = { tauri: { execute: async (fn, args) => {',
    '  const probe = new Function("return (" + fn.toString() + ")")();',
    '  const invoke = async (cmd) => { if (!(cmd in replies)) throw { code: "synthetic_refusal" }; return replies[cmd]; };',
    '  return probe({ core: { invoke } }, args);',
    '} } };',
    'const kit = await import(process.argv[2]);',
    'const first = await kit.graphSpeakerRead("fixture", cluster);',
    'replies = after;',
    'await kit.recordGraphAtRename("fixture", "host", cluster, first);',
    'replies = {};',
    'console.log(JSON.stringify({ refused: await kit.graphSpeakerRead("fixture", cluster) }));',
].join("\n");

test("the driver reads a speaker's saved graph right before and right after its rename", (t) => {
    const dir = dirFor(t);
    mkdirSync(join(dir, "evidence"));
    mkdirSync(join(dir, "private"));
    writeFileSync(join(dir, "private", "state.json"), "{}");
    const file = join(dir, "session.e2e.ts");
    writeFileSync(file, `${driver}\nexport { graphSpeakerRead, recordGraphAtRename };\n`);
    writeFileSync(join(dir, "launch.mjs"), renameLauncher);
    writeFileSync(join(dir, "input.json"), JSON.stringify({ cluster: H,
        before: live(graphBefore, anonymousList).replies, after: live(graphAfter, renamedList).replies }));
    const stdout = bun([join(dir, "launch.mjs"), file, join(dir, "input.json")], { RS_RUN: dir, RS_PHASE: "live", RS_APP: "fixture" });
    // A read that gives no graph is null, not a row of zeros.
    assert.deepEqual(JSON.parse(stdout), { refused: null });
    const metrics = readFileSync(join(dir, "evidence", "metrics.jsonl"), "utf8");
    const rows = metrics.trim().split("\n").map((row) => JSON.parse(row));
    assert.deepEqual(rows.map((row) => [row.kind, row.target]), [["graphSpeakerAtRename", "host"]]);
    const [{ before, after }] = rows;
    assert.deepEqual([before.lastSequence, before.tied, before.tiedUnknownOrigin, before.sinceStartS], [2, 2, 0, null]);
    assert.deepEqual([before.speaker.tiedNodes, before.speaker.tiedAnonymous, before.speaker.tiedNamed, before.speaker.tiedUpdatedBySequence], [1, 1, 0, 2]);
    assert.deepEqual([after.lastSequence, after.tied, after.tiedUnknownOrigin], [4, 4, 1]);
    assert.deepEqual(after.speaker, expectedHost);
    assert.ok(Number.isFinite(before.t) && after.t >= before.t);
    assert.doesNotMatch(metrics, /CANARY|<redacted>|deepgram|Speaker \d|E1 /);
});

// ── Check c, saved graph, per target ───────────────────────────────────────
const named = (over = {}) => ({ tiedNodes: 1, tiedNamed: 1, tiedAnonymous: 0, tiedEdges: 1, tiedUpdatedBySequence: 3,
    oldLabelNodes: 0, oldLabelEdges: 0, oldLabelTied: 0, untiedPersonNamed: 0, ...over });
const anonymous = (over = {}) => named({ tiedNamed: 0, tiedAnonymous: 1, ...over });
const none = (over = {}) => named({ tiedNodes: 0, tiedNamed: 0, tiedEdges: 0, tiedUpdatedBySequence: null, ...over });

function summarize(t, records, files = {}) {
    const dir = dirFor(t);
    mkdirSync(join(dir, "evidence"));
    const script = join(dir, "summarize.ts");
    writeFileSync(script, summarizer);
    writeFileSync(join(dir, "evidence", "metrics.jsonl"), records.map((r) => JSON.stringify(r)).join("\n"));
    for (const [name, value] of Object.entries(files)) writeFileSync(join(dir, "evidence", name), JSON.stringify(value));
    return JSON.parse(bun([script, dir]));
}
/** Two renames at t 100 and 101, a sample before them, two after, and the relaunch. */
function savedGraphRun({ before = anonymous(), after = [named(), named()], reload = named(), lastSequence = [3, 3, 4],
    guest, noReload = false, extra = [] } = {}) {
    const rec = (kind, fields) => ({ phase: "live", kind, ...fields });
    const speakers = (host, i) => ({ host, guest: guest?.[i] ?? named() });
    const records = [
        rec("nameResult", { t: 100, label: "E1 Host", outcome: "renamed", verified: true }),
        rec("nameResult", { t: 101, label: "E1 Guest", outcome: "renamed", verified: true }),
        rec("graphSpeakerBefore", { t: 101.5, target: "host",
            rows: [{ t: 90, sinceStartS: 80, lastSequence: lastSequence[0], tied: 2, tiedUnknownOrigin: 0, speaker: before }] }),
        rec("graphSpeakerBefore", { t: 101.6, target: "guest",
            rows: [{ t: 90, sinceStartS: 80, lastSequence: lastSequence[0], tied: 2, tiedUnknownOrigin: 0, speaker: anonymous() }] }),
        rec("sample", { t: 120, stage: "live", sinceStartS: 110,
            materializedGraph: { nodes: 5, edges: 4, tied: 2, tiedUnknownOrigin: 0, lastSequence: lastSequence[1], speakers: speakers(after[0], 0) } }),
        rec("sample", { t: 300, stage: "post-stop+120s", sinceStartS: 290,
            materializedGraph: { nodes: 6, edges: 4, tied: 2, tiedUnknownOrigin: 0, lastSequence: lastSequence[2], speakers: speakers(after[1], 1) } }),
        ...extra,
    ];
    if (!noReload) {
        records.push({ phase: "relaunch", kind: "relaunchRow", t: 5,
            materializedGraph: { nodes: 6, edges: 4, tied: 2, tiedUnknownOrigin: 0, lastSequence: lastSequence[2], speakers: speakers(reload, 2) } });
    }
    return records;
}

test("a tied node that shows the name in every sample after the rename passes", (t) => {
    const { checks } = summarize(t, savedGraphRun());
    const host = checks.c.savedGraph.host;
    assert.equal(checks.c.savedGraph.result, "pass");
    assert.deepEqual([host.result, host.failures, host.reloadSample], ["pass", [], true]);
    assert.deepEqual([host.samplesAfterRename, host.samplesWithTiedNode, host.firstSampleWithTiedNode], [3, 3, 110]);
    // The name changed at the rename with no patch to the node, and no patch to the graph.
    assert.equal(host.followedWithoutPatch, true);
    assert.deepEqual(host.followedPair, { fromStage: "live", toStage: "live", fromS: 80, toS: 110, lastSequenceMoved: false });
    assert.deepEqual(host.rows.map((r) => [r.stage, r.afterRename, r.tiedNamed]),
        [["live", false, 0], ["live", true, 1], ["post-stop+120s", true, 1], ["relaunch", true, 1]]);
    assert.equal(checks.c.savedGraph.kit_speaker, null);
    // The old field stays, reported and no longer graded.
    assert.equal("materializedGraphNamed" in checks.c, true);
});

for (const [name, patch, failure] of [
    ["a tied node without the name after the rename", { after: [named(), anonymous()] }, "tied_node_not_named"],
    ["two tied nodes of one group: the fold did not hold", { after: [named({ tiedNodes: 2, tiedNamed: 2 }), named()] }, "fold_did_not_hold"],
    ["a tied node that disappears", { after: [named(), none()] }, "tied_node_lost"],
    ["a tied node gone at the relaunch", { reload: none() }, "tied_node_lost"],
]) {
    test(`check c fails for ${name}`, (t) => {
        const { checks } = summarize(t, savedGraphRun(patch));
        assert.deepEqual([checks.c.savedGraph.host.result, checks.c.savedGraph.host.failures], ["fail", [failure]]);
        assert.equal(checks.c.savedGraph.result, "fail");
        assert.equal(checks.c.result, "fail");
    });
}

test("no tied node after the rename, or an app build without speaker_origin, is not testable", (t) => {
    const untied = summarize(t, savedGraphRun({ before: none(), after: [none(), none()], reload: none() }));
    assert.deepEqual([untied.checks.c.savedGraph.host.result, untied.checks.c.savedGraph.guest.result], ["not_testable", "pass"]);
    assert.equal(untied.checks.c.savedGraph.result, "not_testable");
    assert.equal(untied.checks.c.savedGraph.host.followedWithoutPatch, null);
    // Nothing tied anywhere: every target is not testable, and nothing throws.
    const zero = [none(), none(), none()];
    const build = summarize(t, savedGraphRun({ before: none(), after: [none(), none()], reload: none(), guest: zero }));
    assert.deepEqual(Object.entries(build.checks.c.savedGraph).map(([k, v]) => [k, v?.result ?? v]),
        [["result", "not_testable"], ["host", "not_testable"], ["guest", "not_testable"], ["kit_speaker", null]]);
});

test("a successful read of an absent graph is a row with no tied node; a failed read is no row", (t) => {
    const sample = (materializedGraph) => ({ phase: "live", kind: "sample", t: 200, stage: "live", sinceStartS: 190, materializedGraph });
    // The graph was there with the named node, then a read found none, then it was back.
    const gone = summarize(t, savedGraphRun({ extra: [sample(null)] })).checks.c.savedGraph.host;
    assert.deepEqual([gone.result, gone.failures, gone.samplesAfterRename, gone.samplesWithTiedNode], ["fail", ["tied_node_lost"], 4, 3]);
    assert.deepEqual(gone.rows.map((r) => r.tiedNodes), [1, 1, 0, 1, 1]);
    // A read that failed says nothing about the graph.
    const failed = summarize(t, savedGraphRun({ extra: [sample({ error: "session_artifact_busy" })] })).checks.c.savedGraph.host;
    assert.deepEqual([failed.result, failed.samplesAfterRename], ["pass", 3]);
    // No graph at all after the relaunch is a lost node, not a missing sample.
    const relaunch = { phase: "relaunch", kind: "relaunchRow", t: 5, materializedGraph: null };
    const lost = summarize(t, savedGraphRun({ noReload: true, extra: [relaunch] })).checks.c.savedGraph.host;
    assert.deepEqual([lost.result, lost.failures, lost.reloadSample], ["fail", ["tied_node_lost"], true]);
    // Before any tied node was seen, an absent graph fails nothing.
    const early = summarize(t, savedGraphRun({ before: none(), after: [none(), none()], reload: none(), extra: [sample(null)] }));
    assert.deepEqual([early.checks.c.savedGraph.host.result, early.checks.c.savedGraph.host.failures], ["not_testable", []]);
});

test("a missing relaunch sample is not a pass", (t) => {
    const { checks } = summarize(t, savedGraphRun({ noReload: true }));
    assert.deepEqual([checks.c.savedGraph.host.result, checks.c.savedGraph.host.reloadSample], ["not_testable", false]);
    assert.equal(checks.c.savedGraph.result, "not_testable");
});

test("followedWithoutPatch is true, false or null", (t) => {
    // The node was written again between the two samples: the name came with a patch.
    const patched = summarize(t, savedGraphRun({ after: [named({ tiedUpdatedBySequence: 4 }), named({ tiedUpdatedBySequence: 4 })], lastSequence: [3, 4, 4] }));
    assert.equal(patched.checks.c.savedGraph.host.followedWithoutPatch, false);
    assert.equal(patched.checks.c.savedGraph.host.followedPair.lastSequenceMoved, true);
    assert.equal(patched.checks.c.savedGraph.host.result, "pass");
    // No sample before the rename with the anonymous label: no change was sampled.
    const unseen = summarize(t, savedGraphRun({ before: none() }));
    assert.deepEqual([unseen.checks.c.savedGraph.host.followedWithoutPatch, unseen.checks.c.savedGraph.host.followedPair], [null, null]);
    // The graph moved, the node did not: still the read.
    const moved = summarize(t, savedGraphRun({ lastSequence: [3, 9, 9] }));
    assert.equal(moved.checks.c.savedGraph.host.followedWithoutPatch, true);
    assert.equal(moved.checks.c.savedGraph.host.followedPair.lastSequenceMoved, true);
});

test("the two reads around the rename show the name following without a patch, and are not graded", (t) => {
    const at = (speaker, at, lastSequence) => ({ t: at, sinceStartS: at - 10, lastSequence, tied: 2, tiedUnknownOrigin: 0, speaker });
    const atRename = (before, after) => ({ phase: "live", kind: "graphSpeakerAtRename", t: 100.6, target: "host",
        before: at(before, 99, 3), after: at(after, 100.5, 3) });
    // A patch wrote the node between the last sample before the rename and the first after it...
    const written = { after: [named({ tiedUpdatedBySequence: 5 }), named({ tiedUpdatedBySequence: 5 })], lastSequence: [3, 5, 5] };
    assert.equal(summarize(t, savedGraphRun(written)).checks.c.savedGraph.host.followedWithoutPatch, false);
    // ...but the two reads around the rename saw the name change before that patch.
    const host = summarize(t, savedGraphRun({ ...written, extra: [atRename(anonymous(), named())] })).checks.c.savedGraph.host;
    assert.equal(host.followedWithoutPatch, true);
    assert.deepEqual(host.followedPair, { fromStage: "before_rename", toStage: "after_rename", fromS: 89, toS: 90.5, lastSequenceMoved: false });
    assert.deepEqual(host.rows.map((r) => [r.stage, r.afterRename]),
        [["live", false], ["before_rename", false], ["after_rename", true], ["live", true], ["post-stop+120s", true], ["relaunch", true]]);
    // They are not samples: the counts and the verdict read the samples and the relaunch.
    assert.deepEqual([host.result, host.samplesAfterRename, host.samplesWithTiedNode], ["pass", 3, 3]);
    const late = summarize(t, savedGraphRun({ extra: [atRename(anonymous(), anonymous())] })).checks.c.savedGraph.host;
    assert.deepEqual([late.result, late.failures, late.samplesAfterRename], ["pass", [], 3]);
    // A read that gave no graph leaves no row.
    const half = summarize(t, savedGraphRun({ extra: [{ ...atRename(anonymous(), named()), after: null }] })).checks.c.savedGraph.host;
    assert.deepEqual(half.rows.map((r) => r.stage), ["live", "before_rename", "live", "post-stop+120s", "relaunch"]);
});

test("untied nodes under an old label or with a confirmed name are reported and change no verdict", (t) => {
    const { checks } = summarize(t, savedGraphRun({
        before: anonymous({ oldLabelNodes: 7 }),
        after: [named({ oldLabelNodes: 2, oldLabelEdges: 3 }), named({ untiedPersonNamed: 1 })],
    }));
    const host = checks.c.savedGraph.host;
    assert.equal(host.result, "pass");
    // Over the samples after the rename only.
    assert.deepEqual([host.oldLabelNodesMax, host.oldLabelEdgesMax, host.untiedPersonNamedMax], [2, 3, 1]);
    assert.equal(checks.c.savedGraph.result, "pass");
});

test("the speaker renamed before the forced reconnect is a third target", (t) => {
    const extra = [{ phase: "live", kind: "reconnectRename", t: 110, renameBeforeReconnect: "done", testName: "kit_name" },
        { phase: "live", kind: "sample", t: 200, stage: "live", sinceStartS: 190,
            materializedGraph: { nodes: 6, tied: 3, lastSequence: 3, speakers: { host: named(), guest: named(), kit_speaker: anonymous() } } }];
    const records = savedGraphRun({ extra });
    records.find((r) => r.kind === "relaunchRow").materializedGraph.speakers.kit_speaker = named();
    const { checks } = summarize(t, records);
    assert.deepEqual([checks.c.savedGraph.kit_speaker.result, checks.c.savedGraph.kit_speaker.failures], ["fail", ["tied_node_not_named"]]);
    assert.equal(checks.c.savedGraph.result, "fail");
    // The run label, reused: no third target.
    const reused = summarize(t, savedGraphRun({ extra: [{ ...extra[0], testName: "run_label" }] }));
    assert.equal(reused.checks.c.savedGraph.kit_speaker, null);
});

test("a metrics file of an earlier kit still summarizes, and the new fields read null", (t) => {
    // The shape of real-session-graph-summary.test.mjs, with renames and no per-sample rows.
    const samples = [0, 2, 3, 4, 5].map((n, i) => ({ phase: "live", stage: "live", kind: "sample", t: 200 + i,
        transcript: { lastEnd: i }, graph: { nodes: i + 1 }, materializedGraph: { nodes: n, labelNodes: [true, true] } }));
    const records = [
        { phase: "live", kind: "nameResult", t: 100, label: "E1 Host", outcome: "renamed", verified: true },
        { phase: "live", kind: "nameResult", t: 101, label: "E1 Guest", outcome: "renamed", verified: true },
        ...samples,
        { phase: "relaunch", kind: "relaunchRow", materializedGraph: { nodes: 5, edges: 1 } },
    ];
    const report = summarize(t, records, { "log-live.json": { levels: { INFO: 1 }, projectionProblemsBefore: { x: 1 }, projectionProblemsAfter: {} } });
    const host = report.checks.c.savedGraph.host;
    assert.equal(host.result, "not_testable");
    assert.deepEqual([host.samplesAfterRename, host.samplesWithTiedNode, host.firstSampleWithTiedNode, host.followedWithoutPatch,
        host.oldLabelNodesMax], [null, null, null, null, null]);
    assert.equal(report.checks.c.savedGraph.result, "not_testable");
    assert.deepEqual(report.checks.c.materializedGraphNamed, [true, true]);
    assert.deepEqual(report.checks.c.questionToastsAfterRename, [null, null]);
    assert.equal(report.checks.e.result, "pass");
    assert.equal(report.checks.e.materializedTied, null);
    assert.deepEqual([report.checks.a.firstTranscriptFromLiveMs, report.checks.f.toReadyFromStopClickMs], [null, null]);
    assert.deepEqual(report.checks.g.notesLensMatchesSaved, { afterStop: null, afterRelaunch: null });
    assert.deepEqual(report.graphSpeakerOrigins, { live: null, relaunch: null });
    // A scan by an earlier kit: the split at the forced reconnect under its new name too.
    assert.deepEqual(report.checks.h.logLive.projectionProblemsBeforeForcedReconnect, { x: 1 });
    assert.deepEqual(report.checks.h.logLive.projectionProblemsAfterForcedReconnect, {});
});

// ── Check e, the fold rule ─────────────────────────────────────────────────
for (const [name, series, result] of [
    ["a fold of two tied nodes (total -1, tied -1)", [[0, 0], [2, 1], [4, 2], [3, 1], [6, 1]], "pass"],
    ["a lost untied node (total -1, tied unchanged)", [[0, 0], [2, 1], [4, 2], [3, 2], [6, 2]], "fail"],
    ["a tied node merged into an untied one (total unchanged)", [[0, 0], [2, 1], [4, 2], [4, 1], [6, 1]], "pass"],
    ["a fall of two with one tied node fewer", [[0, 0], [2, 1], [5, 2], [3, 1], [6, 1]], "fail"],
    ["the Undo after a fold", [[0, 0], [4, 2], [3, 1], [4, 2], [6, 2]], "pass"],
]) {
    test(`check e with ${name}`, (t) => {
        const records = series.map(([nodes, tied], i) => ({ phase: "live", stage: "live", kind: "sample", t: i,
            transcript: { lastEnd: i }, graph: { nodes: i + 1 }, materializedGraph: { nodes, tied } }));
        const { checks } = summarize(t, records);
        assert.equal(checks.e.result, result);
        if (result === "pass" && series.some(([n], i) => i > 0 && n < series[i - 1][0])) assert.equal(checks.e.materializedFoldFalls, 1);
    });
}

test("the live graph series gets no fold allowance", (t) => {
    const records = [1, 3, 2, 4, 5].map((nodes, i) => ({ phase: "live", stage: "live", kind: "sample", t: i,
        transcript: { lastEnd: i }, graph: { nodes, tied: 5 - i }, materializedGraph: { nodes: i, tied: 0 } }));
    assert.equal(summarize(t, records).checks.e.result, "fail");
});

// ── The log lines this goal added ──────────────────────────────────────────
const stamp = "2026-01-01 00:00:00.000";
const since = new Date(stamp.replace(" ", "T")).getTime();
const line = (message, level = "INFO", target = "audio_graph::speech") => `[${stamp} ${level.padEnd(5)} ${target}] ${message}`;
function scan(t, lines) {
    const dir = dirFor(t);
    const script = join(dir, "logscan.ts");
    writeFileSync(script, scanner);
    mkdirSync(join(dir, "data", "logs"), { recursive: true });
    writeFileSync(join(dir, "data", "logs", "audio-graph.log"), [line("synthetic heartbeat"), ...lines].join("\n"));
    const stdout = bun([script, join(dir, "data"), String(since)]);
    assert.doesNotMatch(stdout, /CANARY/);
    return JSON.parse(stdout);
}
const list = (name) => [...scanner.match(new RegExp(`\\nconst ${name} = \\[([\\s\\S]*?)\\];\\n`))[1].matchAll(/"([A-Za-z_]+)"/g)].map((m) => m[1]);
const between = (source, from, to) => {
    const start = source.indexOf(from);
    assert.notEqual(start, -1, from);
    const end = source.indexOf(to, start + from.length);
    assert.notEqual(end, -1, to);
    return source.slice(start, end);
};
const same = (listed, source, what) => assert.deepEqual([...new Set(listed)].sort(), [...new Set(source)].sort(), what);

test("the Graph job's speaker-origin line is counted, summed and checked for its form", (t) => {
    const ok = (tied, shared, refused) => line(`projection.graph_speaker_origins lane=graph tied=${tied} shared_label_untied=${shared} tied_merges_refused=${refused}`);
    const report = scan(t, [ok(3, 1, 2), ok(1, 0, 0),
        line("projection.graph_speaker_origins lane=graph tied=1"),
        line(`projection.graph_speaker_origins lane=notes tied=1 shared_label_untied=0 tied_merges_refused=0`),
        line(`projection.graph_speaker_origins lane=graph tied=1 shared_label_untied=0 tied_merges_refused=0 ${canary}`)]);
    assert.deepEqual(report.graphSpeakerOrigins, { lines: 2, malformed: 3, tied: 4, shared_label_untied: 1, tied_merges_refused: 2 });
    // None: not measured.
    assert.deepEqual(scan(t, []).graphSpeakerOrigins, { lines: 0, malformed: 0, tied: null, shared_label_untied: null, tied_merges_refused: null });
    // The summary reports it per launch.
    const summary = summarize(t, [], { "log-live.json": report });
    assert.deepEqual(summary.graphSpeakerOrigins.live, report.graphSpeakerOrigins);
});

test("the speaker-origin line in the source has the form the scan reads", () => {
    const log = text("../src-tauri/src/llm/projection_job_log.rs");
    const body = between(log, "pub fn graph_speaker_origins_line(", "\n}\n");
    const format = body.match(/"(projection\.graph_speaker_origins [\s\S]*?)",/)[1].replace(/\\\n\s*/g, "");
    let n = 0;
    const written = format.replace(/\{\}/g, () => String(++n));
    assert.equal(written, "projection.graph_speaker_origins lane=graph tied=1 shared_label_untied=2 tied_merges_refused=3");
    assert.match(written, new RegExp(scanner.match(/^const ORIGINS_LINE = \/(.*)\/;$/m)[1]));
    assert.equal(scanner.match(/^const ORIGINS_MARK = "([^"]+)";$/m)[1], written.split(" ")[0]);
});

test("a saved graph read without the speaker history is counted under its own name", (t) => {
    const warn = (message) => line(message, "WARN", "audio_graph_lib::graph_speakers");
    const report = scan(t, [warn("graph_speaker_labels_unavailable"), warn("graph_speaker_labels_unavailable"),
        warn(`graph_speaker_labels_unavailable ${canary}`)]);
    assert.deepEqual(report.problems, {
        "WARN audio_graph_lib::graph_speakers graph_speaker_labels_unavailable": 2,
        "WARN audio_graph_lib::graph_speakers unlisted": 1,
    });
    // The summary reports it per launch; no scan for the relaunch is null.
    assert.deepEqual(summarize(t, [], { "log-live.json": report }).graphSpeakerLabelsUnavailable, { live: 2, relaunch: null });
    assert.equal(summarize(t, [], { "log-live.json": scan(t, []) }).graphSpeakerLabelsUnavailable.live, 0);
    // A scan by a kit that did not know the line counted it as unlisted: not measured, never zero.
    const { graphSpeakerOrigins: _unknownToAnEarlierKit, ...earlier } = report;
    assert.equal(summarize(t, [], { "log-live.json": earlier }).graphSpeakerLabelsUnavailable.live, null);
});

test("the source logs that line whole, as the scan reads it", () => {
    assert.match(text("../src-tauri/src/graph_speakers.rs"), /log::warn!\("graph_speaker_labels_unavailable"\);/);
    assert.match(scanner, /\["graph_speaker_labels_unavailable", \/\^graph_speaker_labels_unavailable\$\/\],/);
});

const stopSource = () => text("../src-tauri/src/projection_scheduler/stop_coverage.rs").split("\n#[cfg(test)]\nmod tests {")[0];
const retryCauses = () => [...list("GENERATION_CAUSES"), ...list("APPLY_CAUSES").filter((c) => c !== "none"), ...list("APPLY_CODES"), ...list("RETRY_OTHER_CAUSES")];

test("the retry lines at Stop have their own counts and are no longer unknown", (t) => {
    const report = scan(t, [
        line("projection_stop.retry_started lane=notes cause=draft_unusable"),
        line("projection_stop.retry_started lane=graph cause=missing_graph_node"),
        line("projection_stop.retry_outcome lane=notes outcome=covered"),
        line("projection_stop.retry_outcome lane=graph outcome=failed cause=completion_truncated"),
        line("projection_stop.retry_outcome lane=graph outcome=failed cause=unknown"),
        line("projection_stop.not_retried lane=notes reason=retry_already_used"),
        line("projection_stop.not_retried lane=notes reason=retry_already_used"),
        // Unlisted values are counted under a fixed word, never copied.
        line("projection_stop.retry_started lane=audio cause=synthetic_new_cause"),
        line("projection_stop.not_retried lane=graph reason=synthetic_new_reason"),
        line("projection_stop.retry_outcome lane=graph outcome=synthetic_new_outcome"),
        // Malformed: the marker in another form, or with nothing after it.
        line("projection_stop.retry_outcome lane=graph outcome=failed"),
        line(`projection_stop.retry_started lane=notes cause=draft_unusable ${canary}`),
        line("projection_stop.retry_started"),
        line("projection_stop.retry_outcome"),
        line("projection_stop.not_retried"),
        // The existing codes are unchanged.
        line("projection_stop.superseded"),
    ]);
    const retry = report.projectionStop.retry;
    assert.deepEqual(retry.started, [
        { lane: "graph", cause: "missing_graph_node", count: 1 },
        { lane: "notes", cause: "draft_unusable", count: 1 },
        { lane: "unlisted_value", cause: "unlisted_value", count: 1 },
    ]);
    assert.deepEqual(retry.outcomes, [
        { lane: "graph", outcome: "failed", cause: "completion_truncated", count: 1 },
        { lane: "graph", outcome: "failed", cause: "unknown", count: 1 },
        { lane: "graph", outcome: "unlisted_value", cause: "none", count: 1 },
        { lane: "notes", outcome: "covered", cause: "none", count: 1 },
    ]);
    assert.deepEqual(retry.notRetried, [
        { lane: "graph", reason: "unlisted_value", count: 1 },
        { lane: "notes", reason: "retry_already_used", count: 2 },
    ]);
    assert.equal(retry.malformed, 5);
    assert.equal(report.projectionStop.unknown, 0);
    // Another code that only begins like a retry marker is an unknown Stop code, not a retry line.
    const other = scan(t, [line("projection_stop.retry_started_twice lane=notes")]).projectionStop;
    assert.deepEqual([other.retry.malformed, other.unknown], [0, 1]);
    assert.equal(report.projectionStop.codes["projection_stop.superseded"], 1);
    assert.doesNotMatch(JSON.stringify(report), /synthetic/);
    assert.deepEqual(summarize(t, [], { "log-live.json": report }).stopRetry.live, retry);
});

test("every retry line the source writes is counted, with no unknown and no malformed line", (t) => {
    const source = stopSource();
    const formats = [...source.matchAll(/"(projection_stop\.(?:retry_started|retry_outcome|not_retried) [^"]*)"/g)].map((m) => m[1]);
    assert.equal(formats.length, 7, "the retry lines of stop_coverage.rs");
    const reasons = list("RETRY_REASONS");
    const outcomes = list("RETRY_OUTCOMES");
    const lines = [];
    for (const format of formats) {
        const fill = (value) => format.replace(/\{(?:lane|name)\}/, "notes").replace("{cause}", "repair_exhausted")
            .replace("{reason}", value).replace("{outcome}", value);
        for (const value of format.includes("{reason}") ? reasons : format.includes("{outcome}") ? outcomes : [null]) lines.push(fill(value));
    }
    const report = scan(t, lines.map((l) => line(l)));
    assert.equal(report.projectionStop.unknown, 0);
    assert.equal(report.projectionStop.retry.malformed, 0);
    const rows = [...report.projectionStop.retry.started, ...report.projectionStop.retry.outcomes, ...report.projectionStop.retry.notRetried];
    assert.equal(rows.reduce((s, r) => s + r.count, 0), lines.length);
    assert.doesNotMatch(JSON.stringify(rows), /unlisted_value/);
    // The reasons and outcomes are the literals of the source; the other
    // literals there are causes, provider codes and the attribute's word.
    const literals = [...source.matchAll(/"([a-z_]+)"/g)].map((m) => m[1]);
    const known = new Set([...outcomes, ...list("PROVIDER_CODES"), ...retryCauses(), "snake_case"]);
    same(reasons, literals.filter((l) => !known.has(l)), "reasons");
    same(outcomes, [...source.matchAll(/finish_retry\(i, &lane\.kind, "([a-z_]+)"\)/g)].map((m) => m[1]), "outcomes");
    // The lane is the scheduler's key.
    same(list("RETRY_LANES"), [...between(text("../src-tauri/src/projection_scheduler.rs"), "fn projection_kind_key(", "\n}\n").matchAll(/"([a-z_]+)"/g)].map((m) => m[1]), "lanes");
});

test("a retry's cause is one the app can name", () => {
    const speech = text("../src-tauri/src/speech/mod.rs");
    const terminal = [...speech.matchAll(/StopFailure::terminal\("([a-z_]+)"\)/g)].map((m) => m[1]);
    assert.ok(terminal.length > 0);
    for (const code of [...terminal, "unknown"]) assert.ok(retryCauses().includes(code), code);
    // A terminal failure that takes the apply code names one of the apply codes.
    assert.match(speech, /_ => crate::projection_scheduler::StopFailure::terminal\(error_code\)/);
    assert.match(stopSource(), /lane\.last_failure\.map_or\("unknown", \|failure\| failure\.code\)/);
});

test("the file logger's lines are counted with their closed values", (t) => {
    const report = scan(t, [
        line("logging/level_applied level=INFO"), line("logging/level_applied level=TRACE"),
        line("logging/file_enabled mode=archive"), line("logging/archives_purged"),
        line("logging/file_enabled mode=synthetic"), line(`logging/level_applied level=${canary}`),
        line("logging/archives_purged now"), line("logging/file_enabled"),
        // Another logging/ message is not one of these.
        line("logging/open_log_file_failed"),
    ]);
    assert.deepEqual(report.logging, {
        fileEnabled: { lines: 2, mode: { archive: 1, overwrite: 0, unlisted_value: 1 } },
        levelApplied: { lines: 2, level: { OFF: 0, ERROR: 0, WARN: 0, INFO: 1, DEBUG: 0, TRACE: 1, unlisted_value: 0 } },
        archivesPurged: 1,
        malformed: 3,
    });
    assert.deepEqual(summarize(t, [], { "log-live.json": report, "log-relaunch.json": report }).logging.relaunch, report.logging);
});

test("the file logger's lines in the source have the forms the scan reads", () => {
    const logging = text("../src-tauri/src/logging/mod.rs");
    assert.ok(logging.includes('log::info!("logging/level_applied level={lvl}");'));
    assert.ok(logging.includes('log::info!("logging/file_enabled mode={}", mode.as_str());'));
    assert.ok(logging.includes('log::info!("logging/archives_purged");'));
    same(list("LOGGING_MODES"), [...between(logging, "pub fn as_str(self)", "\n    }\n").matchAll(/=> "([a-z_]+)"/g)].map((m) => m[1]), "modes");
    // `{lvl}` is a log::LevelFilter, whose Display is one of these words.
    assert.match(logging, /let lvl = parse_level\(level_str\);/);
    same(list("LOGGING_LEVELS"), [...between(logging, "pub fn parse_level(", "\n}\n").matchAll(/LevelFilter::(\w+)/g)].map((m) => m[1].toUpperCase()), "levels");
});

// ── The #663 regrade items ─────────────────────────────────────────────────
test("the failed jobs split at the forced reconnect carry names that say so, and the old names stay", (t) => {
    const failed = line("Projection job generation failed lane=notes", "WARN");
    const report = scan(t, [failed, line("Deepgram test hook: forced reconnect"), failed, failed]);
    const key = "projection_generation_failed kind=Notes error_code=none";
    assert.deepEqual(report.projectionProblemsBeforeForcedReconnect, { [key]: 1 });
    assert.deepEqual(report.projectionProblemsAfterForcedReconnect, { [key]: 2 });
    assert.deepEqual([report.projectionProblemsBefore, report.projectionProblemsAfter],
        [report.projectionProblemsBeforeForcedReconnect, report.projectionProblemsAfterForcedReconnect]);
});

test("the timing fields are reported beside the ones whose origins the runbook states", (t) => {
    const { checks } = summarize(t, [
        { phase: "live", kind: "firstTranscript", msFromStart: 9000, msFromLive: 7000 },
        { phase: "live", kind: "stop", toReadyMs: 1200, toReadyFromStopClickMs: 1450, captureS: 180 },
    ]);
    assert.deepEqual([checks.a.firstTranscriptMs, checks.a.firstTranscriptFromLiveMs], [9000, 7000]);
    assert.deepEqual([checks.f.toReadyMs, checks.f.toReadyFromStopClickMs], [1200, 1450]);
});

test("Notes and Timeline lens item counts are compared with the saved counts, reported only", (t) => {
    const lens = (phase, name, items) => ({ phase, kind: "lens", lens: name, state: "loaded", notices: [], items });
    const { checks } = summarize(t, [
        { phase: "live", kind: "sample", stage: "post-stop+120s", t: 1, notes: { notes: 5, active: 3 }, timeline: { entries: 4, total: 9 } },
        lens("live", "notes", 3), lens("live", "timeline", 2), lens("relaunch", "notes", 3),
        { phase: "relaunch", kind: "relaunchRow", notes: { notes: 5, active: 3 }, timeline: { entries: 4, total: 9 } },
    ]);
    assert.deepEqual(checks.g.notesLensMatchesSaved, { afterStop: true, afterRelaunch: true });
    // The relaunch's Timeline lens was never read: not measured.
    assert.deepEqual(checks.g.timelineLensMatchesSaved, { afterStop: false, afterRelaunch: null });
    assert.deepEqual([checks.g.lensesAfterStop.notes.items, checks.g.lensesAfterStop.timeline.items, checks.g.lensesAfterStop.graph.items],
        [3, 2, undefined]);
});

const jsdom = createRequire(import.meta.url).resolve("jsdom");
test("the Notes and Timeline lenses report the items they list", (t) => {
    const dir = dirFor(t);
    const steps = driver.slice(driver.indexOf("/** Classify one Sessions-detail lens"), driver.indexOf("/**\n * Show the whole transcript lens"));
    const file = join(dir, "lens.ts");
    writeFileSync(file, `
const { JSDOM } = require(${JSON.stringify(jsdom)});
const { window } = new JSDOM("<body></body>");
globalThis.window = window;
globalThis.document = window.document;
const LABELS = ["E1 Host", "E1 Guest"];
const browser = { execute: async (fn, ...args) => fn(...args) };
document.body.innerHTML = '<div id="sessions-lens-panel-notes"><ul>' +
  '<li data-note-id="a" class="ag-card">${canary}</li><li data-note-id="b">x</li><li data-note-id="c">y</li></ul></div>' +
  '<div id="sessions-lens-panel-timeline"><button data-testid="seek-timeline-block">a</button>' +
  '<button data-testid="seek-timeline-edge-badge">1</button><button data-testid="seek-timeline-block">b</button></div>' +
  '<div id="sessions-lens-panel-graph"><canvas></canvas></div>';
${steps}
console.log(JSON.stringify([await lensState("notes"), await lensState("timeline"), await lensState("graph")]));
`);
    const [notes, timeline, graph] = JSON.parse(bun([file]));
    assert.deepEqual([notes.state, notes.items], ["loaded", 3]);
    assert.deepEqual([timeline.state, timeline.items], ["loaded", 2]);
    assert.equal("items" in graph, false);
    assert.doesNotMatch(JSON.stringify([notes, timeline, graph]), /CANARY/);
    // The selectors and the cap are the components'.
    assert.match(text("../src/components/NotesPanel.tsx"), /<li data-note-id=\{note\.id\}/);
    assert.match(text("../src/components/SeekTimeline.tsx"), /data-testid="seek-timeline-block"/);
    assert.match(text("../src/components/SeekTimeline.tsx"), /const MAX_BLOCKS = TRANSCRIPT_WINDOW_SIZE;/);
    assert.match(text("../src/session/reviewStore.ts"), /command: "build_session_timeline_cmd",\n\s*\/\/[^\n]*\n\s*args: \(sessionId\) => \(\{ sessionId, limit: TRANSCRIPT_WINDOW_SIZE \}\)/);
    const cap = text("../src/constants/transcript.ts").match(/export const TRANSCRIPT_WINDOW_SIZE = (\d+);/)[1];
    assert.ok(driver.includes(`call("build_session_timeline_cmd", { sessionId: a.sessionId, limit: ${cap} })`));
    // The Notes lens lists the notes that are not invalidated.
    assert.match(text("../src/components/NotesPanel.tsx"), /\(note\) => note\.valid_until_ms == null,/);
});

// Git's own bash, which runs run.sh. A bare "bash" can be another system's.
const gitBash = process.platform === "win32"
    ? join(spawnSync("git", ["--exec-path"], { encoding: "utf8" }).stdout?.trim() ?? "", "../../../bin/bash.exe")
    : "bash";
const kitFiles = ["run.sh", "audio.py", "wdio.conf.ts", "session.e2e.ts", "logscan.ts", "summarize.ts"];

test("run.json holds the build's identity, taken before the driver files enter the checkout", (t) => {
    const dir = dirFor(t);
    const kit = join(dir, "kit");
    const checkout = join(dir, "checkout");
    mkdirSync(kit);
    mkdirSync(checkout);
    for (const f of kitFiles.slice(1)) writeFileSync(join(kit, f), `kit file ${f}\n`);
    const app = join(dir, "audio-graph.exe");
    writeFileSync(app, "synthetic app bytes");
    const git = (...args) => assert.equal(spawnSync("git", ["-C", checkout, ...args], { encoding: "utf8" }).status, 0, args.join(" "));
    git("init", "-q");
    writeFileSync(join(checkout, "tracked.txt"), "x");
    git("add", "tracked.txt");
    git("-c", "user.name=Kit Test", "-c", "user.email=kit@example.invalid", "-c", "commit.gpgsign=false", "commit", "-q", "-m", "fixture");
    const fn = runSh.match(/\nbuild_identity\(\) \{\n[\s\S]*?\n\}\n/)[0];
    const identity = () => {
        const result = spawnSync(gitBash, ["-c", `set -Eeuo pipefail\n${fn}\nbuild_identity`], { encoding: "utf8", timeout: 60000,
            env: { ...process.env, KIT: kit.replaceAll("\\", "/"), APP: app.replaceAll("\\", "/"), CHECKOUT: checkout.replaceAll("\\", "/") } });
        assert.equal(result.status, 0, result.stderr);
        return JSON.parse(result.stdout);
    };
    const sha = (path) => createHash("sha256").update(readFileSync(path)).digest("hex");
    const clean = identity();
    assert.equal(clean.app_sha256, sha(app));
    assert.deepEqual(Object.keys(clean.kit_sha256), kitFiles);
    // A kit file that is not there has no hash.
    assert.equal(clean.kit_sha256["run.sh"], null);
    assert.equal(clean.kit_sha256["summarize.ts"], sha(join(kit, "summarize.ts")));
    assert.match(clean.commit, /^[0-9a-f]{40}$/);
    assert.equal(clean.tree_clean, true);
    writeFileSync(join(checkout, "untracked.txt"), "y");
    assert.equal(identity().tree_clean, false);
    // Where run.sh takes it: before the driver directory is made, and into run.json.
    assert.ok(runSh.indexOf("BUILD_JSON=$(build_identity) || BUILD_JSON=null") < runSh.indexOf('mkdir "$DRV" || die'));
    assert.ok(runSh.indexOf("BUILD_JSON=$(build_identity)") < runSh.indexOf("WDIO_LIVE=$(run_phase live)"));
    assert.match(runSh, /"config_files_unchanged":%s,"config_files_changed_group":"%s","profile_credentials_empty":%s,"startup_code":"none","build":%s\}\\n'/);
    assert.match(runSh, /"\$BUILD_JSON" \\\n {4}> "\$EV\/run\.json"/);
});

test("question notifications after each rename are reported beside the graded zero", (t) => {
    const { checks } = summarize(t, [
        { phase: "live", kind: "nameResult", t: 100, label: "E1 Host", outcome: "renamed", verified: true, questionToastsAtRename: 2 },
        { phase: "live", kind: "nameResult", t: 101, label: "E1 Guest", outcome: "renamed", verified: true, questionToastsAtRename: 3 },
        { phase: "live", kind: "sample", stage: "post-stop+120s", t: 300,
            dom: { observedToasts: { "info:question_anon": 4, "info:question_named": 1, "error:other": 3 } } },
    ]);
    assert.deepEqual(checks.c.questionToastsAfterRename, [3, 2]);
    assert.equal(checks.c.questionToastsWithRenamedAnonLabel, 0);
    // A run that ended before the 120 s sample has no count: its last sample may be from before the rename.
    const cut = summarize(t, [
        { phase: "live", kind: "sample", stage: "live", t: 90, dom: { observedToasts: { "info:question_anon": 1 } } },
        { phase: "live", kind: "nameResult", t: 100, label: "E1 Host", outcome: "renamed", verified: true, questionToastsAtRename: 2 },
        { phase: "live", kind: "nameResult", t: 101, label: "E1 Guest", outcome: "renamed", verified: true, questionToastsAtRename: 3 },
    ]);
    assert.deepEqual(cut.checks.c.questionToastsAfterRename, [null, null]);
});
