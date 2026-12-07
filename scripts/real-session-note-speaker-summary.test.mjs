import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";

const runbook = fileURLToPath(new URL("../docs/ops/real-session-runbook.md", import.meta.url));
const canary = "synthetic-private-CANARY";
const labels = ["E1 Host", "E1 Guest"];
const counts = {
    spans_visited: 10, anchors_resolved: 2, resolved: 2, no_winner: 0,
    moved: 0, divided: 0, unconfirmed: 0, bad_label: 0,
};
const writerFields = {
    references_stored: 2, speaker_repairs: 1, clamped_atoms: 1,
    numbered_labels_accepted: 0, first_draft_kept: 0, offer_collisions: 0,
};
const content = readFileSync(runbook, "utf8").replaceAll("\r\n", "\n");
const extractor = content.match(/bun -e '\n([\s\S]*?)\n' docs\/ops\/real-session-runbook\.md/)[1];

function extractedKit(t) {
    const dir = mkdtempSync(join(tmpdir(), "audio-graph-note-summary-"));
    t.after(() => rmSync(dir, { recursive: true, force: true }));
    const kit = join(dir, "kit");
    const ev = join(dir, "evidence");
    mkdirSync(kit);
    mkdirSync(ev);
    mkdirSync(join(dir, "private"));
    assert.equal(execFileSync("bun", ["-e", extractor, runbook, kit], { encoding: "utf8" }).trim(), "wrote 6 kit files");
    return { dir, kit, ev };
}

function json(dir, name, value) {
    writeFileSync(join(dir, name), JSON.stringify(value));
}

test("records the speaker chips after revealing the earlier transcript rows", (t) => {
    const { kit } = extractedKit(t);
    const driver = readFileSync(join(kit, "session.e2e.ts"), "utf8");
    const lensReview = driver.match(/async function reviewLenses\([\s\S]*?\n}\n/)[0];
    const probe = join(kit, "lens-probe.ts");
    writeFileSync(probe, [
        "let expanded = false;",
        "const rows = [];",
        "const $ = async () => ({click: async () => {}, waitForDisplayed: async () => {}, waitForExist: async () => {}, getAttribute: async () => 'true', isExisting: async () => true});",
        "const lensState = async () => ({state: 'loaded', chips: expanded ? {'E1 Host': 1, 'E1 Guest': 1} : {'Speaker 2': 2}});",
        "const firstSegmentAccess = async () => { expanded = true; return {firstSavedMounted: true, presses: 1}; };",
        "const record = (_, row) => rows.push(row);",
        lensReview,
        "await reviewLenses('fixture');",
        "console.log(JSON.stringify(rows[0]));",
    ].join("\n"));
    const observed = JSON.parse(execFileSync("bun", [probe], { encoding: "utf8" }));
    assert.equal(observed.lens, "transcript");
    assert.equal(observed.access.firstSavedMounted, true);
    assert.deepEqual(observed.chips, { "E1 Host": 1, "E1 Guest": 1 });
});

function scan(kit, ev, lines, suffix = "live") {
    const data = join(ev, "data-" + suffix);
    mkdirSync(join(data, "logs"), { recursive: true });
    writeFileSync(join(data, "logs", "audio-graph.log"), lines.join("\n"));
    const stdout = execFileSync("bun", [join(kit, "logscan.ts"), data, "1"], { encoding: "utf8" });
    assert.equal(stdout.includes(canary), false);
    const report = JSON.parse(stdout);
    json(ev, "log-" + suffix + ".json", report);
    return report;
}

const movement = (kind, fields = writerFields, legacyId = null) => "[2026-11-29 12:00:00.000 DEBUG audio_graph_lib::speech] " +
    "Projection job movement counts " + (legacyId ? "job_id=" + legacyId + " " : "") +
    "kind=" + kind + " no_op_filtered=0 notes_outline_entries=0 " +
    Object.entries(fields).map(([k, v]) => k + "=" + v).join(" ");
const suspended = "[2026-11-29 12:00:00.000 DEBUG audio_graph_lib::llm::executor] speaker_ref_repair_suspended";
const forced = "[2026-11-29 12:00:00.000 INFO audio_graph_lib::speech] Deepgram test hook: forced reconnect";
const reconnecting = "[2026-11-29 12:00:00.000 WARN audio_graph_lib::speech] Deepgram session: reconnecting (attempt 1)";

