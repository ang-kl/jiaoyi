import test from 'node:test';
import assert from 'node:assert/strict';
import { createLiveUpdater, priceDirection, startOwnerPage } from '../../src/owner_assessments.mjs';

const flush = async () => {
  for (let i = 0; i < 12; i += 1) await Promise.resolve();
};

function clock() {
  let at = 0;
  let serial = 0;
  const timers = new Map();
  return {
    now: () => at,
    set: (callback, delay) => {
      const id = ++serial;
      timers.set(id, { callback, due: at + delay });
      return id;
    },
    clear: id => timers.delete(id),
    count: () => timers.size,
    async advance(milliseconds) {
      const target = at + milliseconds;
      let steps = 0;
      while (true) {
        const next = [...timers.entries()]
          .filter(([, item]) => item.due <= target)
          .sort((a, b) => a[1].due - b[1].due || a[0] - b[0])[0];
        if (!next) break;
        assert.ok(++steps < 1000, 'a bounded clock must not hide a busy loop');
        timers.delete(next[0]);
        at = next[1].due;
        next[1].callback();
        await flush();
      }
      at = target;
      await flush();
    },
  };
}

function harness({ active = true, market = true } = {}) {
  const timer = clock();
  const state = { active, market };
  const requests = [];
  const applied = [];
  const statuses = [];
  const pauses = [];
  const controller = createLiveUpdater({
    isActive: () => state.active,
    canPoll: () => state.market,
    fetchUpdate: signal => {
      let resolve;
      let reject;
      const pending = new Promise((yes, no) => { resolve = yes; reject = no; });
      // Deliberately ignore abort until the test settles the promise. This
      // catches stale repaint and concurrent physical request races.
      requests.push({ signal, resolve, reject });
      return pending;
    },
    applyUpdate: value => applied.push(value),
    status: (...values) => statuses.push(values),
    onPause: () => pauses.push(timer.now()),
    setTimer: timer.set,
    clearTimer: timer.clear,
    now: timer.now,
  });
  return { timer, state, requests, applied, statuses, pauses, controller };
}

test('inactive pages and closed/unknown markets make no automatic requests', async () => {
  for (const options of [{ active: false }, { market: false }]) {
    const h = harness(options);
    h.controller.sync();
    await h.timer.advance(30_000);
    assert.equal(h.requests.length, 0);
    assert.equal(h.applied.length, 0);
    assert.equal(h.timer.count(), 0);
    h.controller.stop();
  }
});

test('active open-market updates are single-flight and wait five seconds after completion', async () => {
  const h = harness();
  h.controller.sync();
  await flush();
  assert.equal(h.requests.length, 1);
  await h.timer.advance(9_000);
  assert.equal(h.requests.length, 1, 'a slow response must not overlap a second request');
  h.requests[0].resolve({ sequence: 1 });
  await flush();
  assert.deepEqual(h.applied, [{ sequence: 1 }]);
  await h.timer.advance(4_999);
  assert.equal(h.requests.length, 1);
  await h.timer.advance(1);
  assert.equal(h.requests.length, 2);
  h.controller.stop();
});

test('blur aborts the request and a late successful response cannot repaint or restart polling', async () => {
  const h = harness();
  h.controller.sync();
  await flush();
  h.state.active = false;
  h.controller.sync();
  assert.equal(h.requests[0].signal.aborted, true);
  h.requests[0].resolve({ stale: true });
  await flush();
  await h.timer.advance(30_000);
  assert.deepEqual(h.applied, []);
  assert.equal(h.requests.length, 1);
  assert.equal(h.timer.count(), 0);
  h.controller.stop();
});

test('rapid resume events wait for the aborted physical request and then resume exactly once', async () => {
  const h = harness();
  h.controller.sync();
  await flush();
  h.state.active = false;
  h.controller.sync();
  h.state.active = true;
  h.controller.sync();
  h.controller.sync();
  h.controller.sync();
  await flush();
  assert.equal(h.requests.length, 1);
  h.requests[0].resolve({ stale: true });
  await flush();
  assert.equal(h.requests.length, 2);
  assert.deepEqual(h.applied, []);
  assert.equal(h.requests[1].signal.aborted, false);
  h.controller.sync();
  h.controller.sync();
  assert.equal(h.requests[1].signal.aborted, false, 'duplicate active events do not cancel the current request');
  h.requests[1].resolve({ sequence: 2 });
  await flush();
  assert.deepEqual(h.applied, [{ sequence: 2 }]);
  await h.timer.advance(5_000);
  assert.equal(h.requests.length, 3);
  h.controller.stop();
});

test('a response crossing a market boundary cannot repaint, and no closed-market timer is retained', async () => {
  const h = harness();
  h.controller.sync();
  await flush();
  h.state.market = false;
  h.requests[0].resolve({ afterClose: true });
  await flush();
  await h.timer.advance(30_000);
  assert.deepEqual(h.applied, []);
  assert.equal(h.requests.length, 1);
  assert.equal(h.timer.count(), 0);
  h.state.market = true;
  h.controller.sync();
  await flush();
  assert.equal(h.requests.length, 2, 'an explicit active-market recheck can resume');
  h.controller.stop();
});

