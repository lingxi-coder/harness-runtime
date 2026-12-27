import test from 'node:test';
import assert from 'node:assert/strict';
import {randomUUID} from 'node:crypto';
import {readFileSync} from 'node:fs';
import {sdkFrames, compareSdk} from './agent-sdk-348.mjs';

const session_id = randomUUID();
const fixture = {tools: 'Agent,SendMessage'};
const lines = rows => rows.map(row => JSON.stringify(row) + '\n').join('');
function stream() {
  const task = {task_id: randomUUID(), run_id: '0mxpezvvc-50e19880'};
  const child = randomUUID();
  const outputFile = '/tmp/' + task.task_id;
  return [
    {type: 'system', subtype: 'init', agents: ['product-agent'], tools: ['Task', 'SendMessage'], messaging_socket_path: '/tmp/' + randomUUID()},
    {type: 'system', subtype: 'background_tasks_changed', tasks: [{...task, start_time: 101}]},
    {type: 'system', subtype: 'task_started', ...task, is_backgrounded: true, tool_use_id: 'tool1'},
    {type: 'user', message: {content: [{content: [{text: 'id ' + task.task_id}]}]}, tool_use_result: {agentId: task.task_id, outputFile}},
    {type: 'assistant', agent_id: task.task_id, parent_tool_use_id: 'tool1', uuid: child, message: {content: [{text: 'OK 😀'}]}},
    {type: 'system', subtype: 'task_updated', ...task, patch: {end_time: 102}},
    {type: 'system', subtype: 'task_notification', ...task, usage: {duration_ms: 1}, output_file: outputFile, report_message_uuids: [child]},
    {type: 'system', subtype: 'background_tasks_changed', tasks: []},
    {type: 'result', origin: {runId: task.run_id}, usage: {input_tokens: 2}},
  ].map(row => ({...row, uuid: row.uuid ?? randomUUID(), session_id}));
}
function compare(change) {
  const harness = stream();
  change(harness);
  const errors = new Set();
  compareSdk([stream(), stream(), harness].map(rows => ({frames: sdkFrames(lines(rows), fixture)})), 'unit', (name, _id, values, required = true) => {
    const matches = new Set(values).size === 1;
    if (required && !matches) errors.add(name);
    return matches;
  });
  return errors;
}
test('Agent SDK keeps generated links stable, checks raw spelling and ignores only host inventory in init', () => {
  assert.equal(compare(rows => { rows[0].agents = ['custom']; }).size, 0);
  assert.throws(() => sdkFrames(lines(stream()).replace('OK 😀', 'OK \\ud83d\\ude00'), fixture), /non-canonical/);
  assert.ok(compare(rows => { rows[0].tools.pop(); }).has('sdkInitExceptGeneratedAndHost'));
  assert.throws(() => compare(rows => { delete rows[0].messaging_socket_path; }), /inbox/);
});
test('Agent SDK catches missing or extra events, usage changes and a single content byte', () => {
  assert.ok(compare(rows => { rows.splice(7, 1); }).has('sdkEventOrder'));
  assert.ok(compare(rows => { rows.splice(5, 0, {...rows[5], uuid: randomUUID()}); }).has('sdkEventOrder'));
  assert.ok(compare(rows => { rows.at(-1).usage.input_tokens++; }).has('sdkNonInitFrameExceptGenerated'));
  assert.ok(compare(rows => { rows[4].message.content[0].text += '!'; }).has('sdkNonInitFrameExceptGenerated'));
});
test('Agent SDK rejects broken receipt, task, background snapshot and origin links before normalization', () => {
  assert.throws(() => compare(rows => { rows[6].report_message_uuids[0] = randomUUID(); }), /child report link/);
  assert.throws(() => compare(rows => { rows[5].task_id = randomUUID(); }), /task link/);
  assert.throws(() => compare(rows => { rows[1].tasks[0].run_id += 'a'; }), /run link/);
  assert.throws(() => compare(rows => { rows.at(-1).origin.runId += 'b'; }), /notification origin/);
});

