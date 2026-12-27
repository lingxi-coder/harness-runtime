import assert from 'node:assert/strict';
import {sdkFrames} from './agent-sdk-348.mjs';
import {sessionIdFor} from './capture.mjs';

// The anonymous, non-Git remote launches exercise the fallback. A
// successful cloud launch would need its own protocol and authenticated probe.
const init = 'system/init', call = 'assistant/parent', result = 'user/parent', done = 'result/success';
const start = 'system/task_started', update = 'system/task_updated', receipt = 'system/task_notification';
const snapshot = 'system/background_tasks_changed';
const order = {
  foreground: [init, call, start, 'user/child', update, receipt, result, call, done],
  background: [init, call, snapshot, start, result, call, 'assistant/child',
    update, receipt, snapshot, init, call, done, done],
  error: [init, call, result, call, done],
};

function checkParts(row) {
  const data = row.tool_use_result;
  const text = row.message.content[0].content[0].text;
  const parts = row.tool_result_meta[0].parts;
  const report = data.content[0].text.replace(/\r\n/g, '\n').replaceAll('\n', '\n  ');
  const suffix = 'agentId: ' + data.agentId + '\n<usage>subagent_tokens: ' + data.totalTokens +
    '\ntool_uses: ' + data.totalToolUseCount + '\nduration_ms: ' + data.totalDurationMs + '</usage>';
  const body = '  ' + report;
  assert.ok(text.endsWith('\n' + body + '\n' + suffix), 'hand-back report and trailer');
  assert.deepEqual(parts, [
    {kind: 'note', length: 0},
    {kind: 'wording', length: text.length - body.length - 1 - suffix.length},
    {kind: 'report', length: body.length},
    {kind: 'other', length: 1},
    {kind: 'wording', length: suffix.length},
  ], 'hand-back UTF-16 spans');
}

// After validating every span, recalculate only the final wording length
// against the same generated ID and duration placeholders as the text.
function stableParts(line) {
  const row = JSON.parse(line);
  const text = row.message.content[0].content[0].text;
  row.tool_result_meta[0].parts[4].length = text.length - text.lastIndexOf('\nagentId: ') - 1;
  return JSON.stringify(row);
}

export function frames358(bytes, fixture, childRows) {
  const text = new TextDecoder('utf-8', {fatal: true, ignoreBOM: true}).decode(bytes);
  const frames = sdkFrames(text, fixture);
  const kinds = frames.map(f => f.kind);
  assert.deepEqual(kinds, order[fixture.outcome], 'SDK frame order');
  const rows = frames.map(f => JSON.parse(f.raw));
  const at = kind => rows[kinds.indexOf(kind)];
  const sid = sessionIdFor(fixture.id);
  assert.equal(rows[0].session_id, sid, 'requested session');
  for (const row of rows.filter(r => r.subtype === 'init')) {
    assert.equal(row.claude_code_version, '2.1.358');
    assert.deepEqual(row.tools, ['Task']);
  }
  const input = fixture.responses[0].tool.input;
  const block = at(call).message.content[0];
  assert.equal(block.type, 'tool_use');
  assert.equal(block.name, fixture.responses[0].tool.name);
  assert.equal(block.id, 'tool_headless_1');
  assert.equal(JSON.stringify(block.input), JSON.stringify(input), 'Agent input bytes');
  const echo = at(result);
  assert.equal(echo.message.content[0].tool_use_id, block.id, 'result tool link');
  assert.equal(echo.tool_result_meta[0].id, block.id, 'permission tool link');
  if (fixture.outcome === 'error') {
    assert.equal(echo.message.content[0].is_error, true);
    assert.equal(childRows.length, 0, 'denied role started a child');
    return frames;
  }
  const background = fixture.outcome === 'background';
  const task = at(start), completed = at(receipt);
  assert.equal(task.task_type, 'local_agent', 'unexpected execution location');
  assert.equal(task.is_backgrounded, background);
  assert.equal(task.tool_use_id, block.id);
  assert.equal(task.prompt, input.prompt);
  assert.equal(task.description, input.description);
  assert.equal(at(update).patch.status, 'completed');
  assert.equal(completed.tool_use_id, block.id);
  assert.equal(completed.status, 'completed');
  assert.equal(completed.summary, fixture.responses[1].text);
  assert.equal(echo.tool_use_result.status, background ? 'async_launched' : 'completed');
  assert.deepEqual(childRows.map(r => r.type), ['user', 'assistant'], 'child transcript');
  const [assignment, report] = childRows;
  for (const row of childRows) {
    assert.equal(row.sessionId, sid, 'foreign child session');
    assert.equal(row.agentId, task.task_id, 'foreign child agent');
  }
  assert.notEqual(assignment.uuid, report.uuid);
  assert.deepEqual(completed.report_message_uuids, [report.uuid], 'durable child report UUID');
  const event = at(background ? 'assistant/child' : 'user/child');
  assert.equal(event.uuid, background ? report.uuid : assignment.uuid, 'durable child row UUID');
  assert.equal(event.message.content[0].text, background ? completed.summary : input.prompt);
  if (background) {
    const [opened, closed] = rows.filter(r => r.subtype === 'background_tasks_changed');
    assert.equal(opened.tasks.length, 1);
    assert.equal(opened.tasks[0].task_type, task.task_type);
    assert.deepEqual(closed.tasks, []);
    assert.deepEqual(rows.at(-1).origin, {kind: 'task-notification', producer: 'session-task', runId: task.run_id});
  } else {
    checkParts(echo);
    const frame = frames[kinds.indexOf(result)];
    for (const field of ['stable', 'contract']) frame[field] = stableParts(frame[field]);
  }
  return frames;
}