// Import from the exact extracted driver. Re-evaluate the transpiled function
// the way WebdriverIO does so an accidental dependency on driver scope fails.
const invokeDriver = [
    'import { appendFileSync, readFileSync } from "node:fs";',
    'import { webcrypto } from "node:crypto";',
    'globalThis.describe = () => {};',
    'globalThis.window = { crypto: webcrypto };',
    'const { collectNotesEvidence } = await import(process.argv[2]);',
    'const probe = new Function("return (" + collectNotesEvidence.toString() + ")")();',
    'const cases = JSON.parse(readFileSync(process.argv[3], "utf8"));',
    'const responses = await Promise.all(cases.map(({ bundle, artifact, args }) => probe({',
    '  core: { invoke: async (cmd) => { appendFileSync(process.argv[4], cmd + ","); return cmd === "export_session_bundle" ? bundle : artifact; } },',
    '}, args)));',
    'console.log(JSON.stringify(responses));',
].join("\n");

function driverCases({ kit, ev, dir }, cases) {
    const driver = join(kit, "session.e2e.ts");
    const extracted = readFileSync(driver, "utf8");
    const exported = "\nexport { collectNotesEvidence };\n";
    // A second read of one kit must not export it twice.
    if (!extracted.endsWith(exported)) writeFileSync(driver, extracted + exported);
    const launcher = join(kit, "fixture.mjs");
    writeFileSync(launcher, invokeDriver);
    const input = join(ev, "input.json");
    json(ev, "input.json", cases);
    const calls = join(ev, "calls.txt");
    writeFileSync(calls, "");
    const output = execFileSync("bun", [launcher, driver, input, calls], { encoding: "utf8", env: {
        ...process.env, RS_PHASE: "fixture", RS_RUN: dir, RS_APP: "fixture",
    } });
    assert.equal(output.includes(canary), false);
    return JSON.parse(output);
}

function fixture() {
    const cluster = (i, timeline_id = "system") => ({ provider: "deepgram", timeline_id, speaker_id: String(i) });
    const origin = [cluster(0), cluster(1), cluster(0, "mic")];
    const sessionId = "fixture-session-" + canary;
    const ref = (i, start = 0, owner = i) => ({
        start, end: start + 9, fallback: "Speaker " + (i + 1), k: "key" + i + canary,
        anchor: { origin: origin[owner] },
    });
    const legacy = { prompt_id: "projection_patch_v1" };
    const v2 = { prompt_id: "projection_patch_v2" };
    const repair = { prompt_id: "projection_patch_repair_v2" };
    const note = (id, provenance, title, body, fields = {}) => ({ id, provenance, title, body, ...fields });
    const notes = [
        note("a", v2, "🔬 Speaker 1 agreed", "", { title_speaker_refs: [ref(0, 2)],
            blocks: [{ text: "Speaker 2 agreed", speaker_refs: [ref(1)] },
                { text: "Speaker 1 redacted", speaker_refs: [ref(0)], valid_until_ms: 0 }] }),
        note("b", repair, canary, "E1 Guest is plain prose.\r\nLoudspeaker 1; Speaker 2a; _speaker 1."),
        note("c", legacy, "SPEAKER 1", "Speaker 2"),
        note("d", v2, "SPEAKER 2", "Speaker 1", { valid_until_ms: 0 }),
        note("e", repair, "Unconfirmed", "Speaker 3 agreed"),
    ];
    const diarization_events = origin.flatMap((c, i) => {
        const initial = { ...c, span_id: "span" + i, speaker_label: "Speaker " + (i + 1) };
        if (i >= 2) return [initial];
        return [initial, { ...initial, speaker_label: labels[i], identity: {
            state: "user_confirmed", person_ref: canary, cluster_ref: c,
        } }];
    });
    const args = { sessionId, labels, targets: origin.slice(0, 2).map((c, slot) => ({ slot, cluster: c })), key: Array(32).fill(11) };
    const bundle = { session_id: sessionId, diarization_events, notes: { last_sequence: 4, notes },
        notes_display: [{ id: "a", title: "🔬 E1 Host agreed", body: "E1 Guest agreed" }] };
    const artifact = { notes: { last_sequence: 4 }, speaker_revision: diarization_events.length,
        speaker_labels: { [ref(0).k]: labels[0], [ref(1).k]: labels[1] },
        speaker_resolve_stats: { ...counts, unexpected: canary } };
    return { bundle, artifact, args, ref };
}