test('read failures stop automatic retries until an explicit recheck', async () => {
  const h = harness();
  h.controller.sync();
  await flush();
  h.requests[0].reject(new Error('owner read unavailable'));
  await flush();
  await h.timer.advance(30_000);
  assert.equal(h.requests.length, 1);
  assert.deepEqual(h.applied, []);
  assert.equal(h.timer.count(), 0);
  h.controller.sync();
  await flush();
  assert.equal(h.requests.length, 2);
  h.controller.stop();
});

test('the ten-second request timeout aborts and refuses a late response without retrying', async () => {
  const h = harness();
  h.controller.sync();
  await flush();
  await h.timer.advance(10_000);
  assert.equal(h.requests[0].signal.aborted, true);
  h.requests[0].resolve({ tooLate: true });
  await flush();
  await h.timer.advance(30_000);
  assert.deepEqual(h.applied, []);
  assert.equal(h.requests.length, 1);
  assert.equal(h.timer.count(), 0);
  h.controller.stop();
});

test('pagehide stop stays stopped after late completion even if the document still reports focus', async () => {
  const h = harness();
  h.controller.sync();
  await flush();
  h.controller.stop();
  h.requests[0].resolve({ stale: true });
  await flush();
  await h.timer.advance(30_000);
  assert.deepEqual(h.applied, []);
  assert.equal(h.requests.length, 1);
  assert.equal(h.timer.count(), 0);
});

test('a market closing between requests clears live presentation without making another request', async () => {
  const h = harness();
  h.controller.sync();
  h.requests[0].resolve({ current: true });
  await flush();
  assert.equal(h.pauses.length, 0);
  h.state.market = false;
  await h.timer.advance(5_000);
  assert.equal(h.requests.length, 1);
  assert.equal(h.pauses.length, 1);
  assert.equal(h.timer.count(), 0);
  assert.match(h.statuses.at(-1)[0], /Updates paused/);
});

test('price direction uses a newer comparable exit-side quote, never entry price or inferred P&L', () => {
  const before = {side: 'buy', bid: '100', ask: '102', quoteAt: '2026-11-02T00:00:00Z'};
  const after = {...before, bid: '101', ask: '101.5', quoteAt: '2026-11-02T00:00:01Z'};
  assert.deepEqual(priceDirection(before, after), {direction: 'up', text: 'Price ↑ +1'});
  assert.deepEqual(priceDirection({...before, side: 'sell'}, {...after, side: 'sell'}),
    {direction: 'down', text: 'Price ↓ −0.5'});
  assert.equal(priceDirection(before, {...after, bid: '100'}).direction, 'unchanged');
  for (const current of [
    {...after, quoteAt: before.quoteAt},
    {...after, quoteAt: '2026-11-01T23:59:59Z'},
    {...after, quoteAt: 'invalid'},
    {...after, side: 'sell'},
    {...after, bid: ''},
    {...after, bid: 'NaN'},
  ]) assert.equal(priceDirection(before, current).direction, 'unknown');
  assert.equal(priceDirection(undefined, after).direction, 'unknown');
  assert.equal(priceDirection({...before, bid: ''}, after).direction, 'unknown');
});

for (const stage of ['TP1', 'TP2']) {
  test('adaptive ' + stage + ' vanishes on its own deadline while a refresh is pending', async () => {
    const timer = clock();
    const originalNow = Date.now;
    const start = Date.parse('2026-05-01T12:04:59Z');
    Date.now = () => start + timer.now();
    const panel = {
      textContent: 'Ask ≤ 40.75',
      dataset: {targetStage: stage, tp1Until: new Date(start + 1000).toISOString()},
      removeAttribute: key => {
        assert.equal(key, 'data-tp1-until');
        delete panel.dataset.tp1Until;
      },
    };
    const row = {
      dataset: {positionKey: '9:1', marketOpenUntil: new Date(start + 60000).toISOString()},
      classList: {contains: () => false, remove: () => {}},
      querySelector: key => key === '[data-tp1-until]' && panel.dataset.tp1Until ? panel : null,
    };
    const doc = {
      visibilityState: 'visible', hasFocus: () => true, addEventListener: () => {},
      querySelectorAll: () => [row],
      getElementById: () => ({textContent: '', closest: () => null}),
    };
    const win = {
      setTimeout: timer.set, clearTimeout: timer.clear, addEventListener: () => {},
      fetch: () => new Promise(() => {}),
    };
    let updater;
    try {
      updater = startOwnerPage(doc, win);
      await timer.advance(999);
      assert.match(panel.textContent, /40\.75/);
      await timer.advance(1);
      assert.equal(panel.textContent, 'Jiaoyi ' + stage + ' · Waiting for fresh review');
      assert.equal(panel.dataset.tp1Until, undefined);
    } finally {
      updater?.stop();
      Date.now = originalNow;
    }
  });
}

