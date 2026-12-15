"use strict";
const test = require("node:test");
const assert = require("node:assert/strict");
const createController = require("./controller.cjs");
const spreadsheetId = "test-ledger";
const head = [
  "Recorded UTC",
  "Session",
  "Slot / run",
  "Operation",
  "Result",
  "Attempts",
  "Daily reset UTC",
  "Retry after UTC",
  "Ticket",
  "Evidence",
  "Request key",
  "Meter left",
];
// The outer INVALID_ARGUMENT can describe several different provider outcomes.
const notice = [
  { finished: "2026-12-15T15:01:00Z", notice: '{"error_code":"INVALID_ARGUMENT"}' },
  {
    finished: "2026-12-15T15:02:00Z",
    notice:
      "INVALID_ARGUMENT ToolQuotaPlugin: TOOL_QUOTA_EXCEEDED. MCP is in cooldown mode. Try in 10 mins.",
  },
  {
    finished: "2026-12-15T15:12:04Z",
    notice:
      "INVALID_ARGUMENT ToolQuotaPlugin: TOOL_QUOTA_EXCEEDED. You have reached your daily usage limit. Access will be restored at 00:00 UTC. Also 10-minute MCP cooldown has been enabled.",
  },
];
const context = { session: "Manual", key: "manual-review" };
const prefix = "mcp__codex_apps__";
function mock(rows = [], start = "2026-12-16T01:00:00Z") {
  const log = [head, ...structuredClone(rows)],
    sent = [],
    replies = [];
  let now = Date.parse(start);
  const host = {
    [prefix + "google_drive_get_spreadsheet_range"]: async (a) => {
      assert.equal(a.spreadsheet_id, spreadsheetId);
      assert.equal(a.sheet_name, "Journal");
      const restrictionRange = a.range.match(/^G(\d+):H$/);
      if (restrictionRange) {
        const values = log.slice(Number(restrictionRange[1]) - 1).map((row) => row.slice(6, 8));
        return {
          structuredContent: { values: values.length ? values : null, modified_time: log.length },
        };
      }
      const m = a.range.match(/A(\d+):L(\d+)/);
      return {
        structuredContent: {
          structuredContent: {
            values: structuredClone(log.slice(+m[1] - 1, +m[2])),
            modified_time: log.length,
          },
        },
      };
    },
    [prefix + "google_drive_batch_update_spreadsheet"]: async (a) => {
      assert.equal(a.spreadsheet_id, spreadsheetId);
      const [push, row] = a.requests;
      assert.equal(push.insertDimension.range.startIndex, 1);
      log.splice(
        1,
        0,
        row.updateCells.rows[0].values.map((x) => Object.values(x.userEnteredValue)[0]),
      );
      return { structuredContent: { replies: [{}, {}] } };
    },
  };
  const name = prefix + "tradingview_mcp_";
  for (const k of [
    "tv_get_news",
    "tv_run_pine_indicator",
    "tv_get_ohlcv",
    "tv_get_symbol_data_batch",
    "tv_run_screener",
    "watchlist_list_watchlists",
  ]) {
    host[name + k] = async (args) => {
      sent.push([k, args]);
      const r = replies.shift();
      if (r instanceof Error) throw r;
      return r ?? { structuredContent: { success: true } };
    };
  }
  const api = () => createController(host, { spreadsheetId, clock: () => now });
  return {
    api,
    host,
    log,
    sent,
    replies,
    go: (t) => (now = Date.parse(t)),
    add: (t) => (now += t),
  };
}
const error = (i) => ({ isError: true, content: [{ type: "text", text: notice[i].notice }] });
const use = (q, n = 1, opt = {}) =>
  q.call(context, "tv_get_news", { symbol: "PEPPERSTONE:EURUSD", offset: n }, opt);