test("exact six-file kit and WebView reducer grade display, provenance, refs and digest without text", (t) => {
    const kit = extractedKit(t);
    assert.deepEqual(readdirSync(kit.kit).sort(), ["audio.py", "logscan.ts", "run.sh", "session.e2e.ts", "summarize.ts", "wdio.conf.ts"]);
    const good = fixture();
    const same = fixture();
    same.bundle.notes.notes[1].body = same.bundle.notes.notes[1].body.replaceAll("\r\n", "\n");
    const bad = fixture();
    bad.bundle.notes_display[0].body = "Speaker 2 agreed";
    delete bad.artifact.speaker_labels[bad.ref(1).k];
    bad.artifact.speaker_resolve_stats = { ...counts, resolved: 1, moved: 1 };
    bad.bundle.notes.notes[1].body = "(SPEAKER\t2); speaker  1's; Speaker 1; Speaker 1a; Speaker 3; " + canary;
    const missing = fixture();
    missing.bundle.notes_display = [];
    const wrongCluster = fixture();
    wrongCluster.bundle.notes.notes[0].blocks[0].speaker_refs[0] = wrongCluster.ref(1, 0, 2);
    const staleResolver = fixture();
    staleResolver.artifact.speaker_revision -= 1;
    const old = fixture();
    old.args.targets = [];
    old.args.key = [];
    const results = driverCases(kit, [good, same, bad, missing, wrongCluster, staleResolver, old]);
    assert.deepEqual(results[0].evidence, {
        complete: true, activeV2Notes: 3, notesWithNoReference: 2, prohibitedMatches: 0,
        unresolvedReferenceMatches: 0, namedReferences: [1, 1], resolver: counts, notesShowingLinkedLabel: null,
    });
    assert.match(results[0].digest, /^[a-f0-9]{64}$/);
    assert.equal(results[0].digest === results[1].digest, true);
    assert.equal(results[0].digest === results[2].digest, false);
    assert.equal(results[2].evidence.prohibitedMatches, 4);
    assert.equal(results[2].evidence.unresolvedReferenceMatches, 1);
    assert.deepEqual(results[2].evidence.namedReferences, [1, 0]);
    assert.equal(results[3].evidence.complete, false);
    assert.equal(results[3].evidence.prohibitedMatches, 0);
    assert.deepEqual(results[3].evidence.namedReferences, [null, null]);
    assert.equal(results[3].digest, null);
    assert.deepEqual(results[4].evidence.namedReferences, [1, 0]);
    assert.equal(results[5].evidence.resolver, null);
    assert.deepEqual(results[6].evidence.namedReferences, [null, null]);
    assert.equal(results[6].digest, null);
});

// Check i links a speaker of the new connection into a renamed one. Its spans
// are then user-confirmed under the target's cluster, with their own origin.
test("a linked speaker's old label is counted apart and prohibits nothing", (t) => {
    const kit = extractedKit(t);
    const linkedFixture = () => {
        const linked = fixture();
        const target = linked.args.targets[0].cluster;
        const origin = { provider: "deepgram", timeline_id: "system:connection-2", speaker_id: "7" };
        const initial = { ...origin, span_id: "later", speaker_label: "Speaker 9" };
        linked.bundle.diarization_events.push(initial,
            { ...initial, speaker_label: labels[0], identity: { state: "user_confirmed", person_ref: canary, cluster_ref: target } });
        // Written between the reconnect and the link: the old label as plain text, twice in one note.
        linked.bundle.notes.notes.push({ id: "f", provenance: { prompt_id: "projection_patch_v2" }, title: "Speaker 9",
            body: "Speaker 9 agreed" });
        linked.artifact.speaker_revision = linked.bundle.diarization_events.length;
        linked.args.linked = [origin.provider, origin.timeline_id, origin.speaker_id].join(":");
        return linked;
    };
    const linked = linkedFixture();
    const unlinked = linkedFixture();
    delete unlinked.args.linked;
    const unknown = linkedFixture();
    unknown.args.linked = "deepgram:system:99";
    const [a, b, c] = driverCases(kit, [linked, unlinked, unknown]).map((result) => result.evidence);
    assert.deepEqual([a.prohibitedMatches, a.unresolvedReferenceMatches, a.notesShowingLinkedLabel], [0, 0, 1]);
    assert.deepEqual(a.namedReferences, [1, 1]);
    // Without the link's key nothing is counted for it, and it is still not prohibited.
    assert.deepEqual([b.prohibitedMatches, b.notesShowingLinkedLabel], [0, null]);
    assert.deepEqual([c.prohibitedMatches, c.notesShowingLinkedLabel], [0, null]);
    const { checks } = summaryFixture(kit, { stop: a, reload: { ...a, displayMatchesStop: true }, reconnect: true });
    assert.deepEqual([checks.c.result, checks.c.notesSpeakerRefs.result], ["pass", "pass"]);
    assert.deepEqual(checks.i.notesShowingLinkedLabel, { stopPlus120: 1, reload: 1 });
    assert.doesNotMatch(readFileSync(join(kit.ev, "metrics.jsonl"), "utf8"), /Speaker 9|connection-2/);
});

