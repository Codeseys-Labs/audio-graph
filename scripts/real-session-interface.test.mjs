// Offline tests for the run kit's reconnect-interface steps. The driver's own
// functions, page reads included, run against a stand-in page whose markup
// follows SpeakerIdentityPanel and LiveTranscript. No app is launched.
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { createRequire } from "node:module";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";

const text = (path) => readFileSync(new URL(path, import.meta.url), "utf8").replaceAll("\r\n", "\n");
const runbook = text("../docs/ops/real-session-runbook.md");
const block = (name) => runbook.match(new RegExp(`<!-- kit: ${name.replaceAll(".", "\\.")} -->\\n\`{3}\\w+\\n([\\s\\S]*?)\\n\`{3}\\n`))[1];
const driver = block("session.e2e.ts");
const summarizer = block("summarize.ts");
const steps = driver.slice(driver.indexOf("// ── The restart notice and one re-link"), driver.indexOf("describe(`real session"));
const checkout = fileURLToPath(new URL("../", import.meta.url));
const jsdom = createRequire(import.meta.url).resolve("jsdom");

function dirFor(t) {
    const dir = mkdtempSync(join(tmpdir(), "ag-interface-"));
    t.after(() => rmSync(dir, { recursive: true, force: true }));
    return dir;
}
function bun(args, env) {
    const output = spawnSync("bun", args, { encoding: "utf8", timeout: 60000, env: { ...process.env, ...env } });
    assert.equal(output.status, 0, output.error?.message ?? output.stderr);
    return JSON.parse(output.stdout);
}

