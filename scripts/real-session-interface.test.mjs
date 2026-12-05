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
const required = () => ${JSON.stringify(checkout)};
const assertPlayerAlive = () => {};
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
    revealed: false, links: 0, undos: 0, saves: 0, closes: 0,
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
    if (restarted() && !scenario.noRowsAfter && !scenario.oneSpeaker) {
        list.push('<div data-segment-id="c"><span class="ag-label">' + after + '</span></div>',
            '<div data-segment-id="d"><span class="ag-label">' + after + '</span></div>');
    }
    return list.join("");
}
function card(c, quick) {
    const renaming = app.renaming && c === app.first;
    return '<li data-cluster-key="' + key(c) + '" tabindex="-1" aria-label="' + c.label + '">' +
        (renaming ? '<input aria-label="New name"><button data-do="save">Save name</button>'
            : scenario.noRenameButton ? "" : '<button data-do="rename">Rename</button>') +
        (quick ? '<button data-testid="speaker-quick-link" data-do="link" aria-label="' + esc(quick) + '">Same as</button>' : "") +
        "</li>";
}
function render() {
    const pinned = !scenario.drawer;
    const open = pinned || app.drawer;
    const offer = restarted() && !scenario.oneSpeaker && !app.linked && app.first.state === "user_confirmed";
    const cards = (scenario.noSpeakers ? "" : card(app.first, null)) +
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
            (pinned ? "" : '<div class="shell-drawer-trigger shell-drawer-trigger--aside"><button aria-label="Speakers" data-do="open"></button></div>') +
            (app.drawer ? '<button aria-label="Close speakers panel" data-do="close"></button>' : "") +
            '<div role="log">' + rows() + "</div>";
    if (app.focus) document.querySelector(app.focus)?.focus();
}
function act(what) {
    if (what === "open") app.drawer = true;
    if (what === "close") { app.drawer = false; app.closes++; }
    if (what === "rename") app.renaming = true;
    if (what === "save") {
        app.saves++;
        const value = document.querySelector("input").value;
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
        setValue: async (value) => { const input = element(); input.value = value; const kept = value; document.querySelector("input").value = kept; app.typed = kept; },
        click: async () => {
            const target = element();
            if (!target) throw new Error("no element");
            const what = target.getAttribute("data-do");
            if (what === "save") { app.saves++; app.renaming = false;
                if (scenario.renameRefused) app.alert = true;
                else Object.assign(app.first, { label: app.typed, state: "user_confirmed" });
                return; }
            act(what);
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
const $ = async (selector) => wrap(() => query(document, selector)[0] ?? null);
const $$ = async (selector) => { render(); return query(document, selector).map((_, i) => wrap(() => query(document, selector)[i])); };
let reads = 0;
const browser = {
    execute: async (fn, ...args) => {
        reads++;
        if (scenario.pageFailsFrom && app.links >= scenario.pageFailsFrom) throw new Error("page gone");
        render();
        return fn(...args);
    },
    tauri: { execute: async () => (scenario.noSpeakers ? [] : [app.first, app.second].map((c) => ({
        cluster: { provider: "deepgram", timeline_id: "timeline", speaker_id: c.speaker_id },
        label: c.label, span_count: c.spans, state: c.state }))) },
};
`;
const harnessRun = `
const out = {};
if (scenario.run === "rename") out.renamed = await renameForReconnect("fixture");
if (scenario.run === "relink") {
    if (scenario.name !== null) Object.assign(app.first, { label: scenario.name, state: "user_confirmed" });
    await interfaceStep("notice", (step) => relinkThroughInterface(scenario.name, clock, step));
}
if (scenario.run === "review") await interfaceStep("review", () => reviewRestart(scenario.name));
if (scenario.run === "pure") out.value = eval(scenario.expression);
console.log(JSON.stringify({ ...out, records, app, spentMs: clock - 1000 }));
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
        { index: 0, speaker: "Speaker 2", accessible: "Same as E1 Host: link Speaker 2" },
        { index: 1, speaker: "Speaker 3", accessible: "Same as E1 Host: link Speaker 3" },
        { index: 2, speaker: "Speaker 3", accessible: "Same as E1 Guest: link Speaker 3" },
        { index: 3, speaker: "Speaker 4", accessible: "Same as E1 Hostess: link Speaker 4" },
    ];
    const after = [row("a", "Speaker 3"), row("b", "Speaker 3"), row("c", "Speaker 2"), row("d", "Speaker 4"), row("e", "Speaker 4"), row("f", "Speaker 4")];
    const call = (name) => run(t, { run: "pure", expression: `pickQuickLink(${JSON.stringify(links)}, ${JSON.stringify(after)}, ${JSON.stringify(name)})` }).value;
    assert.deepEqual([call("E1 Host").index, call("E1 Host").rows], [1, 2]);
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
    });
}