function passedRecord() {
    return {
        complete: true, activeV2Notes: 3, notesWithNoReference: 2, prohibitedMatches: 0,
        unresolvedReferenceMatches: 0, namedReferences: [1, 1], resolver: counts,
    };
}

// A saved graph whose node tied to each target shows its name (#735).
const tiedNamed = { tiedNodes: 1, tiedNamed: 1, tiedAnonymous: 0, tiedEdges: 1, tiedUpdatedBySequence: 4,
    oldLabelNodes: 0, oldLabelEdges: 0, oldLabelTied: 0, untiedPersonNamed: 0 };

function summaryFixture({ kit, ev, dir }, patch = {}) {
    const named = { "E1 Host": 4, "E1 Guest": 4 };
    const speakers = { host: tiedNamed, guest: tiedNamed };
    const post = { ...passedRecord(), ...patch.stop };
    const reload = { ...passedRecord(), displayMatchesStop: true, ...patch.reload };
    const live = (kind, fields) => ({ phase: "live", kind, ...fields });
    const records = [
        live("live", { audioCaptureFromS: 3 }),
        ...labels.map((label, i) => live("nameResult", {
            label, outcome: "renamed", verified: true, t: 480 + i, audioRenameFromS: 483 + i, audioRenameToS: 484 + i,
        })),
        live("sample", { stage: "live", t: 490, dom: { chips: named, observedToasts: {} }, materializedGraph: { speakers } }),
        live("stop", { captureS: 1500, audioCaptureToS: 1503 }),
        live("sample", { stage: "post-stop+120s", t: 1700, graph: { labelNodes: patch.liveNodes ?? [true, true] },
            materializedGraph: { labelNodes: [true, true], speakers },
            dom: { observedToasts: patch.toasts ?? {} }, notesSpeakerRefs: patch.legacy ? undefined : post }),
        { phase: "relaunch", kind: "relaunchRow", notesSpeakerRefs: patch.legacy ? undefined : reload, materializedGraph: { speakers } },
        { phase: "relaunch", kind: "lens", lens: "transcript", chips: named },
    ];
    if (patch.reconnect) records.push(live("forcedReconnect", { accepted: true }));
    if (patch.noReload) records.splice(6, 1);
    writeFileSync(join(ev, "metrics.jsonl"), records.map(JSON.stringify).join("\n"));
    json(ev, "run.json", { mode: patch.mode ?? (patch.reconnect ? "reconnect" : "long") });
    if (!patch.noCoverage) json(join(dir, "private"), "corpus-coverage.json", { before: [2, 2], after: [2, 3], extra: canary });
    const lines = patch.log ?? [movement("Notes")];
    const writer = scan(kit, ev, patch.reconnect ? [...lines, forced, reconnecting] : lines);
    const stdout = execFileSync("bun", [join(kit, "summarize.ts"), dir], { encoding: "utf8" });
    assert.equal(stdout.includes(canary), false);
    return { checks: JSON.parse(stdout).checks, writer };
}

