// Offline tests for the run kit's lens steps on the Sessions detail. The
// driver's own lensState, firstSegmentAccess and reviewLenses, page reads
// included, run against a stand-in Transcript lens that is replaced the way
// SessionsBrowser replaces it: selecting the just-stopped row loads the
// session, and the resident view becomes a Review pane that loads again
// (SessionsBrowser.resident.test.tsx holds the app to that order). No app is
// launched.
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { createRequire } from "node:module";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";

const runbook = readFileSync(new URL("../docs/ops/real-session-runbook.md", import.meta.url), "utf8").replaceAll("\r\n", "\n");
const driver = runbook.match(/<!-- kit: session\.e2e\.ts -->\n`{3}\w+\n([\s\S]*?)\n`{3}\n/)[1];
const steps = driver.slice(driver.indexOf("/** Classify one Sessions-detail lens"), driver.indexOf("/** Close through the window"));
const jsdom = createRequire(import.meta.url).resolve("jsdom");

// Times are ms from the Transcript tab click. `loadedAt` is when the row's load
// replaces the resident view, `readyAt` when the Review pane has its rows;
// null is never. A WebDriver call and the saved-transcript read take time, as
// they do in a run, so a replacement can fall between two reads.
const harness = `
const { JSDOM } = require(${JSON.stringify(jsdom)});
const scenario = JSON.parse(process.argv[2]);
const dom = new JSDOM("<body></body>");
const { window } = dom;
globalThis.window = window;
globalThis.document = window.document;
globalThis.CSS = { escape: (value) => value };
let clock = 0;
let clickedAt = null;
Date.now = () => clock;
const LABELS = ["E1 Host", "E1 Guest"];
const saved = Array.from({ length: scenario.saved }, (_, i) => "s" + i);
const records = [];
const record = (kind, data = {}) => records.push({ kind, ...data });
async function waitFor(pred, timeoutMs, stepMs = 500) {
    const began = clock;
    while (clock - began < timeoutMs) {
        if (await pred()) return clock - began;
        clock += stepMs;
    }
    return null;
}
let lens = null;
let shown = 200;
let view = null;
const since = (at) => at !== null && clickedAt !== null && clock - clickedAt >= at;
function render() {
    if (lens !== "transcript") {
        document.body.innerHTML = '<div id="sessions-lens-panel-' + lens + '"><p>text</p></div>';
        return;
    }
    const next = !since(scenario.loadedAt) ? "resident" : since(scenario.readyAt) ? "ready" : "loading";
    // The Review pane is a new mount: it starts from the tail again.
    if (next !== view && view !== null) shown = 200;
    view = next;
    const rows = view === "loading" ? [] : view === "ready" && scenario.storedEmpty ? [] : saved.slice(-shown);
    const hidden = rows.length ? saved.length - rows.length : 0;
    const body = rows.length ? rows.map((id) => '<div data-segment-id="' + id + '">line</div>').join("")
        : view === "loading" ? "<p>Loading session transcript…</p>" : "<p>This session has no transcript.</p>";
    document.body.innerHTML = '<div id="sessions-lens-panel-transcript"><div' +
        (view === "resident" ? "" : ' data-review-session-id="fixture"') + "><h3>Transcript</h3>" +
        (hidden ? '<div data-testid="transcript-window-notice"><button>Show ' + Math.min(200, hidden) + " earlier segments</button></div>" : "") +
        '<div role="log">' + body + "</div></div></div>";
}
const $ = async (selector) => ({
    isExisting: async () => true,
    waitForDisplayed: async () => {},
    click: async () => {
        const tab = selector.match(/^#sessions-lens-tab-(\\w+)$/);
        if (tab) {
            lens = tab[1];
            if (lens === "transcript") clickedAt = clock;
        } else if (selector.includes("transcript-window-notice")) {
            render();
            if (!document.querySelector('[data-testid="transcript-window-notice"] button')) throw new Error("no element");
            shown += 200;
        }
    },
});
const browser = {
    execute: async (fn, ...args) => { clock += 20; render(); return fn(...args); },
    pause: async (ms) => { clock += ms; },
    tauri: { execute: async (fn, sid) => { clock += 220; return fn({ core: { invoke: async () => saved.map((id) => ({ id })) } }, sid); } },
};
`;
function review(t, scenario) {
    const dir = mkdtempSync(join(tmpdir(), "ag-lens-"));
    t.after(() => rmSync(dir, { recursive: true, force: true }));
    const file = join(dir, "lens.ts");
    writeFileSync(file, `${harness}\n${steps}\nawait reviewLenses("fixture");\nconsole.log(JSON.stringify(records));\nprocess.exit(0);\n`);
    const output = spawnSync("bun", [file, JSON.stringify({ saved: 402, loadedAt: 60, readyAt: 360, ...scenario })], { encoding: "utf8", timeout: 60000 });
    assert.equal(output.status, 0, output.error?.message ?? output.stderr);
    const rows = JSON.parse(output.stdout);
    assert.deepEqual(rows.map((row) => row.lens), ["transcript", "notes", "graph", "timeline"]);
    // Only the Transcript lens says which view was read.
    assert.deepEqual(rows.slice(1).map((row) => "review" in row), [false, false, false]);
    return rows[0];
}
const reached = { saved: 402, mountedBefore: 200, presses: 2, stopped: "first_mounted", mounted: 402, firstSavedMounted: true, controlLeft: false };

for (const [name, loadedAt, readyAt] of [
    ["while the driver reads the saved transcript", 60, 360],
    ["while the driver presses Show earlier", 400, 700],
    ["before the first read", 0, 300],
]) {
    test(`a resident view replaced ${name} is read from the Review pane`, (t) => {
        const row = review(t, { loadedAt, readyAt });
        assert.deepEqual(row.access, reached);
        assert.deepEqual([row.state, row.review, row.notices], ["loaded", true, []]);
        assert.ok(row.loadMs >= readyAt && row.loadMs < readyAt + 600, String(row.loadMs));
    });
}

test("a row the app does not load is read as the resident view after the bound", (t) => {
    const row = review(t, { loadedAt: null });
    assert.deepEqual([row.state, row.review], ["loaded", false]);
    assert.deepEqual(row.access, reached);
    assert.ok(row.loadMs >= 90000 && row.loadMs < 91000, String(row.loadMs));
});

test("a Review pane that never finishes loading times out", (t) => {
    const row = review(t, { readyAt: null });
    assert.deepEqual([row.state, row.review, row.access], ["timeout", true, undefined]);
});

test("a stored transcript with no rows stays empty, whatever the resident view showed", (t) => {
    const row = review(t, { storedEmpty: true });
    assert.deepEqual([row.state, row.review, row.notices, row.access], ["empty", true, ["empty_transcript"], undefined]);
});
