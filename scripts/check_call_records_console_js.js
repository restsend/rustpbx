// Behavior check of the call-records console component (the Alpine object in
// templates/console/call_records.html), run with node and no dependencies:
//
//   node scripts/check_call_records_console_js.js
//
// Alpine is reduced to `$watch` (one accessor per watched property) and
// `$nextTick`; the list request is captured instead of sent. The checks pin
// what the list page promises the server: it names the range it reads (the
// last seven days whenever the user clears or removes the date range, which
// is also what the server reads for a request without a start date) and the
// number match mode reaches the request.
const fs = require('fs');
const path = require('path');

const template = fs.readFileSync(
    path.join(__dirname, '..', 'templates', 'console', 'call_records.html'),
    'utf8',
);
const blocks = [...template.matchAll(/<script(?![^>]*\bsrc=)[^>]*>([\s\S]*?)<\/script>/g)]
    .map((match) => match[1])
    .filter((script) => script.includes('listEndpoint'));
if (blocks.length !== 1) {
    console.error(`expected one component script, found ${blocks.length}`);
    process.exit(2);
}
const js = blocks[0].replace(/\{\{[\s\S]*?\}\}/g, 'X');

let factory;
global.document = { addEventListener: (_event, fn) => fn() };
global.Alpine = { data: (_name, f) => { factory = f; } };
(0, eval)(js);
if (!factory) throw new Error('component factory not registered');

// One reactive property as Alpine's $watch sees it: the callback runs after
// the value changed. Everything else about Alpine is left out.
function watchProperty(component, name, fn) {
    let value = component[name];
    Object.defineProperty(component, name, {
        get() { return value; },
        set(next) {
            if (Object.is(next, value)) return;
            value = next;
            fn();
        },
        configurable: true,
        enumerable: true,
    });
}
function make(options = {}) {
    const component = factory(options);
    component.$watch = (name, fn) => watchProperty(component, name, fn);
    component.$nextTick = (fn) => Promise.resolve().then(fn);
    component.payloads = [];
    component.fetchRecords = function (options) { this.payloads.push(this.buildRequestPayload(options)); };
    return component;
}
async function settle(ms) {
    for (let i = 0; i < 5; i++) await Promise.resolve();
    await new Promise((r) => setTimeout(r, ms));
    for (let i = 0; i < 5; i++) await Promise.resolve();
}
async function opened() {
    // The page as the browser has it after init(): watchers installed and
    // the first list request sent.
    const c = make();
    c.init();
    await settle(600);
    const firstPayload = c.payloads[0] || {};
    c.payloads.length = 0;
    c.firstPayload = firstPayload;
    return c;
}
const fmt = (d) => `${d.getFullYear()}-${String(d.getMonth() + 1).padStart(2, '0')}-${String(d.getDate()).padStart(2, '0')}`;
const today = new Date();
const sixDaysAgo = new Date(today.getFullYear(), today.getMonth(), today.getDate());
sixDaysAgo.setDate(sixDaysAgo.getDate() - 6);