for (const [name, patch, expectedC, expectedNotes] of [
    ["both snapshots and diagnostics agree", {}, "pass", "pass"],
    ["forced reconnect still counts in h", { reconnect: true }, "pass", "pass"],
    ["actual displayed fallback plus unavailable reload", {
        stop: { prohibitedMatches: 1, unresolvedReferenceMatches: 1, resolver: { ...counts, moved: 1 } },
        noReload: true,
        noCoverage: true,
    }, "fail", "fail"],
    ["missing one reference with qualified corpus", { stop: { namedReferences: [1, 0] } }, "fail", "fail"],
    ["missing one reference without qualified corpus", { stop: { namedReferences: [1, 0] }, noCoverage: true }, "not_testable", "not_testable"],
    ["display changes after reload", { reload: { displayMatchesStop: false } }, "fail", "fail"],
    ["missing reader diagnostics", { reload: { resolver: null } }, "not_testable", "not_testable"],
    ["old evidence remains readable", { legacy: true, log: [movement("Notes", {}, canary)] }, "not_testable", "not_testable"],
    ["missing reload", { noReload: true }, "not_testable", "not_testable"],
    ["missing corpus", { noCoverage: true }, "not_testable", "not_testable"],
    ["known graph failure despite missing Notes evidence", { legacy: true, liveNodes: [true, false] }, "fail", "not_testable"],
    ["known question-toast failure", { legacy: true, toasts: { "info:question_renamed_anon": 1 } }, "fail", "not_testable"],
]) {
    test("check c with " + name, (t) => {
        const { checks } = summaryFixture(extractedKit(t), patch);
        assert.equal(checks.c.result, expectedC);
        assert.equal(checks.c.notesSpeakerRefs.result, expectedNotes);
        if (patch.reconnect) {
            assert.equal(checks.h.result, "pass");
            assert.deepEqual(checks.h.forcedReconnect, { accepted: true, observed: 1 });
        }
        if (patch.stop?.prohibitedMatches) {
            assert.deepEqual(checks.c.notesSpeakerRefs.stopPlus120.prohibitedMatchCauses,
                { unresolvedReference: 1, otherOrUnattributed: 0, resolverClass: "moved" });
        }
    });
}

test("a reconnect-smoke run is graded as a reconnect run but never qualifies the corpus", (t) => {
    const { checks } = summaryFixture(extractedKit(t), { reconnect: true, mode: "reconnect-smoke" });
    // The same records qualify in a full run (the table above); counts are present.
    assert.equal(checks.c.notesSpeakerRefs.corpus.qualified, false);
    assert.deepEqual(checks.c.notesSpeakerRefs.corpus.commitments, [{ before: 2, after: 2 }, { before: 2, after: 3 }]);
    assert.equal(checks.c.notesSpeakerRefs.result, "not_testable");
    assert.deepEqual(checks.h.forcedReconnect, { accepted: true, observed: 1 });
    assert.equal(checks.h.result, "pass");
});

// The late re-link reads the notes during the capture: the export alone, and the
// same count of the linked speaker's label as the full read gives.
test("the count-only read reads the export alone and counts the same notes", (t) => {
    const kit = extractedKit(t);
    const linked = () => {
        const value = fixture();
        value.bundle.notes.notes.push({ id: "f", provenance: { prompt_id: "projection_patch_v2" }, title: "Speaker 3", body: "Speaker 3 agreed" });
        value.args.linked = "deepgram:mic:0";
        return value;
    };
    const full = linked();
    const [a] = driverCases(kit, [full]);
    assert.equal(readFileSync(join(kit.ev, "calls.txt"), "utf8"), "export_session_bundle,load_session_notes_artifacts_cmd,");
    const only = linked();
    Object.assign(only.args, { countOnly: true, targets: [], key: [] });
    const [b] = driverCases(kit, [only]);
    assert.equal(readFileSync(join(kit.ev, "calls.txt"), "utf8"), "export_session_bundle,");
    // Notes "e" and "f" show the label of the speaker whose key is linked.
    assert.equal(a.evidence.notesShowingLinkedLabel, 2);
    assert.equal(b.evidence.notesShowingLinkedLabel, 2);
    assert.equal(b.digest, null);
});

test("logscan captures only numeric Notes diagnostics and the closed suspension message", (t) => {
    const { checks, writer } = summaryFixture(extractedKit(t), { log: [
        movement("Graph"),
        movement("Notes"),
        movement("Notes", { ...writerFields, speaker_repairs: 2 }),
        movement("Notes", { ...writerFields, unexpected: canary }),
        suspended,
    ] });
    assert.deepEqual(writer.notesWriter, {
        notesMovementLines: 3, jobsWithDiagnostics: 1, totals: writerFields, repairsSuspended: true,
    });
    assert.equal(checks.c.notesSpeakerRefs.result, "not_testable");
});