const ok = async (p) => assert.equal((await p).status, "ok");
test("distinguish ordinary errors, cooldowns and daily limits behind the same error code", async () => {
  const t = mock([], notice[0].finished),
    q = t.api();
  t.replies.push(error(0), error(1), error(2));
  assert.equal((await use(q)).status, "error");
  assert.equal((await q.report()).hold, null);
  t.go(notice[1].finished);
  assert.equal((await use(q, 2)).status, "cooldown");
  assert.match((await use(q, 3)).skip, /retry after/);
  assert.equal((await q.report()).providerBlock, null);
  t.go(notice[2].finished);
  const daily = await use(q, 3);
  assert.equal(daily.status, "daily");
  assert.equal(daily.waitUntil, "2026-12-16T00:00:00.000Z");
  t.add(601000);
  assert.match((await use(t.api(), 4)).skip, /daily/);
  assert.equal((await q.report()).cooldown, null);
  t.go("2026-12-16T00:00:00Z");
  assert.equal((await q.report()).attempts, 0);
  await ok(use(t.api(), 4));
  assert.equal(t.sent.length, 4);
});
test("UTC imports contribute only to their day and never imply a provider balance", async () => {
  const seed = [
    ["2026-12-15T01:00:00Z", "Asia", "late", "aggregate", "import", 9, "", "", "today"],
    ["2026-12-14T23:45:00Z", "Asia", "early", "aggregate", "import", 12, "", "", "yesterday"],
  ];
  const t = mock(seed, "2026-12-15T02:00Z"),
    r = await t.api().report();
  assert.deepEqual([r.attempts, r.sessions.Asia, r.providerRemaining, r.hold], [9, 9, null, null]);
  assert.equal(r.resetSGT, "2026-12-16 08:00");
  assert.equal(r.resetJST, "2026-12-16 09:00");
});
test("rolling minute survives UTC midnight with 50 successes and failures", async () => {
  const t = mock([], "2026-12-15T23:59:45Z"),
    q = t.api();
  t.replies.push(error(0));
  for (let i = 1; i <= 50; i++) await use(q, i);
  t.add(15000);
  assert.match((await use(t.api(), 51)).skip, /minute/);
  assert.equal(t.sent.length, 50);
  t.add(45000);
  await ok(use(q, 51));
});
test("500 local attempts, last slot race and no false provider exhaustion", async () => {
  const row = [
    "2026-12-16T01:00:00.000Z",
    "Manual",
    "early",
    "aggregate",
    "import",
    499,
    "",
    "",
    "seed",
  ];
  const t = mock([row], "2026-12-16T23:30Z");
  await Promise.all([use(t.api()), use(t.api(), 2)]);
  assert.equal(t.sent.length, 1);
  const a = await t.api().report();
  assert.equal(a.attempts, 500);
  assert.equal(a.providerBlock, null);
  assert.match(a.hold, /local/);
});
test("protected capacity releases as windows elapse", async () => {
  const row = [
    "2026-12-16T00:11:50.000Z",
    "Asia",
    "earlier",
    "aggregate",
    "import",
    210,
    "",
    "",
    "seed",
  ];
  const t = mock([row]),
    q = t.api();
  assert.deepEqual((await q.report("Asia")).protected, {
    NY: 120,
    Chicago: 100,
    Manual: 60,
    Calendar: 10,
  });
  assert.match((await q.report("Asia")).hold, /protected/);
  for (const s of ["Manual", "NY", "Chicago", "Calendar"])
    assert.equal((await q.report(s)).hold, null);
  t.go("2026-12-16T23:30Z");
  assert.equal((await q.report("Asia")).room, 230);
});
test("slot claim and duplicate requests across two clients", async () => {
  const t = mock(),
    q = t.api(),
    p = t.api();
  assert.equal((await Promise.all([q.claim(context), p.claim(context)])).filter(Boolean).length, 1);
  await Promise.all([use(q), use(p)]);
  assert.equal(t.sent.length, 1);
  assert.match((await use(t.api())).skip, /recorded/);
  assert.equal((await q.report()).attempts, 1);
});
test("ordinary error, partial, retry, unconfirmed dispatch, and cache", async () => {
  const t = mock(),
    q = t.api();
  t.replies.push(error(0), { structuredContent: { partial: true } }, new Error("timeout"));
  await use(q);
  assert.match((await use(q)).skip, /recorded/);
  assert.equal((await use(q, 1, { retry: true })).status, "partial");
  assert.match((await use(q, 1, { retry: true })).skip, /retry/);
  assert.equal((await use(q, 2)).status, "uncertain");
  assert.match((await use(q, 2, { retry: true })).skip, /recorded/);
  await ok(use(q, 3));
  assert.equal((await use(q, 3)).cached, true);
  const a = await q.report();
  assert.deepEqual([a.attempts, a.failed, a.uncertain, a.partial, a.retries], [4, 2, 1, 1, 1]);
});
test("unknown meter, explicit structured balance and temporary 429", async () => {
  const t = mock(),
    q = t.api();
  t.replies.push(
    { structuredContent: { quota: { daily_remaining: 214 } } },
    { isError: true, structuredContent: { status: 429, retry_after_seconds: 3 } },
  );
  await ok(use(q));
  assert.equal((await q.report()).providerRemaining, 214);
  await use(q, 2);
  const a = await q.report();
  assert.equal(a.providerRemaining, null);
  assert.equal(a.providerBlock, null);
  assert.match(a.hold, /retry after/);
  t.add(3000);
  await ok(use(q, 3));
  assert.equal((await q.report()).hold, null);
});
test("deduplicates qualified IDs and respects 50-symbol batches", async () => {
  const t = mock(),
    q = t.api(),
    ids = Array.from({ length: 113 }, (_, i) => "PEPPERSTONE:" + i);
  const batch = await q.quotes(context, [...ids, ...ids], ["close"]);
  assert.deepEqual(
    t.sent.map((x) => x[1].symbols.length),
    [50, 50, 13],
  );
  assert.equal(batch.length, 3);
  assert.throws(() => q.batches(["ABC"]));
  assert.throws(() => q.batches(ids, 51));
  await q.quotes(context, ids.reverse(), ["close"]);
  assert.equal(t.sent.length, 3);
});
test("reuse analysis only by completed, unchanged context", async () => {
  const t = mock(),
    q = t.api();
  const c = {
    symbol: "PEPPERSTONE:F27",
    session: "ETH",
    adjustment: "none",
    tf: "240",
    close: "2026-12-16T00:00:00Z",
    version: "v1",
  };
  const file = "example-private-report-id-1234";
  await q.indexBars(context, [c, c], file);
  const change = [
    c,
    { ...c, tf: "1D" },
    { ...c, version: "v2" },
    { ...c, session: "RTH" },
    { ...c, symbol: "PEPPERSTONE:H27" },
    { ...c, adjustment: "split" },
  ];
  assert.deepEqual(
    (await t.api().reuse(change)).map((x) => x.priorFile),
    [file, null, null, null, null, null],
  );
  assert.throws(() => q.barKey({ ...c, close: "2026-12-16T02:00Z" }));
  t.add(86400001);
  assert.equal((await t.api().reuse([c]))[0].priorFile, null);
  assert.equal(t.sent.length, 0);
});
test("lost write receipt and broken ledger never dispatch or allege exhaustion", async () => {
  const t = mock(),
    q = t.api();
  const save = t.host[prefix + "google_drive_batch_update_spreadsheet"];
  t.host[prefix + "google_drive_batch_update_spreadsheet"] = async (a) => {
    await save(a);
    throw Error("unknown outcome");
  };
  await assert.rejects(use(q), /unknown outcome/);
  assert.equal((await q.report()).pending, 1);
  assert.match((await use(q)).skip, /pending/);
  t.host[prefix + "google_drive_get_spreadsheet_range"] = async () => ({ isError: true });
  await assert.rejects(use(q, 3), /ledger unavailable/);
  assert.equal(t.sent.length, 0);
});
test("unsupported tools and alert writes are outside scope", async () => {
  const t = mock();
  for (const m of [
    "tv_update_pine_script",
    "tv_create_alert",
    "watchlist_update_watchlist",
    "broker",
  ])
    await assert.rejects(t.api().call(context, m), /scope/);
  assert.equal(t.sent.length, 0);
});
test("provider reset overruns midnight and zero never substitutes for missing meter", async () => {
  const t = mock([], "2026-12-16T23:57Z"),
    q = t.api();
  t.replies.push({
    structuredContent: { quota: { daily_remaining: 0, reset_at: "2026-12-17T00:04:00Z" } },
  });
  await ok(use(q));
  assert.equal((await q.report()).providerRemaining, 0);
  t.go("2026-12-17T00:03Z");
  assert.match((await use(t.api(), 2)).skip, /provider daily/);
  t.add(60000);
  await ok(use(t.api(), 2));
  assert.equal((await q.report()).providerRemaining, null);
});
test("mixed US and Europe clocks and Saturday US handoff", () => {
  const q = mock().api();
  assert.equal(q.slot("2027-03-18T15:30:00+08:00").session, "Europe");
  assert.equal(q.slot("2027-03-18T20:00:00+08:00").session, "NY");
  assert.equal(q.slot("2027-03-20T05:15:00+08:00").session, "Chicago");
  assert.equal(q.slot("2027-03-20T08:45:00+08:00"), null);
  assert.equal(q.slot("2027-03-21T10:00:00+08:00").session, "Asia");
});
test("paging and conflicting concurrent writes", async () => {
  const rows = Array.from({ length: 500 }, (_, i) => [
    "2026-12-16T00:10:00Z",
    "Asia",
    "10:00",
    "request",
    "import",
    1,
    "",
    "",
    String(i),
  ]);
  const t = mock(rows);
  assert.equal((await t.api().report()).attempts, 500);
  const read = t.host[prefix + "google_drive_get_spreadsheet_range"];
  let mark = 0;
  t.host[prefix + "google_drive_get_spreadsheet_range"] = async (a) => {
    const p = await read(a);
    p.structuredContent.structuredContent.modified_time = ++mark;
    return p;
  };
  await assert.rejects(t.api().report(), /changed during paging/);
});

