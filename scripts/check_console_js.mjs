#!/usr/bin/env node
// Checks on the console's inline JavaScript, without a browser.
//
//   node scripts/check_console_js.mjs <rendered page.html>...
//
// For each rendered console page given:
//   1. every inline script must parse (a template edit that breaks the
//      script only shows up in the browser otherwise);
//   2. a page that registers the routing console component (`routingConsole`)
//      has that component's logic driven with a mocked `fetch`: the quick
//      create's prefix condition, its preview, the prefix-containment hints,
//      the containment panel and the CSV import flow.
//
// The pages have to be rendered first (the templates carry translations and
// settings): `cargo test --lib dump_routing_pages -- --ignored` writes them,
// see `dump_routing_pages_for_the_js_check` in src/console/handlers/routing.rs.
//
// Assertions are relative to the component's own translated strings, so they
// hold in every locale the pages were rendered in.
import fs from 'node:fs';
import vm from 'node:vm';

const files = process.argv.slice(2);
if (!files.length) {
    console.error('usage: node scripts/check_console_js.mjs <rendered page.html>...');
    process.exit(2);
}

let failures = 0;
let checks = 0;
function check(condition, message) {
    checks += 1;
    if (!condition) {
        failures += 1;
        console.log(`  FAIL  ${message}`);
    }
}
function eq(actual, expected, message) {
    const a = JSON.stringify(actual);
    const e = JSON.stringify(expected);
    checks += 1;
    if (a !== e) {
        failures += 1;
        console.log(`  FAIL  ${message}\n        expected ${e}\n        actual   ${a}`);
    }
}
const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

/// The inline programs of a page: not external scripts, not data blocks.
function inlineScripts(html) {
    const scripts = [];
    let rest = html;
    while (true) {
        const start = rest.indexOf('<script');
        if (start < 0) break;
        const afterTag = rest.slice(start);
        const openEnd = afterTag.indexOf('>');
        const attributes = afterTag.slice(0, openEnd);
        const body = afterTag.slice(openEnd + 1);
        const end = body.indexOf('</script>');
        if (end < 0) break;
        if (!/src=/.test(attributes) && !/json/.test(attributes)) {
            scripts.push(body.slice(0, end));
        }
        rest = body.slice(end);
    }
    return scripts;
}

/// Load a script the way the page does and capture the component it
/// registers with Alpine when Alpine initialises.
function alpineComponent(script) {
    let factory = null;
    const sandbox = {
        console,
        setTimeout,
        clearTimeout,
        URLSearchParams,
        Date,
        JSON,
        Math,
        Number,
        String,
        Array,
        Object,
        Promise,
        RegExp,
        Error,
        fetch: async () => {
            throw new Error('fetch not mocked');
        },
        sessionStorage: {
            store: {},
            setItem(key, value) { this.store[key] = value; },
            getItem(key) { return this.store[key] ?? null; },
            removeItem(key) { delete this.store[key]; },
        },
        window: { location: { hash: '', href: '' }, dispatchEvent() {}, addEventListener() {} },
        document: {
            addEventListener(type, handler) {
                if (type === 'alpine:init') sandbox.__alpineInit = handler;
            },
        },
        Alpine: {
            data(name, componentFactory) {
                if (name === 'routingConsole') factory = componentFactory;
            },
        },
    };
    vm.createContext(sandbox);
    vm.runInContext(script, sandbox, { filename: 'routing-inline.js' });
    if (typeof sandbox.__alpineInit !== 'function') return null;
    sandbox.__alpineInit();
    return typeof factory === 'function' ? { sandbox, factory } : null;
}