// Exercise the actual page's window gate, not a separately modelled canPoll.
async function boundaryPage(replyWindow) {
  const timer = clock();
  const boundary = Date.parse('2026-11-04T00:00:00Z');
  const originalNow = Date.now;
  Date.now = () => boundary + timer.now();
  await timer.advance(100);
  let reads = 0;
  const label = {textContent: '', closest: () => null};
  const row = {
    dataset: {positionKey: '9:201', marketOpenUntil: new Date(boundary).toISOString()},
    classList: {contains: () => false, remove: () => {}}, querySelector: () => null,
  };
  const container = {dataset: {}, querySelector: () => null};
  const doc = {
    visibilityState: 'visible', hasFocus: () => true, addEventListener: () => {},
    querySelectorAll: () => [row],
    getElementById: id => id === 'live-update-status' ? label : id === 'positions-9' ? container : null,
    createElement: () => assert.fail('expired/stale evidence must not render a fresh row'),
  };
  const win = {
    setTimeout: timer.set, clearTimeout: timer.clear, addEventListener: () => {},
    fetch: async () => {
      const window = replyWindow(++reads, boundary);
      return {ok: true, json: async () => ({accounts: [{
        account_id: 9, evidence_complete: true, position_ids: [201], positions: [{
          id: 201, live_update: {
            eligible: false, valid_until: null, market_open_until: window,
            reason: window ? 'quote_stale' : 'market_closed',
          },
        }],
      }]})};
    },
  };
  const updater = startOwnerPage(doc, win);
  await flush();
  return {timer, row, label, reads: () => reads, stop: () => {updater.stop(); Date.now = originalNow;}};
}

test('a pre-boundary observer snapshot gets one delayed retry and a published future window resumes polling', async () => {
  const h = await boundaryPage((read, boundary) => new Date(boundary + (read === 1 ? 0 : 60_000)).toISOString());
  try {
    assert.equal(h.reads(), 1);
    await h.timer.advance(4_999);
    assert.equal(h.reads(), 1, 'retry retains the normal five-second delay');
    await h.timer.advance(1);
    assert.equal(h.reads(), 2);
    assert.ok(Date.parse(h.row.dataset.marketOpenUntil) > Date.now());
    assert.equal(h.timer.count(), 1, 'the published future window keeps normal polling alive');
    assert.match(h.label.textContent, /Waiting for fresh evidence/);
  } finally {h.stop();}
});

test('expired-window retries are bounded and a closed or unknown reply stops immediately', async () => {
  for (const mode of ['unchanged', 'closed', 'unknown']) {
    const h = await boundaryPage((_, boundary) => mode === 'unchanged' ? new Date(boundary).toISOString() : mode === 'closed' ? null : '');
    try {
      await h.timer.advance(30_000);
      assert.equal(h.reads(), mode === 'unchanged' ? 2 : 1, mode);
      assert.equal(h.timer.count(), 0, mode);
      assert.match(h.label.textContent, /Updates paused/);
    } finally {h.stop();}
  }
});

test('an initially empty account discovers a backed position without reloading and pauses on blur', async () => {
  const timer = clock();
  let reads = 0;
  let focused = true;
  const until = new Date(Date.now() + 120000).toISOString();
  const label = {closest: () => null};
  const rows = [];
  const card = {tagName:'ARTICLE', dataset:{positionKey:'9:34',marketOpenUntil:until},
    classList:{add(){},remove(){},contains:()=>false}, querySelector:()=>null};
  const container = {dataset:{positionLayout:'cards'},querySelector:key=>key==='[data-position-key]' ? rows[0] : {remove(){}},
    append:row=>rows.push(row)};
  const doc = {
    visibilityState:'visible',hasFocus:()=>focused,addEventListener(){},querySelectorAll:()=>rows,
    getElementById:id=>id==='live-update-status'?label:id==='positions-9'?container:null,
    createElement:()=>({content:{firstElementChild:card}})
  };
  const win={setTimeout:timer.set,clearTimeout:timer.clear,addEventListener(){},fetch:async()=>{
    const hasPosition=++reads>1;
    return {ok:true,json:async()=>({accounts:[{account_id:9,evidence_complete:true,
      position_ids:hasPosition?[34]:[],positions:hasPosition?[{id:34,card_html:'<article></article>',
        live_update:{eligible:true,market_open_until:until,valid_until:until}}]:[]}]})};
  }};
  const updater=startOwnerPage(doc,win);
  await flush();
  await timer.advance(29999);
  assert.equal(reads,1);
  await timer.advance(1);
  assert.deepEqual(rows,[card]);
  focused=false;
  updater.sync();
  await timer.advance(60000);
  assert.equal(reads,2);
  assert.equal(timer.count(),0);
});