// ── The stand-in page ──────────────────────────────────────────────────────
// Two speakers: one named before the restart, one new after it. Every click
// changes the state and renders the page again.
const harness = `
import { readFileSync } from "node:fs";
import { join } from "node:path";
const { JSDOM } = require(${JSON.stringify(jsdom)});
const scenario = JSON.parse(process.argv[2]);
const dom = new JSDOM("<body></body>");
const { window } = dom;
globalThis.document = window.document;
let clock = 1000;
Date.now = () => clock;
const LABELS = ["E1 Host", "E1 Guest"];
const SHOW_EARLIER_MAX_PRESSES = 25;
const records = [];
const record = (kind, data = {}) => records.push({ kind, ...data });
const state = { renameTargets: scenario.renameTargets ?? [] };
const readState = () => state;
const writeState = (patch) => Object.assign(state, patch);
const required = () => ${JSON.stringify(checkout)};
const assertPlayerAlive = () => {};
const playerPause = async (ms) => { clock += ms; };
// The late re-link is set by the scenario alone, never by this machine.
delete process.env.RS_RELINK_MIN_S;
delete process.env.RS_RELINK_MAX_S;
Object.assign(process.env, scenario.env ?? {});
// The saved-graph reads around a rename are tested on their own; here they are only numbered.
let graphReads = 0;
const graphSpeakerRead = async () => ({ read: ++graphReads });
const recordGraphAtRename = async (sessionId, target, cluster, before) =>
    record("graphSpeakerAtRename", { target, before, after: await graphSpeakerRead(sessionId, cluster) });
// The in-page note reducer is tested on its own; here it is only recognized.
const collectNotesEvidence = "note-reducer";
const noteReads = [];
// The speaker's anonymous label reaches a note at noteShowsAtMs after the start.
function noteCount(args) {
    noteReads.push({ atMs: clock - 1000, key: args.linked, countOnly: args.countOnly, links: app.links });
    if (scenario.exportRefused) throw new Error("export refused");
    const showing = clock - 1000 >= (scenario.noteShowsAtMs ?? Infinity) ? 2 : 0;
    return { evidence: { notesShowingLinkedLabel: app.links > 0 ? scenario.notesAfterLink ?? showing : showing } };
}
async function waitFor(pred, timeoutMs, stepMs = 500) {
    const began = clock;
    while (clock - began < timeoutMs) {
        if (await pred()) return clock - began;
        clock += stepMs;
    }
    return null;
}
const app = {
    first: { speaker_id: "0", label: scenario.firstLabel ?? "Speaker 1", state: scenario.firstState ?? "anonymous", spans: 9 },
    second: { speaker_id: "1", label: "Speaker 2", state: "anonymous", spans: 4 },
    linked: false, undo: false, renaming: false, status: "", alert: false, drawer: false, focus: null,
    revealed: false, links: 0, undos: 0, saves: 0, closes: 0, wrongClicks: 0, reread: false, typed: "",
};
const restartedAt = clock + (scenario.restartAfterMs ?? 3000);
const restarted = () => clock >= restartedAt;
const key = (c) => "deepgram:timeline:" + c.speaker_id;
const esc = (s) => s.replaceAll('"', "&quot;");
const review = () => scenario.review ?? null;
function rows() {
    const named = app.first.label;
    const after = app.linked && !scenario.linkChangesNothing ? named : app.second.label;
    const list = ['<div data-segment-id="a"><span class="ag-label">' + named + '</span></div>',
        '<div data-segment-id="b"><span class="ag-label">' + (app.links && scenario.linkTakesOldRow ? "Speaker 9" : named) + '</span></div>'];
    if (restarted() && !scenario.noMarker) list.push('<p data-testid="speaker-restart-marker">restart</p>');
    const gone = scenario.rowsLeaveAfter !== undefined && app.links + app.undos >= scenario.rowsLeaveAfter;
    if (restarted() && !scenario.noRowsAfter && !scenario.oneSpeaker && !gone) {
        list.push('<div data-segment-id="c"><span class="ag-label">' + after + '</span></div>',
            '<div data-segment-id="d"><span class="ag-label">' + after + '</span></div>');
    }
    // Rows that arrive during the steps. They are not the tracked ones.
    for (const [id, from, label] of scenario.arriving ?? []) {
        if (app.links + app.undos >= from) list.push('<div data-segment-id="' + id + '"><span class="ag-label">' + label + '</span></div>');
    }
    // Rows of the new speaker that arrive with time: [id, ms after the start].
    for (const [id, atMs] of scenario.timed ?? []) {
        if (clock - 1000 >= atMs) list.push('<div data-segment-id="' + id + '"><span class="ag-label">' + after + '</span></div>');
    }
    return list.join("");
}
const quickButton = (name, does = "link") =>
    '<button data-testid="speaker-quick-link" data-do="' + does + '" aria-label="' + esc(name) + '">Same as</button>';
function card(c, quick) {
    const renaming = app.renaming && c === app.first;
    const gone = (scenario.linkGoneAtClick && app.reread) || clock - 1000 >= (scenario.linkGoneAfterMs ?? Infinity);
    return '<li data-cluster-key="' + key(c) + '" tabindex="-1" aria-label="' + c.label + '">' +
        (renaming ? '<input aria-label="New name"><button data-do="save">Save name</button>'
            : scenario.noRenameButton ? "" : '<button data-do="rename">Rename</button>') +
        (quick && !gone ? quickButton(quick) + (scenario.twinButton && app.reread ? quickButton(quick, "wrong") : "") : "") +
        "</li>";
}
// A speaker the panel adds above the others when it reads its list again.
const newcomer = () => '<li data-cluster-key="deepgram:timeline:7" tabindex="-1" aria-label="Speaker 7">' +
    '<button data-do="wrong">Rename</button>' + quickButton("Same as " + app.first.label + ": link Speaker 7", "wrong") + "</li>";
function render() {
    const pinned = !scenario.drawer;
    const open = pinned || app.drawer;
    const offer = restarted() && !scenario.oneSpeaker && !app.linked && app.first.state === "user_confirmed";
    const cards = (scenario.rereadAtClick && app.reread ? newcomer() : "") + (scenario.noSpeakers ? "" : card(app.first, null)) +
        (restarted() && !scenario.oneSpeaker && !app.linked
            ? card(app.second, offer ? "Same as " + app.first.label + ": link " + app.second.label : null) : "");
    const panel = '<section aria-label="Speaker identity" tabindex="-1">' +
        (offer && !scenario.noNotice ? '<div data-testid="speaker-restart-notice"></div>' : "") +
        (app.alert ? '<p role="alert">refused</p>' : "") + '<p role="status">' + app.status + "</p>" +
        (app.undo ? '<button data-testid="speaker-link-undo" data-do="undo">Undo</button>' : "") +
        "<ul>" + cards + "</ul></section>";
    const shownReview = review();
    const earlierHidden = shownReview?.markerBehindControl && !app.revealed;
    const reviewRows = earlierHidden ? '<div data-segment-id="d"><span class="ag-label">' + app.first.label + "</span></div>" : null;
    document.body.innerHTML = shownReview
        ? '<div id="sessions-lens-panel-transcript">' +
            (earlierHidden ? '<div data-testid="transcript-window-notice"><button data-do="earlier">Show 3 earlier segments</button></div>' : "") +
            '<div role="log">' + (reviewRows ?? shownReview.rows) + "</div></div>"
        : (open ? panel : "") +
            (pinned || scenario.noTrigger ? "" : '<div class="shell-drawer-trigger shell-drawer-trigger--aside"><button aria-label="Speakers" data-do="open"></button></div>') +
            (app.drawer ? '<button aria-label="Close speakers panel" data-do="close"></button>' : "") +
            '<div role="log">' + rows() + "</div>";
    if (app.focus) document.querySelector(app.focus)?.focus();
}
function act(what) {
    if (what === "open") app.drawer = true;
    if (what === "close") { app.drawer = false; app.closes++; }
    if (what === "rename") app.renaming = true;
    if (what === "wrong") app.wrongClicks++;
    if (what === "save") {
        app.saves++;
        const value = app.typed;
        app.renaming = false;
        if (scenario.renameRefused) app.alert = true;
        else Object.assign(app.first, { label: value, state: "user_confirmed" });
    }
    if (what === "link") {
        app.links++;
        app.linked = true;
        app.undo = !scenario.noUndo;
        app.focus = scenario.focusAfterLink === "body" ? null : '[data-testid="speaker-link-undo"]';
    }
    if (what === "undo") {
        app.undos++;
        app.undo = false;
        if (!scenario.undoChangesNothing) app.linked = false;
        app.focus = 'li[data-cluster-key="' + key(app.second) + '"]';
    }
    if (what === "earlier") app.revealed = true;
}
function wrap(find) {
    const element = () => { render(); return find(); };
    return {
        isExisting: async () => Boolean(element()),
        isDisplayed: async () => Boolean(element()),
        waitForEnabled: async () => {},
        clearValue: async () => { element().value = ""; },
        setValue: async (value) => { element().value = value; app.typed = value; },
        click: async () => {
            const target = element();
            if (!target) throw new Error("no element");
            act(target.getAttribute("data-do"));
        },
        $: async (inner) => wrap(() => query(find(), inner)[0] ?? null),
    };
}
function query(root, selector) {
    if (!root) return [];
    const byText = selector.match(/^button=(.*)$/);
    if (byText) return [...root.querySelectorAll("button")].filter((b) => b.textContent === byText[1]);
    return [...root.querySelectorAll(selector)];
}
// A click made in the page itself, as the driver's one-call clicks are.
document.addEventListener("click", (event) => act(event.target.getAttribute("data-do")));
// The list is read again between two driver calls: before any click by position
// or in the page, it may differ from what the last read showed.
const reread = () => { if (restarted()) app.reread = true; };
const $ = async (selector) => wrap(() => query(document, selector)[0] ?? null);
const $$ = async (selector) => { reread(); render(); return query(document, selector).map((_, i) => wrap(() => query(document, selector)[i])); };
let reads = 0;
const browser = {
    execute: async (fn, ...args) => {
        reads++;
        if (scenario.pageFailsFrom && app.links >= scenario.pageFailsFrom) throw new Error("page gone");
        if (String(fn).includes(".click()")) reread();
        render();
        return fn(...args);
    },
    tauri: { execute: async (fn, args) => fn === collectNotesEvidence ? noteCount(args)
        : (scenario.noSpeakers ? [] : [app.first, app.second].map((c) => ({
            cluster: { provider: "deepgram", timeline_id: "timeline", speaker_id: c.speaker_id },
            label: c.label, span_count: c.spans, state: c.state }))) },
};
`;
const harnessRun = `
const out = {};
if (scenario.run === "rename") out.renamed = await renameForReconnect("fixture");
if (scenario.run === "relink") {
    if (scenario.name !== null) Object.assign(app.first, { label: scenario.name, state: "user_confirmed" });
    await interfaceStep("notice", (step) => relinkThroughInterface(scenario.name, clock, step, "fixture"));
}
if (scenario.run === "review") await interfaceStep("review", () => reviewRestart(scenario.name));
if (scenario.run === "pure") out.value = eval(scenario.expression);
console.log(JSON.stringify({ ...out, records, app, state, noteReads, spentMs: clock - 1000 }));
process.exit(0);
`;
function run(t, scenario) {
    const dir = dirFor(t);
    const file = join(dir, "steps.ts");
    writeFileSync(file, `${harness}\n${steps}\n${harnessRun}`);
    return bun([file, JSON.stringify(scenario)]);
}
const only = (result, kind) => {
    const found = result.records.filter((row) => row.kind === kind);
    assert.equal(found.length, 1, `${kind}: ${found.length}`);
    const { kind: _, ...data } = found[0];
    return data;
};