// ── The re-link ────────────────────────────────────────────────────────────
const relink = (t, scenario = {}) => run(t, { run: "relink", name: "E1 Host", ...scenario });

test("link, undo and link again, with what the page showed each time", (t) => {
    const result = relink(t);
    assert.deepEqual(only(result, "reconnectNotice"), { noticeSeen: true, noticeMs: 3000, markerSeen: true, markerMs: 3000, markers: 1 });
    assert.deepEqual(only(result, "reconnectLink"), { result: "done", labelCategory: "anonymous", speakerRows: 2, rowsBefore: 0,
        rowsAfter: 2, undoPresent: true, focusAfterLink: "undo", beforeMarkerKept: true });
    assert.deepEqual(only(result, "reconnectUndo"), { undoGone: true, cardsBefore: 1, cardsAfter: 2, focusAfterUndo: "card", rowsAfter: 0 });
    assert.deepEqual(only(result, "reconnectRelink"), { result: "done", rowsAfter: 2 });
    assert.deepEqual([result.app.links, result.app.undos, result.app.linked], [2, 1, true]);
    // No speaker label reaches a record.
    assert.doesNotMatch(JSON.stringify(result.records), /E1 |Speaker \d/);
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
    assert.deepEqual([unchanged.rowsBefore, unchanged.rowsAfter], [0, 0]);
    assert.equal(only(relink(t, { linkTakesOldRow: true }), "reconnectLink").beforeMarkerKept, false);
});

test("an Undo that reverts nothing leaves the rows named", (t) => {
    assert.equal(only(relink(t, { undoChangesNothing: true }), "reconnectUndo").rowsAfter, 2);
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
    reconnectLink: { result: "done", rowsBefore: 0, rowsAfter: 2, undoPresent: true, focusAfterLink: "body", beforeMarkerKept: true },
    reconnectUndo: { undoGone: true, cardsBefore: 1, cardsAfter: 2, focusAfterUndo: "other", rowsAfter: 0 },
    reconnectRelink: { result: "done", rowsAfter: 2 },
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
    ["the link changed no row", changed("reconnectLink", { rowsAfter: 0 }), "fail"],
    ["the earlier row lost the name", changed("reconnectLink", { beforeMarkerKept: false }), "fail"],
    ["no earlier row could be read", changed("reconnectLink", { beforeMarkerKept: null }), "not_testable"],
    ["no Undo was offered", { ...changed("reconnectLink", { undoPresent: false }), reconnectUndo: null, reconnectRelink: null }, "fail"],
    // One row kept the name: the second link still adds one, so only Undo's rule sees it.
    ["Undo did not revert", changed("reconnectUndo", { rowsAfter: 1 }), "fail"],
    ["the second link did not put it back", changed("reconnectRelink", { rowsAfter: 0 }), "fail"],
    ["the review marker text was not equal", changed("reconnectReview", { textEqual: false }), "fail"],
    ["review had no marker", changed("reconnectReview", { markers: 0 }), "fail"],
    ["no named row after the marker in review", changed("reconnectReview", { namedAfterMarker: 0 }), "fail"],
    ["review was not read", { reconnectReview: null }, "not_testable"],
    ["no quick link appeared", { reconnectLink: { result: "no_quick_link" }, reconnectUndo: null, reconnectRelink: null }, "not_measured"],
    ["there was no speaker to name", { reconnectRename: { renameBeforeReconnect: "no_speaker" }, reconnectLink: { result: "no_test_name" } }, "not_measured"],
    ["the rename was refused", { reconnectRename: { renameBeforeReconnect: "refused" }, reconnectLink: { result: "no_test_name" } }, "not_testable"],
    ["no quick link and no notice", { ...changed("reconnectNotice", { noticeSeen: false }), reconnectLink: { result: "no_quick_link" } }, "fail"],
    ["the steps never ran", { reconnectNotice: null, reconnectLink: null }, "not_testable"],
    ["a step error before the link", { reconnectLink: null, reconnectUndo: null, reconnectRelink: null }, "not_testable"],
]) {
    test(`check i: ${name}`, (t) => {
        assert.equal(checkI(t, patch).i.result, expected);
    });
}

test("check i is not applicable outside the reconnect profile", (t) => {
    for (const mode of ["long", "smoke"]) assert.deepEqual(checkI(t, {}, mode).i, { result: "not_applicable" });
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
