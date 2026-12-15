import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { setImmediate as nextTurn } from 'node:timers/promises';
import vm from 'node:vm';

function mount(t) {
  t.mock.timers.enable({ apis: ['setTimeout', 'Date'] });
  const writes = [];
  const port = { postMessage: data => { if (data.type === 'state.save') writes.push(data); } };
  let connect;
  const window = {
    __lingxiVisualizationBoot: { generation: 7 },
    parent: {}, addEventListener(type, callback) { if (type === 'message') connect = callback; },
  };
  vm.runInNewContext(readFileSync(new URL('../assets/content-runtime.js', import.meta.url), 'utf8'), {
    window, document: { documentElement: {}, addEventListener() {} },
    requestAnimationFrame: () => 1, ResizeObserver: class { observe() {} },
    TextEncoder, setTimeout, clearTimeout, Date,
  });
  connect({ source: window.parent, data: { type: 'lingxi.connect', generation: 7 }, ports: [port] });
  const settle = (data = {}) => port.onmessage({ data: {
    generation: 7, requestId: writes.at(-1).requestId, type: 'state.saved', version: writes.length, ...data,
  } });
  return { api: window.lingxi, settle, writes, tick: ms => t.mock.timers.tick(ms) };
}

test('disjoint partial updates share a write and preserve explicit null', async t => {
  const { api, settle, writes, tick } = mount(t);
  const input = { x: 1 };
  const first = api.saveState({ modelContent: input });
  input.x = 9;
  const second = api.saveState({ privateContent: false });
  tick(250);
  assert.equal(writes.length, 1);
  assert.equal(writes[0].modelContent, '{"x":1}');
  assert.equal(writes[0].privateContent, 'false');
  settle();
  await Promise.all([first, second]);
  const clear = api.saveState({ modelContent: null });
  tick(250);
  assert.equal(writes[1].modelContent, 'null');
  assert.equal(writes[1].privateContent, 'false');
  settle();
  await clear;
});

test('a continuous stream shares a batch and flushes within one second', async t => {
  const { api, settle, writes, tick } = mount(t);
  const first = api.saveState({ modelContent: 'orders' });
  for (let i = 1; i <= 9; i++) {
    tick(100);
    assert.equal(api.saveState({ privateContent: i }), first);
  }
  assert.equal(writes.length, 0);
  tick(100);
  assert.equal(writes.length, 1);
  assert.equal(writes[0].privateContent, '9');
  const second = api.saveState({ privateContent: 10 });
  assert.notEqual(first, second);
  tick(1100);
  assert.equal(writes.length, 1);
  settle();
  await first;
  tick(1);
  assert.equal(writes.length, 2);
  assert.equal(writes[1].modelContent, '"orders"');
  settle();
  await second;
});

test('partial save queued during a write rebases on the confirmed version', async t => {
  const { api, settle, writes, tick } = mount(t);
  const a = api.saveState({ modelContent: 'east' });
  tick(250);
  const b = api.saveState({ privateContent: 'detail' });
  tick(250);
  assert.equal(writes.length, 1);
  settle();
  tick(1);
  assert.equal(writes[1].baseVersion, 1);
  assert.equal(writes[1].modelContent, '"east"');
  settle();
  await Promise.all([a, b]);
});

test('a conflict rechecks the merged payload and leaves the winning state intact', async t => {
  const { api, settle, tick, writes } = mount(t);
  const a = api.saveState({ modelContent: 1 });
  tick(250);
  const b = api.saveState({ privateContent: 'b'.repeat(9000) });
  settle({ type: 'state.rejected', reason: 'conflict', state: { version: 4, modelContent: 'a'.repeat(9000) } });
  tick(251);
  await assert.rejects(a, /conflict/);
  await assert.rejects(b, /16 KiB/);
  assert.equal(api.state.version, 4);
  assert.equal(writes.length, 1);
});