// ── Pure functions ─────────────────────────────────────────────────────────
const row = (id, label) => ({ marker: false, id, label });
const marker = { marker: true, id: null, label: null };

test("a restart marker is not a transcript row", (t) => {
    const items = [row("a", "Kit Speaker A"), marker, row("b", "Speaker 2"), marker, row("c", "Speaker 3"), row("d", null)];
    const { value } = run(t, { run: "pure", expression: `aroundMarker(${JSON.stringify(items)})` });
    assert.equal(value.markers, 2);
    // Split at the last marker: the one the forced reconnect left.
    assert.deepEqual(value.before.map((r) => r.id), ["a", "b"]);
    assert.deepEqual(value.after.map((r) => r.id), ["c", "d"]);
    const none = run(t, { run: "pure", expression: `aroundMarker(${JSON.stringify([row("a", "x")])})` }).value;
    assert.deepEqual([none.markers, none.before.length, none.after.length], [0, 1, 0]);
});

test("the quick link chosen is the one whose speaker has the most rows", (t) => {
    const links = [
        { key: "k0", speaker: "Speaker 2", accessible: "Same as E1 Host: link Speaker 2" },
        { key: "k1", speaker: "Speaker 3", accessible: "Same as E1 Host: link Speaker 3" },
        { key: "k2", speaker: "Speaker 3", accessible: "Same as E1 Guest: link Speaker 3" },
        { key: "k3", speaker: "Speaker 4", accessible: "Same as E1 Hostess: link Speaker 4" },
    ];
    const after = [row("a", "Speaker 3"), row("b", "Speaker 3"), row("c", "Speaker 2"), row("d", "Speaker 4"), row("e", "Speaker 4"), row("f", "Speaker 4")];
    const call = (name) => run(t, { run: "pure", expression: `pickQuickLink(${JSON.stringify(links)}, ${JSON.stringify(after)}, ${JSON.stringify(name)})` }).value;
    assert.deepEqual([call("E1 Host").key, call("E1 Host").rows], ["k1", 2]);
    assert.equal(call("Kit Speaker A"), null);
});

test("an earlier row that left the page is not measured", (t) => {
    const items = JSON.stringify([row("a", "E1 Host"), row("b", "Speaker 2")]);
    const call = (id) => run(t, { run: "pure", expression: `stillShows(${items}, ${JSON.stringify(id)}, "E1 Host")` }).value;
    assert.deepEqual([call("a"), call("b"), call("gone"), call(null)], [true, false, null, null]);
});

// ── The rename before the reconnect ────────────────────────────────────────
test("a name already given to the largest speaker is used, and nothing is renamed", (t) => {
    const result = run(t, { run: "rename", firstLabel: "E1 Host", firstState: "user_confirmed", renameTargets: [{ slot: 0 }] });
    assert.deepEqual(result.renamed, { result: "done", name: "E1 Host", by: "run_label" });
    assert.equal(result.app.saves, 0);
});

for (const [name, scenario, expected, saves] of [
    ["is renamed through the panel", {}, { result: "done", name: "Kit Speaker A", by: "kit_name" }, 1],
    ["is renamed through the drawer when the panel is not pinned", { drawer: true }, { result: "done", name: "Kit Speaker A", by: "kit_name" }, 1],
    ["cannot be renamed without the control", { noRenameButton: true }, { result: "control_missing", name: null, by: null }, 0],
    ["is refused", { renameRefused: true }, { result: "refused", name: null, by: null }, 1],
    ["does not exist", { noSpeakers: true }, { result: "no_speaker", name: null, by: null }, 0],
]) {
    test(`the largest speaker ${name}`, (t) => {
        const result = run(t, { run: "rename", ...scenario });
        assert.deepEqual(result.renamed, expected);
        assert.equal(result.app.saves, saves);
        assert.ok(result.spentMs <= 91000, String(result.spentMs));
        // Only a rename that was saved records the saved graph around it: one read before the rename, one after.
        assert.deepEqual(result.records.filter((row) => row.kind === "graphSpeakerAtRename"), expected.result === "done"
            ? [{ kind: "graphSpeakerAtRename", target: "kit_speaker", before: { read: 1 }, after: { read: 2 } }] : []);
    });
}