async function checkRoutingConsole(script) {
    const loaded = alpineComponent(script);
    check(loaded !== null, 'routingConsole registers with Alpine');
    if (!loaded) return;
    const { sandbox, factory } = loaded;

    // Every fetch is answered by `answers[key]` — a value, or a function
    // returning a value or a promise — and recorded.
    const calls = [];
    const answers = {};
    sandbox.fetch = async (url, init = {}) => {
        const parsed = new URL(url, 'http://console.invalid');
        const key = `${init.method || 'GET'} ${parsed.pathname}`;
        calls.push({ key, url, body: init.body ? JSON.parse(init.body) : null });
        const answer = answers[key] ?? answers[parsed.pathname] ?? answers['*'];
        if (!answer) throw new Error(`unmocked fetch ${key}`);
        const value = await (typeof answer === 'function' ? answer(url, init) : answer);
        if (value instanceof Error) throw value;
        return {
            ok: value.status !== 400 && value.status !== 422,
            status: value.status ?? 200,
            json: async () => value.body,
        };
    };
    const json = (body, status = 200) => ({ status, body });
    const withDefaults = (extra) => Object.assign({
        '/api/routing': json({ items: [], summary: {} }),
        '/api/routing/containment': json({ relations: [], shadowed: 0 }),
        '/api/pending-reloads': json({ pending: { routes: false } }),
    }, extra);

    const component = () => {
        const cmp = factory({
            basePath: '',
            apiBase: '/api',
            createUrl: '/console/routing/new',
            filters: {},
            isCluster: false,
        });
        cmp.init();
        return cmp;
    };
    const stored = (id, name, priority, prefix, has_other_conditions = false) => (
        { id, name, priority, prefix, has_other_conditions }
    );
    const described = (cmp, rule) => (
        `${rule.name} (${cmp.translations.quick_containment_prefix} ${rule.prefix}, `
        + `${cmp.translations.quick_containment_priority} ${rule.priority})`
    );

    Object.assign(answers, withDefaults());
    await sleep(20);

    // ── A. quick create writes the literal prefix for "callee starts with" ──
    console.log('routing console: quick create');
    {
        const cmp = component();
        await sleep(20);
        cmp.quickDraft.value = '1380';
        eq(cmp.quickUsesPrefix, true, 'callee "starts with" is the prefix condition');
        eq(cmp.quickMatchKey, 'to_user_prefix', 'its matcher key');
        eq(cmp.quickGeneratedPattern, '1380', 'the value is stored as is — not a regex');
        const payload = cmp.quickBuildPayload();
        eq(payload.match, { to_user_prefix: '1380' }, 'payload carries to_user_prefix only');
        eq(payload.priority, 100, 'default priority');
        eq(payload.direction, 'outbound', 'default direction');
        eq(payload.action.select, 'roundrobin', 'default selection');
        eq(payload.action.target_type, 'sip_trunk', 'default target');

        cmp.quickDraft.matchType = 'equals';
        eq(cmp.quickUsesPrefix, false, 'equals is not the prefix condition');
        eq(cmp.quickGeneratedPattern, '^1380$', 'equals stays an anchored regex');
        eq(cmp.quickBuildPayload().match, { to_user: '^1380$' }, 'under to.user');

        cmp.quickDraft.matchType = 'regex';
        cmp.quickDraft.value = '^138\\d+$';
        eq(cmp.quickBuildPayload().match, { to_user: '^138\\d+$' }, 'regex stays as written');

        cmp.quickDraft.matchType = 'starts_with';
        cmp.quickDraft.value = '1380';
        cmp.quickDraft.field = 'from_user';
        eq(cmp.quickUsesPrefix, false, 'only the callee number has a prefix condition');
        eq(cmp.quickGeneratedPattern, '^1380(\\d+)$', 'from.user keeps the regex form');
        eq(Object.keys(cmp.quickBuildPayload().match), ['from_user'], 'payload key');
    }

    // ── B. preview and rewrites follow the engine's capture groups ──
    console.log('routing console: preview and rewrites');
    {
        const cmp = component();
        Object.assign(cmp.quickDraft, {
            field: 'to_user', matchType: 'starts_with', value: '1380', rewriteType: 'none',
        });
        cmp.quickPreviewNumber = '13801234567';
        eq(cmp.quickPreview, { matched: true, before: '13801234567', after: '13801234567', changed: false }, 'matched, untouched');
        cmp.quickPreviewNumber = '13901234567';
        eq(cmp.quickPreview, { matched: false }, 'another prefix does not match');
        cmp.quickPreviewNumber = '1380';
        eq(cmp.quickPreview.matched, true, 'the bare prefix matches (the engine does too)');

        cmp.quickDraft.rewriteType = 'strip';
        cmp.quickPreviewNumber = '13801234567';
        eq(cmp.quickGeneratedRewrite, { field: 'to_user', value: '{1}' }, 'strip = the remainder');
        eq(cmp.quickPreview.after, '1234567', 'the remainder is group 1');

        cmp.quickDraft.rewriteType = 'replace';
        cmp.quickDraft.newPrefix = '+86';
        eq(cmp.quickGeneratedRewrite.value, '+86{1}', 'a rewrite value is literal: no regex escaping of +');
        eq(cmp.quickPreview.after, '+861234567', 'replaced');

        cmp.quickDraft.rewriteType = 'prepend';
        cmp.quickDraft.prependDigits = '0';
        eq(cmp.quickGeneratedRewrite.value, '0{0}', 'prepend uses the whole number');
        eq(cmp.quickPreview.after, '013801234567', 'prepended');

        Object.assign(cmp.quickDraft, { matchType: 'regex', value: '^(138)(\\d+)$', rewriteType: 'none' });
        eq(cmp.quickUsesPrefix, false, 'a regex is not the prefix condition');
        eq(cmp.quickMatchKey, 'to_user', 'under to.user');
        cmp.quickPreviewNumber = '13801234567';
        eq(cmp.quickPreview.matched, true, 'regex match');
        cmp.quickDraft.rewriteType = 'prepend';
        cmp.quickPreviewNumber = '13801234567';
        eq(cmp.quickPreview.after, '013801234567', '{0} is the whole match');
    }

    // ── C. the containment hints ──
    console.log('routing console: containment hints');
    {
        const draft = { name: '', priority: 300, prefix: '9', has_other_conditions: false };
        answers['/api/routing/containment'] = json({
            shadowed: 2,
            relations: [
                { wider: draft, narrower: stored(3, 'r95', 50, '95'), relation: 'shadowed' },
                { wider: stored(1, 'catch-all', 400, '1'), narrower: draft, relation: 'shadowed' },
                { wider: stored(2, 'nine-with-more', 300, '9', true), narrower: draft, relation: 'shadowed_when_other_conditions_hold' },
                { wider: draft, narrower: stored(4, 'r95-deep', 300, '951'), relation: 'narrower_wins' },
                { wider: stored(5, 'wide', 200, '9'), narrower: draft, relation: 'narrower_wins' },
                // Not about the draft: left out of the hints.
                { wider: stored(6, 'a', 100, '13'), narrower: stored(7, 'b', 100, '138'), relation: 'narrower_wins' },
            ],
        });
        const cmp = component();
        Object.assign(cmp.quickDraft, { field: 'to_user', matchType: 'starts_with', value: '9', priority: 300 });
        cmp.quickCheckContainment();
        eq(cmp.quickContainmentState, 'loading', 'checking');
        await sleep(400);
        eq(cmp.quickContainmentState, 'ready', 'answered');
        eq(cmp.quickContainment.length, 5, "only the draft's relations");
        const labels = cmp.translations;
        const say = (template, rule) => template.replace('{name}', described(cmp, rule));
        eq(cmp.quickContainment.map((hint) => hint.text), [
            say(labels.quick_containment_kills, { name: 'r95', prefix: '95', priority: 50 }),
            say(labels.quick_containment_shadowed, { name: 'catch-all', prefix: '1', priority: 400 }),
            say(labels.quick_containment_shadowed_partly, { name: 'nine-with-more', prefix: '9', priority: 300 }),
            say(labels.quick_containment_inside, { name: 'r95-deep', prefix: '951', priority: 300 }),
            say(labels.quick_containment_nested, { name: 'wide', prefix: '9', priority: 200 }),
        ], 'each relation reads as its effect');
        for (const [template, key] of [
            [labels.quick_containment_kills, 'quick_containment_kills'],
            [labels.quick_containment_shadowed, 'quick_containment_shadowed'],
            [labels.quick_containment_nested, 'quick_containment_nested'],
        ]) {
            check(template.includes('{name}'), `${key} names the other rule with {name}`);
        }
        eq(cmp.quickContainment[1].tone, 'font-semibold text-rose-700', 'a draft that can never match is the loud one');
        check(
            calls.some((call) => call.url.includes('/routing/containment?prefix=9&priority=300')),
            'the draft is sent as prefix + priority',
        );

        Object.assign(cmp.quickDraft, { matchType: 'equals' });
        cmp.quickCheckContainment();
        eq([cmp.quickContainmentState, cmp.quickContainment.length], ['idle', 0], 'not a prefix: nothing to check');
        Object.assign(cmp.quickDraft, { matchType: 'starts_with', value: '' });
        cmp.quickCheckContainment();
        eq(cmp.quickContainmentState, 'idle', 'no value: nothing to check');

        // An answer for an older draft is dropped.
        const slow = component();
        const releases = [];
        answers['/api/routing/containment'] = () => new Promise((resolve) => { releases.push(resolve); });
        await sleep(60); // the list refresh of init issues its containment fetch first
        const base = releases.length; // the drafts' requests start here
        Object.assign(slow.quickDraft, { value: '138', priority: 100 });
        slow.quickCheckContainment();
        await sleep(300); // the request for "138" is in flight
        slow.quickDraft.value = '1390';
        slow.quickCheckContainment(); // a newer draft replaces the older check
        await sleep(300);
        eq(releases.length - base, 2, 'two draft requests in flight');
        releases[base](json({
            shadowed: 1,
            relations: [{ wider: { name: '', priority: 100, prefix: '138' }, narrower: stored(9, 'old', 50, '1380'), relation: 'shadowed' }],
        }));
        await sleep(50);
        eq([slow.quickContainmentState, slow.quickContainment.length], ['loading', 0], 'the old answer settles nothing');
        releases[base + 1](json({
            shadowed: 1,
            relations: [{ wider: { name: '', priority: 100, prefix: '1390' }, narrower: stored(8, 'deep', 50, '13901'), relation: 'shadowed' }],
        }));
        await sleep(50);
        eq(slow.quickContainmentState, 'ready', 'the new answer does');
        eq(
            slow.quickContainment[0].text,
            say(slow.translations.quick_containment_kills, { name: 'deep', prefix: '13901', priority: 50 }),
            'for the new draft',
        );
        Object.assign(answers, withDefaults());
    }

    // ── D. the panel ──
    console.log('routing console: containment panel');
    {
        answers['/api/routing/containment'] = json({
            shadowed: 1,
            relations: [
                { wider: stored(1, 'nine', 200, '9'), narrower: stored(2, 'r95', 50, '95'), relation: 'shadowed' },
                { wider: stored(3, 'r138', 100, '138'), narrower: stored(4, 'r1380', 100, '1380'), relation: 'narrower_wins' },
            ],
        });
        const cmp = component();
        await sleep(20);
        eq(cmp.prefixRelations.length, 2, 'relations loaded on init');
        eq(cmp.prefixShadowed, 1, 'dead rules counted');
        // A list refresh refreshes the containments: creating, cloning,
        // pausing or deleting a route changes them. (The browser check found
        // the panel going stale after a quick create.)
        const containments = () => calls.filter((call) => call.key === 'GET /api/routing/containment').length;
        const beforeRefresh = containments();
        // The server's answer changes; the refresh must pick the new one up.
        answers['/api/routing/containment'] = () => json({
            shadowed: 1,
            relations: [{ wider: stored(1, 'nine', 200, '9'), narrower: stored(2, 'r95', 50, '95'), relation: 'shadowed' }],
        });
        await cmp.fetchRoutes();
        await sleep(20); // the containments are fetched once the list has arrived
        eq(containments() - beforeRefresh, 1, 'the list refresh reloaded the containments');
        eq([cmp.prefixRelations.length, cmp.prefixShadowed], [1, 1], 'with what the server says now');
        answers['/api/routing/containment'] = json({
            shadowed: 1,
            relations: [
                { wider: stored(1, 'nine', 200, '9'), narrower: stored(2, 'r95', 50, '95'), relation: 'shadowed' },
                { wider: stored(3, 'r138', 100, '138'), narrower: stored(4, 'r1380', 100, '1380'), relation: 'narrower_wins' },
            ],
        });
        // Summed up from whatever the server last said.
        const summary = cmp.translations.prefix_summary
            .replace('{total}', cmp.prefixRelations.length)
            .replace('{shadowed}', cmp.prefixShadowed);
        eq(cmp.prefixSummary, summary, 'summary');
        eq(cmp.relationLabel('shadowed'), cmp.translations.prefix_relation_shadowed, 'label');
        eq(cmp.relationLabel('shadowed_when_other_conditions_hold'), cmp.translations.prefix_relation_partial, 'label');
        eq(cmp.relationLabel('narrower_wins'), cmp.translations.prefix_relation_narrower_wins, 'label');
        eq(cmp.relationClass('shadowed'), 'bg-rose-100 text-rose-700', 'class');
        check(!/&#\w+;|&quot;|&amp;/.test(cmp.translations.prefix_relation_partial), 'labels are not HTML-escaped');
        eq(
            cmp.matchEntries({ match: { to_user_prefix: '138', to_user: 'x' } }).map((entry) => entry.label),
            ['to.user_prefix', 'to.user'],
            'list labels',
        );
    }

    // ── E. the import flow ──
    console.log('routing console: import flow');
    {
        const csv = 'name,to_user_prefix\na,138\n';
        const imports = () => calls.filter((call) => call.key === 'POST /api/routing/import').length;
        const lists = () => calls.filter((call) => call.key === 'POST /api/routing').length;
        const containments = () => calls.filter((call) => call.key === 'GET /api/routing/containment').length;

        answers['*'] = json({ status: 'error', message: 'Line 3: 3 values for 2 columns' }, 400);
        const cmp = component();
        await sleep(20);
        cmp.importRawText = csv;
        await cmp.runImport(true);
        eq(
            [cmp.importStep, cmp.importError, cmp.importReport],
            ['edit', `${cmp.translations.import_failed_prefix}Line 3: 3 values for 2 columns`, null],
            'a 400 keeps the text editable with the reason',
        );
        eq(cmp.importBusy, false, 'not busy afterwards');

        answers['*'] = json({ status: 'ok', dry_run: true, created: 2, updated: 1, errors: [], relations: [] });
        const listsBefore = lists();
        const containmentsBeforeDryRun = containments();
        await cmp.runImport(true);
        await sleep(20);
        eq([cmp.importStep, cmp.importReport.created, cmp.importReport.updated, cmp.importReport.dry_run], ['report', 2, 1, true], 'dry-run report shown');
        eq(lists() - listsBefore, 0, 'a dry run does not reload the list');
        eq(containments() - containmentsBeforeDryRun, 0, 'nor the containments');
        eq(
            calls.filter((call) => call.key === 'POST /api/routing/import').pop().body,
            { csv: csv.trim(), dry_run: true },
            'the text goes as typed (trimmed), with dry_run',
        );

        answers['*'] = json({ status: 'ok', dry_run: false, created: 2, updated: 1, errors: [], relations: [] });
        const listsBefore2 = lists();
        const containmentsBefore = containments();
        await cmp.runImport(false);
        eq([cmp.importStep, cmp.importReport.dry_run], ['report', false], 'import report shown');
        eq(lists() - listsBefore2, 1, 'the list is reloaded');
        await sleep(20); // the containments follow the list refresh
        eq(containments() - containmentsBefore, 1, 'the containments too');

        answers['*'] = json({
            status: 'error',
            applied: false,
            errors: [{ row: 4, name: 'broken', message: 'priority "high" is not a whole number' }],
        }, 422);
        const listsBefore3 = lists();
        await cmp.runImport(true);
        eq([cmp.importStep, cmp.importReport.status, cmp.importError], ['report', 'error', null], 'a 422 is a report, not an error toast');
        eq(
            cmp.importFailureText(cmp.importReport.errors[0]),
            cmp.translations.import_row.replace('{row}', 4).replace('{name}', 'broken'),
            'the failing line is named',
        );
        eq(lists() - listsBefore3, 0, 'nothing written, nothing reloaded');

        const importsBefore = imports();
        const fresh = component();
        await sleep(20);
        fresh.importRawText = '   ';
        await fresh.runImport(false);
        eq(imports() - importsBefore, 0, 'empty text sends nothing');
        delete answers['*'];
    }
}

for (const file of files) {
    const html = fs.readFileSync(file, 'utf8');
    const scripts = inlineScripts(html);
    check(scripts.length > 0, `${file}: inline scripts found`);
    scripts.forEach((script, index) => {
        try {
            // Compile only: the page's scripts are checked for shape here.
            new vm.Script(script, { filename: `${file}#inline-${index}` });
            checks += 1;
        } catch (error) {
            failures += 1;
            console.log(`  FAIL  ${file} inline script ${index} does not parse: ${error.message}`);
        }
    });
    console.log(`${file}: ${scripts.length} inline scripts parse`);
    const routing = scripts.find((script) => script.includes("Alpine.data('routingConsole'"));
    if (routing) {
        await checkRoutingConsole(routing);
    }
}

console.log(`${checks - failures}/${checks} checks passed`);
process.exit(failures ? 1 : 0);