// Keep both production scripts in the loop. A mock content port alone
// cannot exercise the shell's independent write admission clock.
async function mountShell(t) {
  t.mock.timers.enable({ apis: ['setTimeout', 'Date'], now: 10_000 });
  const events = [];
  let receive, connect;
  const clock = { Date, TextEncoder, URL, setTimeout, clearTimeout };
  class Channel {
    port1 = { close() {}, postMessage: data => queueMicrotask(() => this.port2.onmessage({ data })) };
    port2 = { close() {}, postMessage: data => queueMicrotask(() => this.port1.onmessage({ data })) };
  }
  const content = {
    parent: {}, __lingxiVisualizationBoot: { generation: 7 },
    addEventListener(type, fn) { if (type === 'message') connect = fn; },
  };
  const frame = { style: {}, contentWindow: {
    postMessage(data, _, ports) { connect({ source: content.parent, data, ports }); },
  } };
  const bridge = {
    onHostMessage(fn) { receive = fn; },
    postMessage(raw) {
      const message = JSON.parse(raw);
      if (['state.save', 'suspended'].includes(message.type)) events.push(message);
    },
  };
  vm.runInNewContext(readFileSync(new URL('../assets/shell.js', import.meta.url), 'utf8'), {
    ...clock, MessageChannel: Channel,
    window: { location: { href: 'https://fixture.invalid/shell' }, lingxiVisualization: bridge },
    document: { getElementById: () => frame, body: { classList: { toggle() {} } } },
  });
  vm.runInNewContext(readFileSync(new URL('../assets/content-runtime.js', import.meta.url), 'utf8'), {
    ...clock, window: content, document: { documentElement: {}, addEventListener() {} },
    requestAnimationFrame: () => 1, ResizeObserver: class { observe() {} },
  });
  const send = (type, data) => receive({ generation: 7, type, ...data });
  send('mount', { docUrl: 'https://fixture.invalid/doc/test' });
  frame.onload();
  await nextTurn();
  return { api: content.lingxi, events, send, async tick(ms = 0) {
    await nextTurn();
    t.mock.timers.tick(ms);
    await nextTurn();
  } };
}

for (const gap of [25, 150, 175]) {
  test(`suspend respects the real shell interval after ${gap} ms`, async t => {
    const { api, events, send, tick } = await mountShell(t);
    const first = api.saveState({ privateContent: 'old' });
    await tick(250);
    send('state.saved', { requestId: 1, version: 1 });
    await first;
    await tick(gap);
    const last = api.saveState({ privateContent: 'new' });
    send('suspend');
    await tick();
    if (gap < 150) {
      await tick(149 - gap);
      assert.equal(events.length, 1);
      await tick(1);
    }
    assert.equal(events[1].privateContent, '"new"');
    assert.equal(events[1].baseVersion, 1);
    send('state.saved', { requestId: 2, version: 2 });
    await last;
    await tick(1600);
    assert.deepEqual(events.map(event => event.type), ['state.save', 'state.save', 'suspended']);
    assert.equal(events[2].saveFailed, false);
    assert.equal(api.state.privateContent, 'new');
  });
}

test('suspend waits for both writes even after the queued debounce has expired', async t => {
  const { api, events, send, tick } = await mountShell(t);
  const first = api.saveState({ modelContent: 'east' });
  await tick(250);
  const last = api.saveState({ privateContent: 'detail' });
  await tick(250);
  send('suspend');
  send('suspend');
  await tick();
  assert.equal(events.length, 1);
  send('state.saved', { requestId: 1, version: 1 });
  await first;
  await tick();
  assert.deepEqual(events.map(event => event.type), ['state.save', 'state.save']);
  assert.equal(events[1].modelContent, '"east"');
  send('state.rejected', { requestId: 2, reason: 'conflict', state: { version: 3, modelContent: 'winner' } });
  await assert.rejects(last, /conflict/);
  await tick(2000);
  assert.equal(events.length, 3);
  assert.equal(events[2].type, 'suspended');
  assert.equal(events[2].saveFailed, true);
  assert.equal(events[2].timedOut, false);
  assert.equal(api.state.modelContent, 'winner');
});

test('a stalled write rejects both batches on the shared suspend deadline and ignores late replies', async t => {
  const { api, events, send, tick } = await mountShell(t);
  const first = api.saveState({ modelContent: 'east' });
  await tick(250);
  const last = api.saveState({ privateContent: 'detail' });
  const rejected = Promise.all([first, last].map(job => assert.rejects(job, /suspend timeout/)));
  api.onSuspend(() => new Promise(() => {}));
  send('suspend');
  await tick(1399);
  assert.equal(events.length, 1);
  await tick(1);
  await rejected;
  assert.equal(events[1].saveFailed, true);
  assert.equal(events[1].timedOut, true);
  send('state.saved', { requestId: 1, version: 1 });
  await tick(2500);
  assert.deepEqual(events.map(event => event.type), ['state.save', 'suspended']);
  assert.equal(api.state.version, 0);
});