// ── The re-link ────────────────────────────────────────────────────────────
const relink = (t, scenario = {}) => run(t, { run: "relink", name: "E1 Host", ...scenario });

test("link, undo and link again, with what the page showed each time", (t) => {
    const result = relink(t);
    assert.deepEqual(only(result, "reconnectNotice"), { noticeSeen: true, noticeMs: 3000, markerSeen: true, markerMs: 3000, markers: 1 });
    assert.deepEqual(only(result, "reconnectLink"), { result: "done", labelCategory: "anonymous", trackedRows: 2,
        trackedPresent: 2, trackedNamed: 2, undoPresent: true, focusAfterLink: "undo", beforeMarkerKept: true });
    assert.deepEqual(only(result, "reconnectUndo"), { undoGone: true, cardBack: true, cardsBefore: 1, cardsAfter: 2,
        focusAfterUndo: "card", trackedPresent: 2, trackedNamed: 0 });
    assert.deepEqual(only(result, "reconnectRelink"), { result: "done", trackedPresent: 2, trackedNamed: 2 });
    // Kept for check c's Notes read, in private state only.
    assert.equal(result.state.linkedCluster, "deepgram:timeline:1");
    assert.deepEqual([result.app.links, result.app.undos, result.app.linked], [2, 1, true]);
    // No speaker label reaches a record.
    assert.doesNotMatch(JSON.stringify(result.records), /E1 |Speaker \d|timeline|"[a-d]"/);
});

test("the drawer is used and closed again when the panel is not pinned", (t) => {
    const result = relink(t, { drawer: true });
    assert.equal(only(result, "reconnectRelink").result, "done");
    assert.deepEqual([result.app.drawer, result.app.closes], [false, 1]);
});

test("with one speaker there is no quick link, within the two bounded waits", (t) => {
    const result = relink(t, { oneSpeaker: true });
    assert.deepEqual(only(result, "reconnectLink"), { result: "no_quick_link" });
    assert.equal(only(result, "reconnectNotice").noticeSeen, false);
    assert.equal(result.app.links, 0);
    assert.ok(result.spentMs >= 240000 && result.spentMs < 242000, String(result.spentMs));
});

test("a notice or marker that never comes is recorded as not seen", (t) => {
    assert.deepEqual(only(relink(t, { noNotice: true }), "reconnectNotice").noticeSeen, false);
    const unmarked = only(relink(t, { noMarker: true }), "reconnectNotice");
    assert.deepEqual([unmarked.noticeSeen, unmarked.markerSeen, unmarked.markerMs, unmarked.markers], [true, false, null, 0]);
});

test("a link that changes no row, or takes the earlier row's name away, is recorded", (t) => {
    const unchanged = only(relink(t, { linkChangesNothing: true }), "reconnectLink");
    assert.deepEqual([unchanged.trackedPresent, unchanged.trackedNamed], [2, 0]);
    assert.equal(only(relink(t, { linkTakesOldRow: true }), "reconnectLink").beforeMarkerKept, false);
});

test("an Undo that reverts nothing leaves the rows named", (t) => {
    const undo = only(relink(t, { undoChangesNothing: true }), "reconnectUndo");
    assert.deepEqual([undo.trackedNamed, undo.cardBack], [2, false]);
});

test("no Undo ends the steps there", (t) => {
    const result = relink(t, { noUndo: true });
    const link = only(result, "reconnectLink");
    assert.deepEqual([link.result, link.undoPresent, link.focusAfterLink], ["undo_missing", false, "body"]);
    assert.equal(result.records.filter((r) => ["reconnectUndo", "reconnectRelink"].includes(r.kind)).length, 0);
});

test("without a test name only the notice and marker are read", (t) => {
    const result = relink(t, { name: null });
    assert.deepEqual(only(result, "reconnectLink"), { result: "no_test_name" });
    assert.equal(result.app.links, 0);
});

test("a page error is recorded by step and goes no further", (t) => {
    const result = relink(t, { pageFailsFrom: 1, drawer: true });
    assert.deepEqual(only(result, "reconnectInterfaceError"), { step: "link" });
    assert.deepEqual([result.app.drawer, result.app.closes], [false, 1]);
});

// The steps' own records, graded by the summary with a good review.
const graded = (t, result) => checkI(t, {
    reconnectNotice: null, reconnectLink: null, reconnectUndo: null, reconnectRelink: null,
}, "reconnect", result.records.map((r) => ({ ...r, phase: "live" }))).i.result;

test("rows that arrive during the steps change no verdict", (t) => {
    // A named row from the other connection's speaker after Undo: counts over
    // the whole transcript would read as Undo not reverting.
    const result = relink(t, { arriving: [["e", 1, "Speaker 2"], ["f", 2, "E1 Host"], ["g", 2, "E1 Host"], ["h", 2, "E1 Host"]] });
    assert.equal(only(result, "reconnectUndo").trackedNamed, 0);
    assert.equal(graded(t, result), "pass");
});

test("a new named row does not stand in for the rows the link was about", (t) => {
    const result = relink(t, { linkChangesNothing: true, arriving: [["e", 1, "E1 Host"]] });
    assert.deepEqual([only(result, "reconnectLink").trackedPresent, only(result, "reconnectLink").trackedNamed], [2, 0]);
    assert.equal(graded(t, result), "fail");
});

for (const [name, rowsLeaveAfter] of [["the link", 1], ["Undo", 2], ["the second link", 3]]) {
    test(`tracked rows that left the page by ${name} are not measured`, (t) => {
        const result = relink(t, { rowsLeaveAfter, arriving: [["e", 1, "E1 Host"]] });
        const step = only(result, ["reconnectLink", "reconnectUndo", "reconnectRelink"][rowsLeaveAfter - 1]);
        assert.deepEqual([step.trackedPresent, step.trackedNamed], [0, 0]);
        assert.equal(graded(t, result), "not_testable");
    });
}