const foregroundFixture = {tools: 'Agent', outcome: 'foreground'};
const captured = JSON.parse(readFileSync(new URL('../fixtures/foreground_358.jsonl', import.meta.url), 'utf8'));
function foreground({id = captured.toolUseResult.agentId, ms = 44, role = 'wire-child', send = false} = {}) {
  const result = {...captured.toolUseResult, agentId: id, agentType: role, totalDurationMs: ms, canContinueAgent: send};
  const message = structuredClone(captured.message);
  const block = message.content[0];
  const [item] = block.content;
  const parts = structuredClone(captured.toolResultParts);
  if (['Explore', 'Plan'].includes(role)) {
    item.text = item.text.split('\nagentId: ')[0];
    parts.splice(3);
  } else {
    const name = send ? `${id} (use SendMessage with to: '${id}', summary: '<5-10 word recap>' to continue this agent)` : id;
    item.text = item.text.replace(captured.toolUseResult.agentId, name).replace('duration_ms: 44', 'duration_ms: ' + ms);
    parts[4].length = item.text.length - item.text.indexOf('agentId: ');
  }
  const task = {task_id: id, run_id: '0mxpezvvc-50e19880', tool_use_id: block.tool_use_id};
  return [
    {type: 'system', subtype: 'init', tools: ['Agent']},
    {type: 'system', subtype: 'task_started', ...task, subagent_type: role, is_backgrounded: false},
    {type: 'system', subtype: 'task_notification', ...task, report_message_uuids: [randomUUID()], usage: {duration_ms: ms}},
    {type: 'user', message, tool_use_result: result, tool_result_meta: [
      {id: block.tool_use_id, parts, permission_decision: {decision: 'accept', source: 'config', reason_type: 'rule'}},
    ]},
  ].map(row => ({...row, uuid: randomUUID(), session_id}));
}
const frames358 = rows => sdkFrames(lines(rows), foregroundFixture, '2.1.358');

test('2.1.358 validates generated spans before masking one or two agent IDs and elapsed time', () => {
  for (const send of [false, true]) {
    const reference = frames358(foreground({send})).at(-1);
    const candidate = frames358(foreground({send, id: randomUUID(), ms: 1000})).at(-1);
    assert.notEqual(reference.raw, candidate.raw);
    assert.equal(reference.stable, candidate.stable);
    const normalized = JSON.parse(candidate.stable);
    const text = normalized.message.content[0].content[0].text;
    assert.equal(text.split('<agent>').length - 1, send ? 2 : 1);
    assert.equal(normalized.tool_result_meta[0].parts.reduce((n, p) => n + p.length, 0), text.length);
  }
});

test('2.1.358 requires ordered, correctly linked UTF-16 attribution even for one-shot roles', () => {
  for (const role of ['wire-child', 'Explore', 'Plan']) {
    const rows = foreground({role});
    const meta = rows.at(-1).tool_result_meta[0];
    assert.equal(meta.parts.length, role === 'wire-child' ? 5 : 3);
    assert.doesNotThrow(() => frames358(rows));
    meta.parts[1].length++;
    meta.parts[2].length--;
    assert.throws(() => frames358(rows), /UTF-16 parts/);
    delete meta.parts;
    assert.throws(() => frames358(rows), /metadata order/);
    assert.doesNotThrow(() => sdkFrames(lines(rows), foregroundFixture, '2.1.348'));
  }
  const rows = foreground();
  rows.at(-1).tool_result_meta[0].id = 'another-call';
  assert.throws(() => frames358(rows), /metadata link/);
  assert.throws(() => frames358(rows.slice(0, -1)), /missing foreground result/);
});

test('2.1.358 rejects a bad trailer width, generated value or report before substitution', () => {
  const rows = foreground({send: true});
  const row = rows.at(-1);
  row.tool_result_meta[0].parts[4].length++;
  assert.throws(() => frames358(rows), /UTF-16 parts/);
  row.tool_result_meta[0].parts[4].length--;
  const item = row.message.content[0].content[0];
  const original = item.text;
  for (const [from, to] of [['duration_ms: 44', 'duration_ms: 41'], ["to: 'a", "to: 'b"], ['Report', 'report']]) {
    item.text = original.replace(from, to);
    assert.throws(() => frames358(rows), /report or trailer/);
  }
});