test("the ledger is required and only the configured calendar target is writable", async () => {
  const t = mock();
  assert.throws(() => createController(t.host), /ledger/);
  assert.throws(
    () => createController(t.host, { spreadsheetId, calendarScriptId: "PUBLIC;example" }),
    /private calendar/,
  );
  const ctx = { session: "Calendar", key: "calendar-20261216" };
  const method = "tv_update_pine_script";
  const args = { script_id: "USER;example", code: "placeholder" };
  await assert.rejects(t.api().call(ctx, method, args), /scope/);
  const api = createController(t.host, {
    spreadsheetId,
    calendarScriptId: "USER;example",
    clock: () => Date.parse("2026-12-16T22:00Z"),
  });
  t.host[prefix + "tradingview_mcp_" + method] = async (value) => {
    t.sent.push(value);
    return { structuredContent: { success: true } };
  };
  await assert.rejects(api.call(context, method, args), /scope/);
  await assert.rejects(api.call(ctx, method, { ...args, script_id: "USER;other" }), /scope/);
  await ok(api.call(ctx, method, args));
  assert.deepEqual(t.sent, [args]);
  assert.equal((await api.report()).sessions.Calendar, 1);
  assert.equal(JSON.stringify(t.log).includes(args.code), false);
});
test("same ledger covers calendar, research, and manual work across restarts", async () => {
  const t = mock();
  for (const session of ["NY", "Chicago", "Europe", "Asia", "Calendar", "Manual"]) {
    await ok(
      t
        .api()
        .call({ session, key: session + "-test" }, "tv_get_news", { symbol: "PEPPERSTONE:EURUSD" }),
    );
  }
  t.replies.push(error(1));
  await use(t.api());
  const state = await t.api().report();
  assert.equal(state.attempts, 7);
  assert.deepEqual(state.sessions, {
    NY: 1,
    Chicago: 1,
    Europe: 1,
    Asia: 1,
    Manual: 2,
    Calendar: 1,
    Legacy: 0,
  });
  assert.match(
    (
      await t.api().call({ session: "NY", key: "other-session" }, "tv_get_news", {
        symbol: "PEPPERSTONE:EURUSD",
      })
    ).skip,
    /retry after/,
  );
  assert.equal(t.sent.length, 7);
  t.add(600000);
  await ok(
    t.api().call({ session: "NY", key: "other-session" }, "tv_get_news", {
      symbol: "PEPPERSTONE:EURUSD",
    }),
  );
});
test("each market week has one set of slots across DST changes", () => {
  const q = mock().api();
  // UTC weeks starting Monday cover the US Friday handover in Singapore.
  // The weekend has six extra Asia reviews across the week.
  for (const start of ["2027-01-04", "2027-03-15", "2027-07-12", "2027-10-25", "2027-11-01"]) {
    const slots = new Map();
    for (let step = 0; step < 7 * 24 * 4; step++) {
      const s = q.slot(Date.parse(start + "T00:00:00Z") + step * 900000);
      if (s) slots.set(s.key, s.session);
    }
    const counts = { Asia: 0, Europe: 0, NY: 0, Chicago: 0 };
    for (const s of slots.values()) counts[s]++;
    assert.deepEqual(counts, { Asia: 41, Europe: 15, NY: 25, Chicago: 20 }, start);
  }
});