test("a link with no row of that speaker yet is not measured", (t) => {
    const result = relink(t, { noRowsAfter: true });
    assert.equal(only(result, "reconnectLink").trackedRows, 0);
    assert.equal(graded(t, result), "not_testable");
});

test("the speaker's own button is clicked after the panel re-reads its list", (t) => {
    const result = relink(t, { rereadAtClick: true });
    assert.deepEqual([result.app.wrongClicks, result.app.links], [0, 2]);
    assert.equal(only(result, "reconnectRelink").result, "done");
});

for (const [name, scenario] of [["left the page", { linkGoneAtClick: true }], ["reads the same as another", { twinButton: true }]]) {
    test(`a quick link that ${name} before the click is not clicked`, (t) => {
        const result = relink(t, scenario);
        assert.deepEqual(only(result, "reconnectLink"), { result: "link_gone" });
        assert.deepEqual([result.app.wrongClicks, result.app.links, result.state.linkedCluster ?? null], [0, 0, null]);
        assert.equal(graded(t, result), "not_testable");
    });
}

test("a panel that cannot be opened ends the steps at once", (t) => {
    const result = relink(t, { drawer: true, noTrigger: true });
    assert.deepEqual(result.records, [{ kind: "reconnectLink", result: "panel_unavailable" }]);
    assert.equal(result.spentMs, 0);
    assert.equal(graded(t, result), "not_testable");
});

// ── The late re-link (#257) ────────────────────────────────────────────────
// The stand-in's restart, and so its notice, is 3 s after the forced reconnect.
const lateEnv = (minS, maxS) => ({ RS_RELINK_MIN_S: String(minS), ...(maxS === undefined ? {} : { RS_RELINK_MAX_S: String(maxS) }) });
const late = (t, scenario = {}) => relink(t, { env: lateEnv(60, 300), ...scenario });
const sequence = (result) => result.records.map((r) => r.kind).filter((kind) => kind !== "reconnectLateLinkAfter");

test("the late re-link is off unless set: no wait, no extra read, no extra record", (t) => {
    const result = relink(t);
    assert.deepEqual(result.records.map((r) => r.kind), ["reconnectNotice", "reconnectLink", "reconnectUndo", "reconnectRelink"]);
    assert.deepEqual(result.noteReads, []);
    assert.ok(result.spentMs < 10000, String(result.spentMs));
});

test("a note that shows the label early still waits for the minimum since the notice", (t) => {
    const result = late(t, { noteShowsAtMs: 0, notesAfterLink: 1, timed: [["e", 40000]] });
    const row = only(result, "reconnectLateLink");
    assert.deepEqual([row.reason, row.minS, row.maxS, row.notesAtLink, row.linked], ["note_shows_label", 60, 300, 2, true]);
    // 60 s after the notice, to the click.
    assert.ok(row.sinceNoticeMs >= 60000 && row.sinceNoticeMs < 61000, String(row.sinceNoticeMs));
    assert.ok(row.waitedMs >= 59000 && row.waitedMs <= 60000, String(row.waitedMs));
    // Rows are read after the wait: the one that arrived during it counts, here and in what the link tracks.
    assert.equal(row.rowsAtLink, 3);
    assert.equal(only(result, "reconnectLink").trackedRows, 3);
    // The same sequence, only later.
    assert.deepEqual(sequence(result), ["reconnectNotice", "reconnectLateLink", "reconnectLink", "reconnectUndo", "reconnectRelink"]);
    assert.deepEqual([result.app.links, result.app.undos, result.app.linked], [2, 1, true]);
    assert.equal(graded(t, result), "pass");
    // Every read is of the speaker about to be linked, through the count-only path.
    assert.ok(result.noteReads.every((r) => r.key === "deepgram:timeline:1" && r.countOnly === true));
    assert.doesNotMatch(JSON.stringify(result.records), /E1 |Speaker \d|timeline|"[a-e]"/);
});

test("the notes are counted again 30 s after the link that stays", (t) => {
    const result = late(t, { noteShowsAtMs: 0, notesAfterLink: 1 });
    const after = only(result, "reconnectLateLinkAfter");
    assert.equal(after.notes, 1);
    assert.ok(after.sinceLinkMs >= 30000 && after.sinceLinkMs < 31000, String(after.sinceLinkMs));
    const last = result.noteReads.at(-1);
    assert.equal(last.links, 2, "read after the second link");
    assert.deepEqual(result.records.map((r) => r.kind).slice(-2), ["reconnectRelink", "reconnectLateLinkAfter"]);
});

test("past the minimum it waits until a note shows the label", (t) => {
    const result = late(t, { noteShowsAtMs: 95000 });
    const row = only(result, "reconnectLateLink");
    assert.equal(row.reason, "note_shows_label");
    // The notice is at 3 s; the first read at or after 95 s sees it, reads being 10 s apart.
    assert.ok(row.sinceNoticeMs >= 92000 && row.sinceNoticeMs < 102000, String(row.sinceNoticeMs));
    assert.equal(result.noteReads.filter((r) => r.links === 0).length, Math.round(row.waitedMs / 10000) + 1);
});

test("with no note showing the label it links at the maximum wait anyway", (t) => {
    const result = late(t, { env: lateEnv(60, 125) });
    const row = only(result, "reconnectLateLink");
    assert.deepEqual([row.reason, row.notesAtLink, row.linked], ["max_wait", 0, true]);
    assert.ok(row.sinceNoticeMs >= 125000 && row.sinceNoticeMs < 126000, String(row.sinceNoticeMs));
    assert.equal(only(result, "reconnectRelink").result, "done");
    assert.equal(graded(t, result), "pass");
});

