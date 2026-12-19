import test from 'node:test';
import assert from 'node:assert/strict';
import {randomUUID} from 'node:crypto';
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
