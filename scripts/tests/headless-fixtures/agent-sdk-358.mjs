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

// Check only the two scheduling properties of the Agent schema. Keep the
// original JSON bytes, including description spelling and property order.
export function agentScheduling358(bytes, fixture, localOnly = false) {
  const body = new TextDecoder('utf-8', {fatal: true}).decode(bytes);
  const tools = JSON.parse(body).tools.filter(t => t.name === 'Agent');
  assert.equal(tools.length, 1, 'Agent schema');
  const fields = tools[0].input_schema.properties;
  const disabled = fixture.env.CLAUDE_CODE_DISABLE_BACKGROUND_TASKS === '1';
  assert.equal(Object.hasOwn(fields, 'run_in_background'), !disabled, 'background schema gate');
  assert.deepEqual(fields.isolation.enum, localOnly ? ['worktree'] : ['worktree', 'remote']);
  if (localOnly) assert.equal(fields.isolation.description,
    'Isolation mode. "worktree" creates a temporary git worktree so the agent works on an isolated copy of the repo.');
  const parts = Object.keys(fields).filter(k => k === 'isolation' || k === 'run_in_background')
    .map(k => JSON.stringify(k) + ':' + JSON.stringify(fields[k]));
  for (const part of parts) assert.ok(body.includes(part), 'non-canonical Agent schema field');
  return parts.join(',');
}

// Match the reference after removing precisely the unavailable cloud option.
// Raw scheduling equality is counted separately and never inferred from this.
export function localScheduling358(raw) {
  const fields = JSON.parse('{' + raw + '}');
  const isolation = fields.isolation;
  const cloud = ' "remote" launches the agent in a remote cloud environment (always runs in background; availability is gated).';
  assert.deepEqual(isolation.enum, ['worktree', 'remote']);
  assert.ok(isolation.description.endsWith(cloud), 'native cloud description changed');
  isolation.description = isolation.description.slice(0, -cloud.length);
  isolation.enum.pop();
  return JSON.stringify(fields).slice(1, -1);
}

export function checkCloudOff358(stdout, bodies, fixture, child, stderr) {
  assert.equal(child.length, 0, 'unexpected child transcript');
  if (fixture.rejectAtStartup) {
    assert.equal(bodies.length, 0, 'main role reached the model');
    assert.equal(stdout.length, 0, 'main role started an SDK session');
    const error = 'lingxi-cli: orchestrator construction failed: Cloud Agent execution is unavailable in LingXi. ' +
      'Omit isolation for a local agent or use "worktree".\n';
    assert.ok(stderr.equals(Buffer.from(error)) || stderr.subarray(-error.length - 1).equals(Buffer.from('\n' + error)),
      'missing exact cloud role startup refusal');
    return;
  }
  assert.equal(bodies.length, 2, 'unexpected child model request');
  for (const body of bodies) agentScheduling358(body, fixture, true);
  const rows = sdkFrames(new TextDecoder('utf-8', {fatal: true}).decode(stdout), fixture)
    .map(frame => JSON.parse(frame.raw));
  assert.ok(!rows.some(r => r.subtype?.startsWith('task_') || r.parent_tool_use_id ||
    r.subtype === 'background_tasks_changed'), 'unexpected Agent lifecycle');
  const first = rows.find(r => r.subtype === 'init');
  assert.equal(first.session_id, sessionIdFor(fixture.id));
  assert.ok(Array.isArray(first.agents) && !first.agents.includes('offline-cloud-role'), 'hidden role exposed');
  if (fixture.id.endsWith('-alias')) assert.ok(first.agents.includes('offline_cloud_role'), 'missing local alias');
  const calls = rows.filter(r => r.type === 'assistant').flatMap(r => r.message.content)
    .filter(b => b.type === 'tool_use');
  assert.equal(calls.length, 1);
  assert.equal(calls[0].name, 'Agent');
  assert.equal(JSON.stringify(calls[0].input), JSON.stringify(fixture.responses[0].tool.input));
  const results = rows.filter(r => r.type === 'user').flatMap(r => r.message.content)
    .filter(b => b.type === 'tool_result');
  assert.equal(results.length, 1);
  assert.equal(results[0].tool_use_id, calls[0].id);
  assert.equal(results[0].is_error, true, 'cloud request was accepted');
  assert.match(JSON.stringify(results[0].content), /isolation|cloud agent|offline-cloud-role/i);
  const resultsForModel = JSON.parse(bodies[1]).messages.at(-1).content.filter(b => b.type === 'tool_result');
  assert.equal(resultsForModel.length, 1, 'expected one model refusal');
  const [receipt] = resultsForModel;
  assert.ok(bodies[1].includes(JSON.stringify(receipt)), 'noncanonical refusal bytes');
  assert.equal(receipt.tool_use_id, calls[0].id);
  assert.equal(receipt.is_error, true);
  assert.deepEqual(receipt.content, results[0].content, 'provider must receive the rejection');
  assert.equal(rows.at(-1).result, 'PARENT_DONE');
}

// The SDK must point to real durable rows. Native JSONL stores their
// identity on the envelope, LingXi stores it on the message in the owning
// session directory. Never derive an expected UUID from stdout.
export function childRows358(bytes, path, fixture, native) {
  const [sessionId, folder, file] = path.split('/').slice(-3);
  assert.equal(sessionId, sessionIdFor(fixture.id), 'child session directory');
  assert.equal(folder, 'subagents');
  assert.notEqual(fixture.outcome, 'error', 'unexpected transcript on denial');
  const text = new TextDecoder('utf-8', {fatal: true}).decode(bytes);
  const child = [];
  for (const row of text.trimEnd().split('\n').map(JSON.parse)) {
    const type = native ? row.type : row.message?.role;
    if (type !== 'user' && type !== 'assistant') continue;
    const agentId = native ? row.agentId : row.agent_id;
    assert.equal(file, 'agent-' + (native ? '' : 'agent:') + agentId + '.jsonl', 'child agent file');
    const expected = type === 'user' ? fixture.responses[0].tool.input.prompt : fixture.responses[1].text;
    const content = row.message.content;
    if (typeof content === 'string') assert.equal(content, expected, 'durable child text');
    else assert.deepEqual(content, [{type: 'text', text: expected}], 'durable child content');
    child.push(native ? row : {sessionId, agentId, type, uuid: row.message.id});
  }
  return child;
}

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

export function frames358(bytes, fixture, childRows, hookFrames = []) {
  const text = new TextDecoder('utf-8', {fatal: true, ignoreBOM: true}).decode(bytes);
  const stream = sdkFrames(text, fixture);
  // Check the SDK lifecycle separately, then compare the full interleaving.
  // Only substitute a hook frame after matching its validated original bytes.
  let hookIndex = 0;
  const frames = stream.filter(frame => {
    if (!frame.kind.startsWith('system/hook_')) return true;
    const hook = hookFrames[hookIndex++];
    assert.equal(hook?.raw, frame.raw + '\n', 'unverified SDK hook');
    frame.kind = hook.kind;
    frame.stable = frame.contract = hook.stable.slice(0, -1);
    return false;
  });
  assert.equal(hookIndex, hookFrames.length, 'missing SDK hook');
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
    return stream;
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
  return stream;
}