test("the maximum wait is 300 s when only the minimum is set", (t) => {
    const row = only(late(t, { env: lateEnv(60) }), "reconnectLateLink");
    assert.deepEqual([row.maxS, row.reason], [300, "max_wait"]);
    assert.ok(row.sinceNoticeMs >= 300000 && row.sinceNoticeMs < 301000, String(row.sinceNoticeMs));
});

test("an export that cannot be read is not the same as no note", (t) => {
    const result = late(t, { env: lateEnv(10, 40), exportRefused: true });
    const row = only(result, "reconnectLateLink");
    assert.deepEqual([row.reason, row.notesAtLink, row.linked], ["notes_unreadable", null, true]);
    assert.equal(only(result, "reconnectLateLinkAfter").notes, null);
    assert.equal(only(result, "reconnectRelink").result, "done");
});

test("without a notice there is nothing to wait from, and it links at once", (t) => {
    const result = late(t, { noNotice: true, noteShowsAtMs: 0 });
    const row = only(result, "reconnectLateLink");
    assert.deepEqual([row.reason, row.waitedMs, row.sinceNoticeMs], ["no_notice", 0, null]);
    // The notice wait itself ran its 120 s; none was added.
    assert.ok(result.noteReads[0].atMs < 121000, String(result.noteReads[0].atMs));
});

test("a quick link that left during the wait is recorded as gone, with no count after", (t) => {
    const result = late(t, { noteShowsAtMs: 0, linkGoneAfterMs: 30000 });
    assert.deepEqual([only(result, "reconnectLateLink").linked, only(result, "reconnectLink").result], [false, "link_gone"]);
    assert.equal(result.records.filter((r) => r.kind === "reconnectLateLinkAfter").length, 0);
    assert.deepEqual([result.app.links, result.state.linkedCluster ?? null], [0, null]);
});

test("a link with no Undo is still counted 30 s later", (t) => {
    const result = late(t, { noteShowsAtMs: 0, noUndo: true, notesAfterLink: 4 });
    assert.equal(only(result, "reconnectLink").result, "undo_missing");
    assert.equal(only(result, "reconnectLateLinkAfter").notes, 4);
});

test("the summary reports the late re-link beside check i and never grades it", (t) => {
    const sample = { kind: "sample", phase: "live", stage: "post-stop+120s", notesSpeakerRefs: { notesShowingLinkedLabel: 2 } };
    const row = { kind: "reconnectLateLink", phase: "live", minS: 60, maxS: 300, reason: "max_wait", waitedMs: 5, notesAtLink: 0,
        rowsAtLink: 0, sinceNoticeMs: 6, linked: true };
    const after = { kind: "reconnectLateLinkAfter", phase: "live", notes: 7, sinceLinkMs: 30001 };
    const { i } = checkI(t, {}, "reconnect", [sample, row, after]);
    const { kind: _, phase: __, ...fields } = row;
    assert.deepEqual(i.lateLink, { ...fields, after: { notes: 7, sinceLinkMs: 30001 } });
    // "At the end of the run" is the count the +120 s sample already carries.
    assert.deepEqual(i.notesShowingLinkedLabel, { stopPlus120: 2, reload: null });
    assert.equal(i.result, "pass");
    assert.equal(checkI(t).i.lateLink, null);
});

// ── Review after the relaunch ──────────────────────────────────────────────
const reviewMarker = JSON.parse(text("../src/i18n/locales/en.json")).speakerIdentity.reconnect.reviewMarker;
const reviewRows = (markerText) => '<div data-segment-id="a"><span class="ag-label">E1 Host</span></div>' +
    `<p data-testid="speaker-restart-marker">${markerText}</p>` +
    '<div data-segment-id="c"><span class="ag-label">E1 Host</span></div>';

test("review: the marker text is compared with the review string", (t) => {
    const equal = only(run(t, { run: "review", name: "E1 Host", firstLabel: "E1 Host", review: { rows: reviewRows(reviewMarker) } }), "reconnectReview");
    assert.deepEqual(equal, { markers: 1, namedAfterMarker: 1, presses: 0, textEqual: true, quickLinks: 0, notices: 0 });
    const live = JSON.parse(text("../src/i18n/locales/en.json")).speakerIdentity.reconnect.marker;
    const other = only(run(t, { run: "review", name: "E1 Host", review: { rows: reviewRows(live) } }), "reconnectReview");
    assert.equal(other.textEqual, false);
});

test("review: earlier rows are shown until a marker is in the page", (t) => {
    const result = only(run(t, { run: "review", name: "E1 Host", firstLabel: "E1 Host",
        review: { markerBehindControl: true, rows: reviewRows(reviewMarker) } }), "reconnectReview");
    assert.deepEqual([result.presses, result.markers, result.textEqual, result.namedAfterMarker], [1, 1, true, 1]);
});

// ── Check i ────────────────────────────────────────────────────────────────
const good = {
    reconnectRename: { renameBeforeReconnect: "done", testName: "run_label" },
    reconnectNotice: { noticeSeen: true, noticeMs: 900, markerSeen: true, markerMs: 800, markers: 1 },
    reconnectLink: { result: "done", trackedRows: 2, trackedPresent: 2, trackedNamed: 2, undoPresent: true, focusAfterLink: "body",
        beforeMarkerKept: true },
    reconnectUndo: { undoGone: true, cardBack: true, cardsBefore: 1, cardsAfter: 2, focusAfterUndo: "other", trackedPresent: 2,
        trackedNamed: 0 },
    reconnectRelink: { result: "done", trackedPresent: 2, trackedNamed: 2 },
    reconnectReview: { markers: 1, namedAfterMarker: 2, presses: 0, textEqual: true, quickLinks: 0, notices: 0 },
};
function checkI(t, patch = {}, mode = "reconnect", extra = []) {
    const dir = dirFor(t);
    mkdirSync(join(dir, "evidence"));
    const script = join(dir, "summarize.ts");
    writeFileSync(script, summarizer);
    const rows = Object.entries({ ...good, ...patch }).filter(([, data]) => data !== null)
        .map(([kind, data]) => ({ kind, phase: kind === "reconnectReview" ? "relaunch" : "live", at: "x", t: 1, ...data }));
    writeFileSync(join(dir, "evidence", "metrics.jsonl"), [...rows, ...extra].map((r) => JSON.stringify(r)).join("\n"));
    writeFileSync(join(dir, "evidence", "run.json"), JSON.stringify({ mode }));
    return bun([script, dir]).checks;
}
const changed = (kind, data) => ({ [kind]: { ...good[kind], ...data } });