test("unqualified or mixed price requests and broad scans consume zero tickets", async () => {
  const t = mock(),
    q = t.api(),
    symbol = "PEPPERSTONE:EURUSD";
  for (const [method, args] of [
    ["tv_get_ohlcv", { symbol: "EURUSD" }],
    ["tv_get_symbol_data", { symbol: "FX:EURUSD" }],
    ["tv_search_symbols", { query: "EURUSD" }],
    ["tv_get_symbol_data_batch", { symbols: [symbol, "OTHER:EURUSD"] }],
    ["tv_run_screener", { market: "forex" }],
    ["tv_run_screener", { symbolset: [symbol, "FX:EURUSD"] }],
    ["tv_run_screener", { symbolset: [] }],
    ["tv_run_screener", { symbolset: [symbol], filters: { index: "Other" } }],
  ])
    assert.match((await q.call(context, method, args)).skip, /Pepperstone/);
  assert.deepEqual(t.sent, []);
  assert.equal(t.log.length, 1);
  await ok(q.call(context, "tv_run_screener", { symbolset: [symbol] }));
  assert.equal((await q.report()).scans, 1);
});
test("mixed watchlists retain omitted identities and only send eligible unique IDs", async () => {
  const t = mock(),
    q = t.api();
  const s = "PEPPERSTONE:EURUSD",
    a = "PEPPERSTONE:EXAMPLE.US_24";
  const out = await q.quotes(context, ["FX:EURUSD", s, a, "EURUSD", s], ["close"]);
  assert.deepEqual(out[0].ids, ["FX:EURUSD", "EURUSD"]);
  assert.match(out[0].skip, /Pepperstone/);
  assert.deepEqual(t.sent, [["tv_get_symbol_data_batch", { symbols: [s, a], columns: ["close"] }]]);
  assert.throws(() =>
    q.barKey({
      symbol: "FX:EURUSD",
      session: "full",
      adjustment: "none",
      tf: "60",
      close: "2026-12-15T01:00Z",
      version: "v1",
    }),
  );
});
test("unexpected venue responses count once and are withheld from analysis", async () => {
  const t = mock(),
    q = t.api(),
    symbol = "PEPPERSTONE:EURUSD";
  t.replies.push(
    { structuredContent: { symbol: "OTHER:EURUSD" } },
    { structuredContent: { data: { rows: [{ symbol: "FX:EURUSD" }] } } },
  );
  const history = await q.call(context, "tv_get_ohlcv", { symbol });
  const [batch] = await q.quotes(context, [symbol], ["close"]);
  for (const x of [history, batch]) {
    assert.equal(x.result, null);
    assert.equal(x.status, "mismatch");
  }
  assert.equal((await q.report()).failed, 2);
  assert.equal((await q.report()).attempts, 2);
  assert.match((await q.call(context, "tv_get_ohlcv", { symbol })).skip, /recorded/);
  assert.equal(t.sent.length, 2);
});
test("Pine needs a Pepperstone anchor and inspectable secondary sources", async () => {
  const t = mock(),
    q = t.api(),
    symbol = "PEPPERSTONE:EURUSD",
    method = "tv_run_pine_indicator";
  for (const args of [
    { symbol: "FX:EURUSD", code: "plot(close)" },
    { symbol, script_id: "STD;example" },
    { symbol, code: 'request.security("FX:EURUSD","60",close)' },
    { symbol, code: 'request.security(other, "60",close)' },
    { symbol, code: 'request.security_lower_tf("USDJPY","15",close)' },
  ])
    assert.match((await q.call(context, method, args)).skip, /Pepperstone/);
  assert.equal(t.sent.length, 0);
  await ok(
    q.call(context, method, {
      symbol,
      code: 'plot(request.security("PEPPERSTONE:USDJPY","60",close))',
    }),
  );
  await ok(
    q.call(context, method, {
      symbol,
      code: 'plot(request.security(syminfo.tickerid,"60",close))',
    }),
  );
  assert.equal(t.sent.length, 2);
});

