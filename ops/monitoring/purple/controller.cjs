"use strict";

// One instance per assessment. Session coordination and usage survive process restarts.
// Pass only the connectors authorized for this caller. No account access is required.
module.exports = function createController(
  tools,
  { spreadsheetId: book, calendarScriptId, clock = Date.now } = {},
) {
  if (typeof book !== "string" || !/^[A-Za-z0-9_-]+$/.test(book))
    throw Error("Expected a ledger spreadsheet ID");
  if (
    calendarScriptId !== undefined &&
    (typeof calendarScriptId !== "string" || !/^USER;[a-zA-Z0-9_-]+$/.test(calendarScriptId))
  ) {
    throw Error("Expected a private calendar script ID");
  }
  const prefix = "mcp__codex_apps__";
  const day = 86400000,
    minute = 60000;
  const iso = (t) => new Date(t).toISOString();
  const end = (t) => (Math.floor(t / day) + 1) * day;
  const ttl = (x) => Date.parse(x) || 0;
  const zones = [
    ["Asia", "Asia/Singapore", "06:45 07:45 08:45 10:00 11:15 12:45 14:45"],
    ["Europe", "Europe/Berlin", "08:30 12:45 13:45"],
    ["NY", "America/New_York", "08:00 12:15 13:15 15:45 16:15"],
    ["Chicago", "America/Chicago", "08:00 13:30 15:45 16:15"],
  ].map(([s, z, h]) => [
    s,
    z,
    h.split(" "),
    new Intl.DateTimeFormat("en-GB", {
      timeZone: z,
      weekday: "short",
      hour: "2-digit",
      minute: "2-digit",
      hourCycle: "h23",
    }),
  ]);
  function slot(instant) {
    const when = new Date(instant);
    if (!Number.isFinite(+when)) throw Error("Specify scheduled instant with UTC offset");
    for (const [session, zone, hours, fmt] of zones) {
      const p = Object.fromEntries(fmt.formatToParts(when).map((i) => [i.type, i.value]));
      const hm = p.hour + ":" + p.minute;
      if (!hours.includes(hm)) continue;
      if (
        ["Sat", "Sun"].includes(p.weekday) &&
        !(session === "Asia" && ["06:45", "07:45", "10:00"].includes(hm))
      )
        continue;
      return { session, zone, hm, key: iso(when).slice(0, 16) + "Z" };
    }
    return null;
  }
  const unwrap = (r) => r?.structuredContent?.structuredContent ?? r?.structuredContent ?? r;
  async function drive(name, args) {
    const r = await tools[prefix + "google_drive_" + name]({ spreadsheet_id: book, ...args });
    if (!r || r.isError || r.structuredContent?.isError) throw Error("Shared ledger unavailable");
    return unwrap(r);
  }
  // Append-only event stream, newest first. Atomic insert + write never updates another ticket.
  async function write(row) {
    const values = row.map((v) => ({
      userEnteredValue: typeof v === "number" ? { numberValue: v } : { stringValue: v },
    }));
    const r = await drive("batch_update_spreadsheet", {
      requests: [
        {
          insertDimension: {
            range: { sheetId: 0, dimension: "ROWS", startIndex: 1, endIndex: 2 },
            inheritFromBefore: false,
          },
        },
        {
          updateCells: {
            start: { sheetId: 0, rowIndex: 1, columnIndex: 0 },
            rows: [{ values }],
            fields: "userEnteredValue",
          },
        },
      ],
    });
    if (r?.replies?.length !== 2) throw Error("Unverified ledger write. Reconcile before retry");
  }
  async function read() {
    const rows = [],
      low = clock() - day - 3600000;
    let stamp;
    for (let start = 1; ; start += 240) {
      const p = await drive("get_spreadsheet_range", {
        sheet_name: "Journal",
        range: "A" + start + ":L" + (start + 239),
        value_render_option: "UNFORMATTED_VALUE",
      });
      if (!Array.isArray(p?.values) || (start === 1 && p.values[0]?.[0] !== "Recorded UTC"))
        throw Error("Journal read incomplete");
      if (start > 1 && stamp !== p.modified_time)
        throw Error("Ledger changed during paging. Reread");
      stamp = p.modified_time;
      const items = start === 1 ? p.values.slice(1) : p.values;
      if (items.some((r) => !ttl(r[0]) || !r[8] || !Number.isInteger(r[5])))
        throw Error("Malformed ledger row");
      rows.push(...items);
      if (p.values.length < 240) break;
      if (ttl(items.at(-1)[0]) < low) {
        // Usage expires before some provider holds. Read just the older
        // deadline columns from the same sheet revision, without recharging
        // yesterday's calls or replaying stale claims and cache entries.
        const tail = await drive("get_spreadsheet_range", {
          sheet_name: "Journal",
          range: "G" + (start + 240) + ":H",
          value_render_option: "UNFORMATTED_VALUE",
        });
        if (!stamp || stamp !== tail?.modified_time)
          throw Error("Ledger changed during paging. Reread");
        if (tail.values !== null && !Array.isArray(tail.values))
          throw Error("Provider deadlines unavailable");
        const now = clock();
        for (const [reset, retry] of tail.values ?? []) {
          if (ttl(reset) > now || ttl(retry) > now)
            rows.push(["", "", "", "", "restriction", 0, reset, retry]);
        }
        break;
      }
    }
    return rows.reverse();
  }
  // Input keys are used for deduplication only. No provider payload, price or credentials in Drive.
  const canonical = (v) =>
    Array.isArray(v)
      ? v.map(canonical)
      : v && typeof v === "object"
        ? Object.fromEntries(
            Object.keys(v)
              .sort()
              .map((k) => [k, canonical(v[k])]),
          )
        : v;
  function hash(v) {
    let a = 2166136261,
      b = 123456789;
    for (const c of JSON.stringify(canonical(v))) {
      a = Math.imul(a ^ c.charCodeAt(0), 16777619);
      b = Math.imul(b ^ c.charCodeAt(0), 2246822519);
    }
    return (a >>> 0).toString(36) + "-" + (b >>> 0).toString(36);
  }
  const sid = () => clock().toString(36) + "-" + Math.random().toString(36).slice(2);
  function classify(result, t) {
    const data = unwrap(result);
    const err =
      !result ||
      result?.isError ||
      result?.structuredContent?.isError ||
      data?.isError ||
      data?.success === false ||
      data?.error ||
      data?.error_code ||
      result instanceof Error;
    const body = [
      typeof result === "string" ? result : "",
      result instanceof Error ? result.message : "",
      data?.detail,
      data?.message,
      data?.error_code,
      data?.status === 429 ? "HTTP 429" : "",
      JSON.stringify(data?.error_details),
      JSON.stringify(data?.error),
      JSON.stringify(data?.warnings),
      JSON.stringify(data?._meta),
      JSON.stringify(result?._meta),
      ...(Array.isArray(result?.content) ? result.content : []).map((x) => x.text?.slice(0, 2500)),
    ]
      .join(" ")
      .slice(0, 12000);
    const limited =
      /TOOL_QUOTA_EXCEEDED|tool_pre_invoke|ToolQuotaPlugin|rate.limit|too many requests|(?:HTTP|code|status|error)[ :="]+429\b/i.test(
        body,
      );
    const daily =
      /reached (?:your |the )?daily (?:usage |call |request |tool.call )?(?:limit|quota)|daily (?:usage |call |request |tool.call )?(?:quota|limit) (?:has been |is )?(?:exhausted|exceeded|reached)|daily_limit_exceeded/i.test(
        body,
      );
    const cool =
      /cooldown|cool.down/i.test(body) && (limited || err || /retry|enabled|lifted/i.test(body));
    const meta = data?._meta?.quota ?? result?._meta?.quota ?? data?.quota ?? {};
    const meter = meta.daily_remaining;
    const left = Number.isInteger(meter) && meter >= 0 && meter <= 500 ? meter : "";
    const reset = ttl(
      meta.reset_at ??
        data?.reset_at ??
        body.match(
          /(?:reset|restored|retry)[^\d]{0,25}(\d{4}-\d\d-\d\dT[\d:.]+(?:Z|[+-]\d\d:\d\d))/i,
        )?.[1],
    );
    const d = body.match(/(\d+)[- ]*(minutes?|mins?|seconds?|secs?)\b/i);
    const delay = Number(
      data?.retry_after_seconds ??
        meta.retry_after_seconds ??
        body.match(/retry[-_ ]after["\s:]+(\d+)/i)?.[1],
    );
    const seconds =
      delay > 0 ? delay : d ? Number(d[1]) * (/^m/i.test(d[2]) ? 60 : 1) : cool ? 600 : 60;
    const until = daily || left === 0 ? (reset > t ? reset : end(t)) : 0;
    const retry =
      cool || ((limited || delay > 0) && !daily)
        ? Math.max(t + seconds * 1000, ttl(data?.retry_at), !daily && reset > t ? reset : 0)
        : 0;
    const status = daily
      ? "daily"
      : cool
        ? "cooldown"
        : limited
          ? "rate"
          : err || /"error_code"\s*:|INVALID_ARGUMENT/i.test(body)
            ? "error"
            : data?.partial
              ? "partial"
              : "ok";
    const note = /less than 10%/i.test(body)
      ? "Under 10% warning"
      : /INVALID_ARGUMENT/.test(body)
        ? "INVALID_ARGUMENT"
        : /ToolQuotaPlugin/.test(body)
          ? "ToolQuotaPlugin"
          : "";
    return { status, until, retry, left, note };
  }
  function snapshot(rows, now = clock()) {
    const today = end(now) - day,
      tickets = new Map(),
      claims = new Set(),
      sent = [],
      keys = new Map();
    const sessions = { Asia: 0, Europe: 0, NY: 0, Chicago: 0, Manual: 0, Calendar: 0, Legacy: 0 };
    let attempts = 0,
      failed = 0,
      uncertain = 0,
      pending = 0,
      retries = 0,
      daily = 0,
      cool = 0,
      remaining = null,
      asof = null,
      partial = 0,
      scans = 0;
    for (const row of rows) {
      const [at, s, run, method, status, n, d, c, id, note, key, meter] = row;
      if (status === "claim") {
        claims.add(run);
        continue;
      }
      if (status === "void") {
        tickets.delete(id);
        continue;
      }
      if (status === "pending" || n) tickets.set(id, { row });
      if (status !== "pending" && tickets.has(id)) tickets.get(id).receipt = row;
      daily = Math.max(daily, ttl(d));
      cool = Math.max(cool, ttl(c));
      if (ttl(at) >= today && Number.isInteger(meter)) {
        remaining = meter;
        asof = at;
      } else if (n && ttl(at) >= today) {
        remaining = null;
        asof = null;
      }
    }
    for (const { row, receipt } of tickets.values()) {
      const [at, s, run, method, , n, , , , note, key] = row;
      const time = ttl(at),
        finished = ttl(receipt?.[0]) || time,
        result = receipt?.[4] || "pending";
      if (finished > now - minute || (!receipt && time > now - 2 * minute))
        sent.push(...Array(n).fill(finished || time));
      if (key) keys.set(run + "|" + key, result);
      if (time < today) continue;
      attempts += n;
      sessions[s] = (sessions[s] || 0) + n;
      if (["cooldown", "daily", "error", "rate", "uncertain", "mismatch"].includes(result))
        failed += n;
      if (result === "pending") pending += n;
      if (result === "uncertain") uncertain += n;
      if (result === "partial") partial += n;
      if (note === "retry") retries += n;
      if (method === "tv_run_screener") scans += n;
    }
    sent.sort((a, b) => a - b);
    const minuteUntil = sent.length >= 50 ? sent.at(-50) + minute : 0;
    return {
      dayUTC: iso(now).slice(0, 10),
      attempts,
      sessions,
      failed,
      pending,
      uncertain,
      partial,
      retries,
      scans,
      providerRemaining: remaining,
      meterAt: asof,
      localHeadroom: Math.max(0, 500 - attempts),
      reset: iso(daily > now ? daily : end(now)),
      providerBlock: daily > now ? iso(daily) : null,
      cooldown: cool > now ? iso(cool) : null,
      last60s: sent.length,
      rateUntil: minuteUntil > now ? iso(minuteUntil) : null,
      claims,
      keys,
    };
  }
  // Floors protect later sessions, not ceilings. Unused windows release automatically.
  function budget(a, s, now) {
    const keep = { Manual: Math.max(0, 60 - a.sessions.Manual), Calendar: 0, NY: 0, Chicago: 0 };
    let open = 0;
    for (let t = now - (now % (15 * minute)); t < end(now); t += 15 * minute) {
      const origin = slot(t);
      if (origin) {
        open++;
        if (origin.session === "NY") keep.NY += 24;
        if (origin.session === "Chicago") keep.Chicago += 25;
      }
    }
    if (now < end(now) - 90 * minute) keep.Calendar = Math.max(0, 10 - a.sessions.Calendar);
    const free = a.providerBlock ? 0 : Math.min(a.localHeadroom, a.providerRemaining ?? 500);
    const reserve = Object.entries(keep).reduce((v, [name, n]) => v + (name === s ? 0 : n), 0);
    const total = reserve + (keep[s] || 0);
    const room =
      total > free && keep[s] ? Math.ceil((free * keep[s]) / total) : Math.max(0, free - reserve);
    return { protected: keep, room, suggested: Math.ceil(room / Math.max(open, 1)) };
  }
  function gate(a, s, now) {
    if (a.providerBlock) return "provider daily limit until " + a.providerBlock;
    if (a.cooldown) return "provider retry after " + a.cooldown;
    if (a.last60s >= 50)
      return "rolling minute limit. Refresh after " + (a.rateUntil || iso(now + minute));
    if (!a.localHeadroom) return "local attempt ceiling until " + a.reset;
    if (!budget(a, s, now).room) return "capacity protected for other sessions";
    return null;
  }
  async function report(s = "Manual") {
    const a = snapshot(await read());
    const { keys, claims, ...stats } = a;
    const local = (offset) =>
      iso(ttl(a.reset) + offset * 3600000)
        .slice(0, 16)
        .replace("T", " ");
    return {
      ...stats,
      resetSGT: local(8),
      resetJST: local(9),
      ...budget(a, s, clock()),
      hold: gate(a, s, clock()),
      knownUsable: a.providerBlock ? 0 : null,
    };
  }
  async function claim(ctx) {
    check(ctx);
    const id = sid();
    if ((await read()).some((r) => r[4] === "claim" && r[2] === ctx.key)) return false;
    await write([iso(clock()), ctx.session, ctx.key, "report", "claim", 0, "", "", id]);
    const first = (await read()).find((r) => r[4] === "claim" && r[2] === ctx.key);
    if (!first) throw Error("Unconfirmed session claim");
    return first[8] === id;
  }
  function check(x) {
    if (
      !x ||
      !["Asia", "Europe", "Chicago", "NY", "Manual", "Calendar", "Legacy"].includes(x.session) ||
      typeof x.key !== "string" ||
      !/^[A-Za-z0-9:._-]{3,72}$/.test(x.key)
    )
      throw Error("Invalid run identity");
  }
  // Gate before any ledger reservation. A valid prefix is necessary but cannot
  // prove availability. The caller must still verify the returned instrument.
  const pepperstone = (s) =>
    typeof s === "string" && /^PEPPERSTONE:[A-Za-z0-9_][A-Za-z0-9_.!-]*$/.test(s);
  const explicit = (list) => Array.isArray(list) && list.length > 0 && list.every(pepperstone);
  function feedAllowed(method, args) {
    if (method === "tv_get_symbol_data_batch")
      return explicit(args.symbols) && args.symbols.length <= 50;
    if (method === "tv_run_screener") return explicit(args.symbolset) && !args.filters?.index;
    if (method === "tv_search_symbols") return pepperstone(args.query);
    if (method === "tv_run_pine_indicator") {
      // Require inspectable source. Only literal Pepperstone tickers and the
      // verified chart ticker may be used in secondary price requests.
      if (!pepperstone(args.symbol) || !args.code || args.script_id) return false;
      const source = args.code.replace(/\/\/[^\n]*/g, "");
      if (/\bimport\s|\bticker\s*\.|\binput\s*\.\s*symbol\b/.test(source)) return false;
      for (const match of source.matchAll(/\brequest\s*\.\s*/g)) {
        const request = source.slice(match.index + match[0].length);
        if (
          !/^security(?:_lower_tf)?\s*\(\s*(?:symbol\s*=\s*)?(?:syminfo\.tickerid|["']PEPPERSTONE:[A-Za-z0-9_][A-Za-z0-9_.!-]*["'])\s*,/.test(
            request,
          )
        )
          return false;
      }
      return true;
    }
    if (
      [
        "tv_get_symbol_data",
        "tv_get_ohlcv",
        "tv_get_technicals_rating",
        "tv_get_news",
        "tv_get_documents",
      ].includes(method)
    )
      return pepperstone(args.symbol);
    // Watchlist inventory and macro calendars are metadata, not price feeds.
    return args.symbol === undefined || pepperstone(args.symbol);
  }
  function wrongFeed(method, args, data) {
    if (
      !data ||
      ![
        "tv_get_symbol_data",
        "tv_get_symbol_data_batch",
        "tv_get_ohlcv",
        "tv_get_technicals_rating",
        "tv_run_pine_indicator",
        "tv_run_screener",
      ].includes(method)
    )
      return false;
    const expected = new Set(args.symbols ?? args.symbolset ?? [args.symbol]);
    const rows = data.rows ?? data.data?.rows ?? (Array.isArray(data.data) ? data.data : []);
    return [data, ...(Array.isArray(rows) ? rows : [])].some((row) => {
      const symbol = row?.symbol ?? row?.s;
      return (
        (row?.exchange && row.exchange !== "PEPPERSTONE") ||
        (typeof symbol === "string" && symbol.includes(":") && !expected.has(symbol))
      );
    });
  }
  const memory = new Map();
  async function call(ctx, method, args = {}, opt = {}) {
    check(ctx);
    const allowed =
      /^(?:tv_get_[a-z_]+|tv_search_[a-z_]+|tv_run_screener|tv_run_pine_indicator|tv_validate_pine_script|watchlist_(?:list_watchlists|get_watchlist|get_active_watchlist))$/;
    if (
      !allowed.test(method) &&
      !(
        ctx.session === "Calendar" &&
        method === "tv_update_pine_script" &&
        calendarScriptId &&
        args.script_id === calendarScriptId
      )
    )
      throw Error("Outside research scope");
    if (!feedAllowed(method, args)) return { skip: "Pepperstone feed required" };
    if (method === "tv_run_screener" && new Date(clock() + 8 * 3600000).getUTCDay() === 0)
      return { skip: "Sunday screener policy" };
    const dispatch = tools[prefix + "tradingview_mcp_" + method];
    if (typeof dispatch !== "function") throw Error("Connector tool unavailable");
    const key = hash([method, args, opt.freshAsOf || ""]),
      cacheKey = ctx.key + "|" + key;
    const id = sid(),
      rows = await read(),
      before = snapshot(rows),
      prior = before.keys.get(cacheKey);
    if (prior === "ok" && memory.has(cacheKey))
      return { cached: true, result: memory.get(cacheKey) };
    if (prior && !(opt.retry && ["error", "rate", "cooldown", "daily", "partial"].includes(prior)))
      return { skip: "already recorded " + prior, completed: prior === "ok" };
    if (
      opt.retry &&
      rows.some((r) => r[2] === ctx.key && r[9] === "retry" && r[10] === key && r[4] === "pending")
    )
      return { skip: "retry already reserved" };
    const hold = gate(before, ctx.session, clock());
    if (hold) return { skip: hold };
    const now = clock(),
      entry = [
        iso(now),
        ctx.session,
        ctx.key,
        method,
        "pending",
        1,
        "",
        "",
        id,
        opt.retry && prior ? "retry" : "initial",
        key,
      ];
    await write(entry);
    const all = await read(),
      index = all.findIndex((r) => r[8] === id);
    if (index < 0 || all[index][10] !== key) throw Error("Unconfirmed reservation. No dispatch");
    const earlier = snapshot(all.slice(0, index)),
      latest = snapshot(all);
    const race = earlier.keys.get(cacheKey);
    const deferred =
      gate(earlier, ctx.session, clock()) ||
      latest.providerBlock ||
      latest.cooldown ||
      (race && race !== prior && "duplicate") ||
      (end(now) !== end(clock()) && "UTC date changed") ||
      (clock() - now >= minute && "reservation expired");
    const receipt = (status, until = 0, retry = 0, note = "", left = "") => [
      iso(clock()),
      ctx.session,
      ctx.key,
      method,
      status,
      0,
      until ? iso(until) : "",
      retry ? iso(retry) : "",
      id,
      note,
      key,
      left,
    ];
    if (deferred) {
      await write(receipt("void"));
      return { skip: deferred };
    }
    let result, info;
    try {
      result = await dispatch(args);
      info = classify(result, clock());
      if (["ok", "partial"].includes(info.status) && wrongFeed(method, args, unwrap(result))) {
        info.status = "mismatch";
        info.note = "Unexpected feed";
        result = null;
      }
    } catch (e) {
      info = classify(e instanceof Error ? e : new Error(String(e)), clock());
      if (info.status === "error") info.status = "uncertain";
      result = {
        isError: true,
        content: [{ type: "text", text: "Dispatch error. Reconcile before retry." }],
      };
    }
    const { status, until, retry, note, left } = info;
    await write(receipt(status, until, retry, note, left));
    if (status === "ok") memory.set(cacheKey, result);
    return {
      result,
      ...(status === "mismatch" ? { skip: "Unexpected feed" } : {}),
      status,
      waitUntil: Math.max(until, retry) ? iso(Math.max(until, retry)) : null,
    };
  }
  function batches(symbols, size = 50) {
    if (!Number.isInteger(size) || size < 1 || size > 50) throw Error("Batch size must be 1 to 50");
    const ids = [...new Set(symbols)].sort();
    if (ids.some((s) => !/^[^\s:]+:[^\s:]+$/.test(s))) throw Error("Use qualified ticker IDs");
    return Array.from({ length: Math.ceil(ids.length / size) }, (_, i) =>
      ids.slice(i * size, (i + 1) * size),
    );
  }
  async function quotes(ctx, symbols, columns, opt = {}) {
    const out = [];
    const omitted = [...new Set(symbols.filter((s) => !pepperstone(s)))];
    if (omitted.length) out.push({ ids: omitted, skip: "Pepperstone feed required" });
    for (const ids of batches(symbols.filter(pepperstone))) {
      const response = await call(ctx, "tv_get_symbol_data_batch", { symbols: ids, columns }, opt);
      out.push({ ids, ...response });
      if (response.waitUntil || (response.skip && !response.completed)) break;
    }
    return out;
  }
  // Reuse only the owner's prior analysis. Store a reference, never market data.
  function barKey(x) {
    if (
      !x ||
      !pepperstone(x.symbol) ||
      !x.session ||
      !x.adjustment ||
      !x.version ||
      !["15", "60", "240", "720", "1D"].includes(x.tf) ||
      !ttl(x.close) ||
      ttl(x.close) > clock()
    )
      throw Error("Require a verified completed bar and full context");
    return hash([
      "SAP+midpoint",
      x.symbol,
      x.session,
      x.adjustment,
      x.tf,
      iso(ttl(x.close)),
      x.version,
    ]);
  }
  async function indexBars(ctx, contexts, fileId) {
    check(ctx);
    if (!/^[A-Za-z0-9_-]{18,100}$/.test(fileId)) throw Error("Expected private report file ID");
    const keys = [...new Set(contexts.map(barKey))];
    if (!keys.length) return;
    if (keys.length > 1000) throw Error("Use a compact report index");
    await write([
      iso(clock()),
      ctx.session,
      ctx.key,
      "analysis index",
      "index",
      0,
      "",
      "",
      sid(),
      fileId,
      keys.join(" "),
    ]);
  }
  async function reuse(contexts) {
    const known = new Map();
    for (const row of await read())
      if (row[4] === "index" && ttl(row[0]) >= clock() - day)
        for (const key of row[10].split(" ")) known.set(key, row[9]);
    return contexts.map((x) => ({ context: x, priorFile: known.get(barKey(x)) || null }));
  }
  return {
    slot,
    call,
    claim,
    report,
    batches,
    quotes,
    indexBars,
    reuse,
    barKey,
    snapshot,
    budget,
    gate,
    classify,
  };
};