test("check i passes when everything held, whatever the focus did", (t) => {
    const checks = checkI(t);
    assert.equal(checks.i.result, "pass");
    assert.deepEqual(checks.i.link, good.reconnectLink);
    assert.deepEqual(checks.i.review, good.reconnectReview);
    assert.deepEqual(checks.i.errors, []);
    assert.deepEqual(Object.keys(checks), ["a", "b", "c", "d", "e", "f", "g", "h", "i"]);
});

for (const [name, patch, expected] of [
    ["the notice was missing", changed("reconnectNotice", { noticeSeen: false }), "fail"],
    ["the marker was missing", changed("reconnectNotice", { markerSeen: false }), "fail"],
    ["the link changed no tracked row", changed("reconnectLink", { trackedNamed: 0 }), "fail"],
    ["the link changed only some tracked rows", changed("reconnectLink", { trackedNamed: 1 }), "fail"],
    ["the earlier row lost the name", changed("reconnectLink", { beforeMarkerKept: false }), "fail"],
    ["no earlier row could be read", changed("reconnectLink", { beforeMarkerKept: null }), "not_testable"],
    ["no Undo was offered", { ...changed("reconnectLink", { undoPresent: false }), reconnectUndo: null, reconnectRelink: null }, "fail"],
    // One row kept the name: only Undo's rows rule sees it.
    ["Undo did not revert", changed("reconnectUndo", { trackedNamed: 1 }), "fail"],
    ["the Undo control stayed", changed("reconnectUndo", { undoGone: false }), "fail"],
    ["the separated speaker's card did not come back", changed("reconnectUndo", { cardBack: false }), "fail"],
    ["Undo did nothing to the control or the cards", changed("reconnectUndo", { undoGone: false, cardsAfter: 1, cardBack: false }), "fail"],
    ["the second link did not put it back", changed("reconnectRelink", { trackedNamed: 0 }), "fail"],
    ["the second link offered no Undo", changed("reconnectRelink", { result: "undo_missing" }), "fail"],
    ["the second link was not offered", changed("reconnectRelink", { result: "no_quick_link" }), "fail"],
    ["Undo was never recorded", { reconnectUndo: null, reconnectRelink: null }, "not_testable"],
    ["the review marker text was not equal", changed("reconnectReview", { textEqual: false }), "fail"],
    ["review had no marker", changed("reconnectReview", { markers: 0 }), "fail"],
    ["no named row after the marker in review", changed("reconnectReview", { namedAfterMarker: 0 }), "fail"],
    ["review was not read", { reconnectReview: null }, "not_testable"],
    ["no quick link appeared", { reconnectLink: { result: "no_quick_link" }, reconnectUndo: null, reconnectRelink: null }, "not_measured"],
    ["there was no speaker to name", { reconnectRename: { renameBeforeReconnect: "no_speaker" }, reconnectLink: { result: "no_test_name" } }, "not_measured"],
    // The app has no earlier speaker to offer, so it can show no notice.
    ["there was no speaker to name and so no notice", { reconnectRename: { renameBeforeReconnect: "no_speaker" },
        reconnectNotice: { noticeSeen: false, noticeMs: null, markerSeen: false, markerMs: null, markers: 0 },
        reconnectLink: { result: "no_test_name" }, reconnectUndo: null, reconnectRelink: null }, "not_measured"],
    ["the rename was refused and there was no notice", { reconnectRename: { renameBeforeReconnect: "refused" },
        ...changed("reconnectNotice", { noticeSeen: false }), reconnectLink: { result: "no_test_name" } }, "fail"],
    ["the rename was refused", { reconnectRename: { renameBeforeReconnect: "refused" }, reconnectLink: { result: "no_test_name" } }, "not_testable"],
    ["no quick link and no notice", { ...changed("reconnectNotice", { noticeSeen: false }), reconnectLink: { result: "no_quick_link" } }, "fail"],
    ["the steps never ran", { reconnectNotice: null, reconnectLink: null }, "not_testable"],
    ["a step error before the link", { reconnectLink: null, reconnectUndo: null, reconnectRelink: null }, "not_testable"],
]) {
    test(`check i: ${name}`, (t) => {
        assert.equal(checkI(t, patch).i.result, expected);
    });
}

test("notes showing the linked speaker's old label are counted and never graded", (t) => {
    const sample = { kind: "sample", phase: "live", stage: "post-stop+120s", notesSpeakerRefs: { notesShowingLinkedLabel: 3 } };
    const { i } = checkI(t, {}, "reconnect", [sample]);
    assert.deepEqual(i.notesShowingLinkedLabel, { stopPlus120: 3, reload: null });
    assert.equal(i.result, "pass");
});

test("check i is not applicable outside the reconnect profile", (t) => {
    for (const mode of ["long", "smoke"]) assert.deepEqual(checkI(t, {}, mode).i, { result: "not_applicable" });
});

test("a reconnect-smoke run has check i like a reconnect run", (t) => {
    assert.equal(checkI(t, {}, "reconnect-smoke").i.result, "pass");
    assert.equal(checkI(t, changed("reconnectUndo", { trackedNamed: 1 }), "reconnect-smoke").i.result, "fail");
});

