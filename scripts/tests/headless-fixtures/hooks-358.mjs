import assert from 'node:assert/strict';
import {isAbsolute} from 'node:path';
import {sessionIdFor} from './capture.mjs';

const order = ['SessionStart', 'UserPromptSubmit', 'PreToolUse', 'SubagentStart',
  'SubagentStop', 'PostToolUse', 'Stop', 'SessionEnd'];
const uuid = /^[a-f0-9]{8}-(?:[a-f0-9]{4}-){3}[a-f0-9]{12}$/;
const decode = bytes => new TextDecoder('utf-8', {fatal: true, ignoreBOM: true}).decode(bytes);
const line = object => JSON.stringify(object) + '\n';

// Compare original command stdin separately from the CLI's hook event stream.
// Each invocation of this scenario has one command per lifecycle phase.
export function hookFrames358(records, stdout, requests, fixture) {
  const raw = decode(stdout);
  const frames = raw.trimEnd().split('\n').map(JSON.parse);
  assert.equal(frames.map(line).join(''), raw, 'non-canonical stream');
  const sid = sessionIdFor(fixture.id);
  const launch = frames.find(f => f.subtype === 'task_started');
  const runs = decode(records).trimEnd().split('\n').map(JSON.parse);
  assert.deepEqual(runs.map(r => r.event), order, 'command hook order');
  const inputs = runs.map(({event, stdin}) => {
    const original = decode(Buffer.from(stdin, 'base64'));
    const row = JSON.parse(original);
    assert.equal(line(row), original, 'hook stdin spelling ' + event);
    assert.equal(row.hook_event_name, event);
    assert.equal(row.session_id, sid);
    return row;
  });
  const prompt = inputs[1].prompt_id;
  assert.match(prompt, uuid);
  const parent = inputs[0].transcript_path;
  assert.ok(isAbsolute(parent) && parent.endsWith('/' + sid + '.jsonl'), 'parent transcript');
  assert.equal(new Set(frames.map(f => f.uuid)).size, frames.length, 'duplicate frame UUID');
  const starts = new Map();
  const hooks = frames.filter(f => f.hook_event);
  assert.deepEqual(hooks.map(f => f.hook_event), order.slice(0, -1).flatMap(e => [e, e]), 'hook pair order');
  const sdk = hooks.map((frame, index) => {
    const run = runs[Math.floor(index / 2)];
    assert.equal(frame.session_id, sid);
    assert.match(frame.uuid, uuid);
    assert.match(frame.hook_id, uuid);
    assert.ok(Number.isFinite(Date.parse(frame.written_at)), 'hook timestamp');
    if (index % 2 === 0) {
      assert.equal(frame.subtype, 'hook_started');
      assert.ok(!starts.has(frame.hook_id), 'reused hook ID');
      starts.set(frame.hook_id, frame.hook_event);
    } else {
      assert.equal(frame.subtype, 'hook_response');
      assert.equal(starts.get(frame.hook_id), run.event, 'hook response ownership');
      assert.equal(frame.stdout, run.stdout, 'captured command stdout');
      assert.equal(frame.output, run.stdout);
      assert.equal(frame.outcome, 'success');
    }
    return {kind: run.event + '/' + frame.subtype, raw: line(frame),
      stable: line({...frame, hook_id: '<hook>', uuid: '<uuid>', written_at: '<time>'})};
  });
  const command = inputs.map((row, i) => {
    const original = line(row);
    assert.equal(row.transcript_path, parent, order[i] + ' parent path');
    row.transcript_path = '<transcript>';
    if (i) {
      assert.equal(row.prompt_id, prompt, order[i] + ' prompt ID');
      row.prompt_id = '<prompt>';
    }
    if (row.agent_id !== undefined) {
      assert.equal(row.agent_id, launch.task_id, 'child identity');
      row.agent_id = '<agent>';
    }
    if (row.agent_transcript_path !== undefined) {
      assert.ok(isAbsolute(row.agent_transcript_path) && row.agent_transcript_path.includes(launch.task_id), 'child transcript');
      row.agent_transcript_path = '<child>';
    }
    if (row.tool_input !== undefined) {
      assert.equal(JSON.stringify(row.tool_input), JSON.stringify(fixture.responses[0].tool.input));
      assert.equal(row.tool_use_id, launch.tool_use_id);
    }
    if (row.tool_response !== undefined) {
      const data = row.tool_response;
      assert.equal(data.agentId, launch.task_id);
      data.agentId = '<agent>';
      for (const [object, field] of [[row, 'duration_ms'], [data, 'totalDurationMs']]) {
        assert.ok(Number.isSafeInteger(object[field]) && object[field] >= 0, field);
        object[field] = '<elapsed>';
      }
    }
    return {kind: order[i], raw: original, stable: line(row)};
  });
  const context = JSON.parse(runs[1].stdout).hookSpecificOutput.additionalContext;
  const prefix = 'UserPromptSubmit hook additional context: ' + context;
  const needle = JSON.stringify(prefix).slice(1, -1);
  assert.equal(requests.length, 3, 'parent, child and parent continuation');
  for (const [i, request] of requests.entries()) {
    const body = decode(request);
    assert.equal(body.split(needle).length - 1, i === 1 ? 0 : 1, 'additional context count, request ' + i);
    const parsed = JSON.parse(body);
    assert.equal(JSON.stringify(parsed).split(JSON.stringify(context).slice(1, -1)).length - 1,
      i === 1 ? 0 : 1, 'unscoped context, request ' + i);
    const blocks = parsed.messages.flatMap(({content, role}) => {
      const texts = typeof content === 'string' ? [content] : content.filter(b => b.type === 'text').map(b => b.text);
      return texts.filter(text => text?.split('\n\n').includes(prefix)).map(() => role);
    });
    assert.deepEqual(blocks, i === 1 ? [] : ['system'], 'additional context owner, request ' + i);
  }
  return {command, sdk};
}
