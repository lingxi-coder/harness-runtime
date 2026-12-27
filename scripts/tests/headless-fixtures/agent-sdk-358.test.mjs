import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
import test from 'node:test';
import {agent358Probes} from './agent-358.mjs';
import {frames358} from './agent-sdk-358.mjs';
import {hookFrames358} from './hooks-358.mjs';

const read = name => readFileSync(new URL('../fixtures/agent_sdk_358/' + name, import.meta.url));
const lines = rows => Buffer.from(rows.map(r => JSON.stringify(r) + '\n').join(''));
const parse = bytes => bytes.toString().trimEnd().split('\n').map(JSON.parse);
const probe = name => agent358Probes.find(p => p.id === 'agent-358-remote-' + name);
const children = JSON.parse(read('children.json'));

function verify(name, change) {
  const source = read('remote-' + name + '.jsonl');
  const rows = parse(source);
  const child = structuredClone(children[name] ?? []);
  if (change) change(rows, child);
  return frames358(change ? lines(rows) : source, probe(name), child);
}

test('358 remote fallback and denied role preserve every SDK frame', () => {
  for (const [name, count] of [['foreground', 9], ['background', 14], ['role-denied', 5]]) {
    const frames = verify(name);
    assert.equal(frames.length, count);
    assert.deepEqual(Buffer.from(frames.map(f => f.raw + '\n').join('')), read('remote-' + name + '.jsonl'));
  }
});

test('358 rejects cross-run reports, false cloud attribution and denied child execution', () => {
  assert.throws(() => verify('foreground', (_, child) => { child[1].uuid = child[0].uuid; }));
  assert.throws(() => verify('foreground', rows => {
    rows.find(r => r.subtype === 'task_notification').report_message_uuids[0] = rows[1].uuid;
  }), /durable child report/);
  assert.throws(() => verify('background', rows => { rows[3].task_type = 'remote_agent'; }), /execution location/);
  assert.throws(() => verify('background', rows => { rows[1].message.content[0].input.isolation = 'worktree'; }), /input bytes/);
  assert.throws(() => verify('role-denied', (_, child) => { child.push(children.foreground[0]); }), /denied role/);
});

test('358 validates the dynamic trailer span before adjusting generated IDs and timings', () => {
  const a = verify('foreground');
  const b = verify('foreground', rows => {
    const row = rows.find(r => r.tool_use_result);
    const block = row.message.content[0].content[0];
    const duration = row.tool_use_result.totalDurationMs;
    const longer = duration * 10;
    block.text = block.text.replace('duration_ms: ' + duration, 'duration_ms: ' + longer);
    row.tool_use_result.totalDurationMs = longer;
    row.tool_result_meta[0].parts.at(-1).length++;
  });
  assert.deepEqual(a.map(f => f.contract), b.map(f => f.contract));
  assert.notEqual(a[6].raw, b[6].raw);
  assert.throws(() => verify('foreground', rows => { rows[6].tool_result_meta[0].parts[2].length--; }), /UTF-16/);
});

test('358 rejects malformed UTF-8, noncanonical escaping and truncated NDJSON', () => {
  const bytes = read('remote-background.jsonl');
  const check = data => frames358(data, probe('background'), children.background);
  assert.throws(() => check(Buffer.concat([Buffer.of(0xff), bytes])), /utf-8/i);
  assert.throws(() => check(Buffer.from(bytes.toString().replace('Ω', '\\u03a9'))), /canonical/);
  assert.throws(() => check(bytes.subarray(0, -1)), /newline/);
});

function hooks(change) {
  const rows = parse(read('hook-events.jsonl'));
  const records = read('hook-inputs.jsonl').toString().trimEnd().split('\n').map(raw => {
    const event = JSON.parse(raw).hook_event_name;
    const response = rows.find(r => r.hook_event === event && r.subtype === 'hook_response');
    return {stdin: Buffer.from(raw + '\n').toString('base64'), event, stdout: response?.stdout ?? '{"continue":true}\n'};
  });
  if (change) change(records, rows);
  // The request container is synthetic. Live verification reads the raw HTTP body.
  const request = Buffer.from(JSON.stringify({text: 'UserPromptSubmit hook additional context: Hook Ω 🌿\nsecond line'}));
  return hookFrames358(lines(records), lines(rows), request, probe('foreground'));
}

test('358 checks eight command inputs and seven emitted hook pairs', () => {
  const {command, sdk} = hooks();
  assert.equal(command.length, 8);
  assert.equal(sdk.length, 14);
  assert.deepEqual(Buffer.from(command.map(c => c.raw).join('')), read('hook-inputs.jsonl'));
  assert.throws(() => hooks((_, rows) => { rows[1].hook_id = rows[2].hook_id; }), /ownership/);
  assert.throws(() => hooks(records => {
    records[0].stdin = Buffer.from(records[0].stdin, 'base64').subarray(0, -1).toString('base64');
  }), /stdin spelling/);
  assert.throws(() => hooks(records => { records.reverse(); }), /command hook order/);
});