test("retry skips completed batches across restart and reaches untouched symbols", async () => {
  const ids = Array.from({ length: 103 }, (_, i) => "PEPPERSTONE:Q" + String(i).padStart(3, "0"));
  for (const restart of [false, true]) {
    const t = mock(),
      first = t.api();
    t.replies.push({ structuredContent: { success: true } }, error(1));
    const interrupted = await first.quotes(context, ids, ["close"]);
    assert.equal(interrupted.length, 2);
    assert.equal(interrupted[1].status, "cooldown");
    t.add(600000);
    const next = restart ? t.api() : first;
    const resumed = await next.quotes(context, ids, ["close"], { retry: true });
    assert.equal(resumed.length, 3);
    assert.equal(resumed[1].status, "ok");
    assert.equal(resumed[2].status, "ok");
    assert.deepEqual(
      t.sent.map(([, a]) => a.symbols[0]),
      [ids[0], ids[50], ids[50], ids[100]],
    );
    assert.equal((await next.report()).retries, 1);
  }
});
test("provider deadlines survive old receipt pagination and expire independently", async () => {
  const daily = "2026-12-18T02:00:00.000Z",
    retry = "2026-12-18T03:00:00.000Z";
  const history = Array.from({ length: 239 }, (_, i) => [
    "2026-12-16T10:00:00Z",
    "NY",
    "old",
    "analysis",
    "index",
    0,
    "",
    "",
    String(i),
    "file",
    "idx",
  ]);
  history.push([
    "2026-12-16T05:00:00Z",
    "NY",
    "old",
    "scan",
    "daily",
    1,
    daily,
    retry,
    "old-ticket",
  ]);
  const t = mock(history, "2026-12-18T01:30:00Z");
  const state = await t.api().report();
  assert.equal(state.providerBlock, daily);
  assert.equal(state.attempts, 0);
  assert.match((await use(t.api())).skip, /provider daily/);
  t.go(daily);
  assert.match((await use(t.api())).skip, /provider retry/);
  t.go(retry);
  await ok(use(t.api()));
  assert.equal(t.sent.length, 1);
});