// ── The modes run.sh takes ─────────────────────────────────────────────────
// Git's own bash, which runs run.sh. A bare "bash" can be another system's.
const gitBash = process.platform === "win32"
    ? join(spawnSync("git", ["--exec-path"], { encoding: "utf8" }).stdout?.trim() ?? "", "../../../bin/bash.exe")
    : "bash";
const runSh = block("run.sh");
const modeCase = runSh.match(/^MODE=\$\{1:-\}\n[\s\S]*?^esac\n/m)[0];
const sourceRule = runSh.match(/^RS_AUDIO_SOURCE=\$\{[\s\S]*?\|\| die "[^"\n]*"\n/m)[0];
/** Run only run.sh's mode selection; nothing after it is executed. */
const select = (mode, script = "", env = {}) => spawnSync(gitBash, ["-c",
    `set -eu\ndie() { echo "$*" >&2; exit 1; }\n${modeCase}${script}`, "run.sh", mode],
    { encoding: "utf8", env: { ...process.env, ...env } });
const values = (mode) => {
    const result = select(mode, 'echo "$CAPTURE_MIN $NAME_AT_MIN $SAMPLE_S $FORCE_RECONNECT_AT_MIN"');
    assert.equal(result.status, 0, result.stderr);
    return result.stdout.trim().split(" ").map(Number);
};

test("each mode sets its capture, naming, sampling and reconnect values", () => {
    assert.deepEqual(values("smoke"), [3, 1.5, 15, 0]);
    assert.deepEqual(values("long"), [25, 8, 20, 0]);
    assert.deepEqual(values("reconnect"), [25, 8, 20, 12]);
    assert.deepEqual(values("reconnect-smoke"), [11, 1.5, 15, 3.5]);
});

test("an unknown mode is refused", () => {
    for (const mode of ["reconnect-smok", "reconnect-smoke-2", ""]) {
        const result = select(mode, "echo accepted");
        assert.equal(result.status, 64, `${mode}: ${result.stdout}${result.stderr}`);
        assert.match(result.stderr, /preflight\|smoke\|long\|reconnect\|reconnect-smoke/);
    }
});

test("the rehearsal audio is accepted in the reconnect modes only", () => {
    const status = (mode) => select(mode, sourceRule, { RS_AUDIO_SOURCE: "notes_fixture" }).status;
    assert.deepEqual(["reconnect", "reconnect-smoke", "smoke", "long"].map(status), [0, 0, 1, 1]);
});

test("reconnect-smoke holds every interface wait before the naming step's last chance", () => {
    const [captureMin, nameAtMin, sampleS, forceAtMin] = values("reconnect-smoke");
    const relinkSteps = steps.slice(steps.indexOf("async function relinkThroughInterface"), steps.indexOf("/** Run one interface step."));
    const press = Number(steps.match(/async function pressOnCard\([^)]*timeoutMs = (\d+)\)/)[1]);
    // In source order. A press with no argument takes pressOnCard's default.
    const waits = [...relinkSteps.matchAll(/forcedAt \+ (\d+) - Date\.now\(\)|, (\d{5,6}), (?:500|1000)\)|pressOnCard\(chosen\.key, chosen\.accessible(?:, (\d+))?\)/g)]
        .map((m) => Number(m[1] ?? m[2] ?? m[3] ?? press));
    assert.deepEqual(waits, [120000, 120000, press, 30000, 30000, 30000, 30000]);
    const total = waits.reduce((a, b) => a + b, 0) / 1000;
    assert.equal(total, 370);
    const latestEnd = forceAtMin * 60 + sampleS + total;
    assert.ok(nameAtMin < forceAtMin);
    assert.ok(latestEnd <= captureMin * 60 - 30, `${latestEnd} s`);
    // One minute less would not hold them.
    assert.ok(latestEnd > (captureMin - 1) * 60 - 30, `${latestEnd} s`);
});

// ── The product's markup, which the stand-in page follows ──────────────────
const panel = text("../src/components/SpeakerIdentityPanel.tsx");
const transcript = text("../src/components/LiveTranscript.tsx");
const app = text("../src/App.tsx");
const english = JSON.parse(text("../src/i18n/locales/en.json"));

test("only transcript rows carry data-segment-id; the marker does not", () => {
    const rendered = [...transcript.matchAll(/^\s+data-segment-id=\{/gm)];
    assert.equal(rendered.length, 1);
    const at = transcript.indexOf('data-testid="speaker-restart-marker"');
    assert.ok(at > 0);
    assert.doesNotMatch(transcript.slice(at, transcript.indexOf("</p>", at)), /data-segment-id/);
    assert.match(transcript, /role="log"/);
    assert.match(transcript, /isReview\s*\?\s*"speakerIdentity\.reconnect\.reviewMarker"/);
});

test("the selectors and strings the driver uses are the product's", () => {
    // Attributes on their own JSX line: the component also names them in selectors.
    for (const needle of ['data-testid="speaker-restart-notice"', 'data-testid="speaker-quick-link"',
        'data-testid="speaker-link-undo"', "data-cluster-key={key}", "aria-label={cluster.label}",
        'aria-label={t("speakerIdentity.label")}']) assert.ok(panel.split("\n").some((line) => line.trim() === needle), needle);
    assert.equal(english.speakerIdentity.label, "Speaker identity");
    assert.equal(english.speakerIdentity.rename, "Rename");
    assert.equal(english.speakerIdentity.renameSave, "Save name");
    assert.equal(english.speakerIdentity.reconnect.link, "Same as {{name}}: link {{speaker}}");
    assert.equal(english.shellLayout.speakersClose, "Close speakers panel");
    assert.match(app, /shell-drawer-trigger--aside/);
    assert.match(app, /closeLabel=\{t\("shellLayout\.speakersClose"\)\}/);
});