async function main() {
    const results = [];
    const check = (name, ok, detail) => results.push({ name, ok, detail });

    // 0. Opening the page names the default range explicitly.
    const first = await opened();
    const firstPayload = first.firstPayload;
    check('open: the first request names the last seven days', firstPayload.filters && firstPayload.filters.dateFrom === fmt(sixDaysAgo) && firstPayload.filters.dateTo === fmt(today), JSON.stringify(firstPayload.filters));

    // 1. "Clear all" lands on the page's default range and reloads once.
    let c = await opened();
    c.search = '1001';
    c.dateFrom = '2026-12-01';
    c.dateTo = '2026-12-02';
    c.numberMatch = 'exact';
    c.clearFilters();
    await settle(600);
    check('clear_all: preset is last_7_days', c.dateRangePreset === 'last_7_days', c.dateRangePreset);
    check('clear_all: dateFrom is six days ago', c.dateFrom === fmt(sixDaysAgo), c.dateFrom);
    check('clear_all: dateTo is today', c.dateTo === fmt(today), c.dateTo);
    check('clear_all: number match back to contains', c.numberMatch === 'contains', c.numberMatch);
    check('clear_all: search cleared', c.search === '', c.search);
    const last = c.payloads[c.payloads.length - 1] || {};
    check('clear_all: the list is reloaded for that range', c.payloads.length >= 1 && last.filters && last.filters.dateFrom === fmt(sixDaysAgo), JSON.stringify(last.filters));

    // 2. Removing the date-range chip lands on the same range.
    c = await opened();
    c.dateFrom = '2026-12-01';
    c.dateTo = '2026-12-02';
    c.activeFilters = ['date_range', 'direction'];
    await settle(600);
    c.payloads.length = 0;
    c.removeFilter('date_range');
    await settle(600);
    check('remove date chip: preset is last_7_days', c.dateRangePreset === 'last_7_days', c.dateRangePreset);
    check('remove date chip: dateFrom is six days ago', c.dateFrom === fmt(sixDaysAgo), c.dateFrom);
    const last2 = c.payloads[c.payloads.length - 1] || {};
    check('remove date chip: the list is reloaded for that range', last2.filters && last2.filters.dateFrom === fmt(sixDaysAgo), JSON.stringify(last2.filters));
    check('remove date chip: the preset selector names the range', c.dateRangePreset === 'last_7_days', c.dateRangePreset);

    // 3. Removing any other chip leaves the dates alone.
    c = await opened();
    c.dateFrom = '2026-12-01';
    c.dateTo = '2026-12-02';
    c.activeFilters = ['date_range', 'direction'];
    await settle(600);
    c.payloads.length = 0;
    c.removeFilter('direction');
    await settle(600);
    check('remove other chip: dates untouched', c.dateFrom === '2026-12-01' && c.dateTo === '2026-12-02', `${c.dateFrom}..${c.dateTo}`);
    check('remove other chip: reloaded', c.payloads.length === 1 && c.payloads[0].page === 1, JSON.stringify(c.payloads.map((p) => p.page)));

    // 4. The number match mode reaches the request.
    c = await opened();
    c.callerFilter = '13812348000';
    c.calleeFilter = '0987654321';
    const contains = c.buildRequestPayload({});
    check('contains: no exact flags', !('callerExact' in contains.filters) && !('calleeExact' in contains.filters), JSON.stringify(contains.filters));
    check('contains: numbers sent', contains.filters.caller === '13812348000' && contains.filters.callee === '0987654321', JSON.stringify(contains.filters));
    c.numberMatch = 'exact';
    const exact = c.buildRequestPayload({});
    check('exact: both flags sent', exact.filters.callerExact === true && exact.filters.calleeExact === true, JSON.stringify(exact.filters));

    // 5. "All History" is an explicit start date (the server reads seven days
    // when none is named).
    c = await opened();
    c.applyDatePreset('all_time');
    await settle(600);
    check('all_time: dateFrom is explicit', c.dateFrom === '2000-01-01', c.dateFrom);
    check('all_time: preset selector names it', c.dateRangePreset === 'all_time', c.dateRangePreset);
    const allTime = c.payloads[c.payloads.length - 1] || {};
    check('all_time: the list is reloaded from that start date', allTime.filters && allTime.filters.dateFrom === '2000-01-01' && allTime.filters.dateTo === fmt(today), JSON.stringify(allTime.filters));

    c = make({ dailyCdr: true });
    c.init();
    await settle(600);
    const utcDay = new Date().toISOString().slice(0, 10);
    check('daily: opens on the UTC writer day', c.dateFrom === utcDay && c.dateTo === utcDay, c.dateFrom);
    check('daily: excludes multi-day presets', c.datePresets.every(p => ['today', 'yesterday', 'custom'].includes(p.value)), JSON.stringify(c.datePresets));
    c.dateFrom = '2026-09-15';
    await settle(600);
    const selected = c.buildRequestPayload().filters;
    check('daily: selecting a day queries only that file', selected.dateFrom === '2026-09-15' && selected.dateTo === selected.dateFrom, JSON.stringify(selected));
    c.clearFilters();
    await settle(600);
    check('daily: clearing returns to UTC today', c.dateFrom === utcDay && c.dateTo === utcDay, c.dateFrom);

    let failed = 0;
    for (const r of results) {
        if (!r.ok) failed++;
        console.log(`${r.ok ? 'ok  ' : 'FAIL'} ${r.name}${r.ok ? '' : '  -> ' + r.detail}`);
    }
    console.log(`${results.length - failed} passed, ${failed} failed`);
    process.exit(failed ? 1 : 0);
}
main().catch((e) => { console.error(e); process.exit(2); });
