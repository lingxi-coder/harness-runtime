import assert from 'node:assert/strict';
import test from 'node:test';
import {sessionIdFor} from './capture.mjs';
import {suite358} from './agent-358.mjs';
import {hookPaths358, hookHost358} from './hook-paths-358.mjs';
import {hookPathFrames358} from './hook-sdk-358.mjs';
import {compareCloud358} from '../cloud_358_compare.mjs';

const lines = rows => Buffer.from(rows.map(row => JSON.stringify(row) + '\n').join(''));

// Small synthetic envelopes exercise rejection of corrupt captures without
// embedding any account data, request bodies or machine-specific commands.
function sample(path, change = () => {}) {
  const fixture = [...hookPaths358, ...hookHost358].find(f => f.path === path);
  const session_id = sessionIdFor(fixture.id);
  const transcript = '/state/' + session_id + '.jsonl';
  const prompt_id = sessionIdFor('prompt');
  const timeout = path === 'timeout', tool = fixture.responses[0].tool;
  const name = fixture.event + (tool ? ':Bash' : '');
  const common = {type: 'system', hook_id: sessionIdFor('hook'), hook_name: name, hook_event: fixture.event};
  const input = {session_id, transcript_path: transcript, prompt_id, hook_event_name: fixture.event,
    ...tool ? {tool_name: tool.name, tool_input: tool.input, tool_use_id: 'tool_headless_1'} : {prompt: fixture.turns[0]}};
  const record = {event: fixture.event, stdin: lines([input]).toString('base64'), stdout: tool ? '{"continue":true}\n' : ''};
  const stderr = path === 'failure' ? 'Hook failed Ω 🌿\nsecond line\n' : '';
  const pair = [
    {...common, subtype: 'hook_started', written_at: '2026-01-01T00:00:00Z'},
    {...common, subtype: 'hook_response', written_at: '2026-01-01T00:00:01Z',
      output: stderr || record.stdout, stdout: record.stdout, stderr,
      exit_code: tool ? 0 : 1, outcome: timeout ? 'cancelled' : tool ? 'success' : 'error'},
  ];
  const init = {type: 'system', subtype: 'init', tools: ['Bash'], claude_code_version: '2.1.358'};
  const assistant = {type: 'assistant'};
  const done = {type: 'result', subtype: 'success', result: 'DONE_358', permission_denials: []};
  const rows = [init, assistant, done], saved = [], bodies = [Buffer.from('{}')], stdin = [];
  if (tool) {
    const id = input.tool_use_id;
    const deny = fixture.approval === 'deny';
    const content = deny ? 'The local fixture denied this tool.' : 'HOOK_TOOL_OK';
    const block = {type: 'tool_result', tool_use_id: id, content, is_error: deny};
    const decision = {decision: deny ? 'reject' : 'accept', source: deny ? 'user_reject' : 'user_temporary'};
    const echo = {type: 'user', message: {content: [block]},
      tool_use_result: deny ? 'Error: ' + content : {stdout: content}, tool_result_meta: [{id, permission_decision: decision}]};
    rows.splice(1, 0, {type: 'assistant', message: {content: [{...tool, id, type: 'tool_use'}]}}, ...pair, echo);
    if (deny) done.permission_denials.push({tool_name: tool.name, tool_use_id: id, tool_input: tool.input});
    saved.push({type: 'user', uuid: sessionIdFor('4'), sourceToolAssistantUUID: sessionIdFor('1'),
      promptId: prompt_id, message: echo.message, permissionDecision: decision, toolUseResult: echo.tool_use_result});
    bodies.push(lines([{messages: [{role: 'user', content: [{...block, cache_control: {type: 'ephemeral'}}]}]}]));
    const request_id = sessionIdFor('control');
    stdin.push({type: 'user'}, {type: 'control_response', response: {subtype: 'success', request_id, response:
      deny ? {behavior: 'deny', message: content} : {behavior: 'allow', updatedInput: tool.input}}});
    rows.forEach((r, i) => Object.assign(r, {uuid: sessionIdFor(String(i)), session_id}));
    rows.splice(4, 0, {type: 'control_request', request_id, request: {subtype: 'can_use_tool',
      tool_name: tool.name, tool_use_id: id, input: tool.input}});
  } else {
    rows.unshift(...pair);
    rows.forEach((r, i) => Object.assign(r, {uuid: sessionIdFor(String(i)), session_id}));
  }
  change({rows, record, saved, bodies, stdin});
  const stdout = lines(rows);
  const run = hookPathFrames358({stdout, stdin: lines(stdin), records: lines([record]), bodies, fixture,
    transcript, saved: lines(saved), dir: '/state'});
  assert.deepEqual(Buffer.from(run.frames.map(f => f.raw + '\n').join('')), stdout);
  return run;
}

test('358 keeps failure stderr, timeout deadline and cancellation distinct', () => {
  assert.equal(sample('failure').frames.length, 5);
  assert.equal(sample('timeout').sdk.length, 2);
  assert.throws(() => sample('failure', ({rows}) => { rows[1].output = ''; }));
  assert.throws(() => sample('timeout', ({rows}) => { rows[1].outcome = 'timeout'; }));
  assert.throws(() => sample('timeout', ({rows}) => { rows[1].written_at = rows[0].written_at; }), /deadline/);
  assert.throws(() => sample('timeout', ({rows}) => { rows[1].hook_id = sessionIdFor('other'); }), /ownership/);
  assert.throws(() => sample('timeout', ({record}) => {
    record.stdin = Buffer.from(record.stdin, 'base64').subarray(0, -1).toString('base64');
  }), /stdin bytes/);
});

test('358 rejects crossed stdio decisions and tampered durable or provider receipts', () => {
  assert.equal(sample('host-allow').frames.length, 8);
  assert.equal(sample('host-deny').frames[4].kind, 'control_request/can_use_tool');
  assert.throws(() => sample('host-allow', ({stdin}) => { stdin[1].response.request_id = 'foreign'; }), /ownership/);
  assert.throws(() => sample('host-deny', ({saved}) => { saved[0].uuid = 'foreign'; }), /receipt id/);
  const reordered = sample('host-allow', ({saved}) => {
    const {permissionDecision, ...other} = saved[0];
    saved[0] = {...other, permissionDecision};
  });
  assert.notEqual(reordered.receipt, sample('host-allow').receipt);
  assert.throws(() => sample('host-allow', ({bodies}) => {
    bodies[1] = Buffer.from(bodies[1].toString().replace('HOOK_TOOL_OK', 'other'));
  }), /provider tool receipt/);
  assert.throws(() => suite358(['--hook-paths', '--hook-host'], 'compare'));
  const paths = suite358(['--hook-paths'], 'compare').scenarios;
  assert.deepEqual(paths.filter(f => f.path === 'tool-failure').map(f => [f.rule, f.flags]),
    [[undefined, []], ['Bash(false)', []], ['Bash', []]]);
  assert.throws(() => suite358(['--hook-paths', '--hook-grant'], 'compare'));
  assert.deepEqual(suite358(['--hook-grant'], 'compare').scenarios.map(f => f.flags), [['--allowedTools=Bash']]);
});

function cloud() {
  const launch = id => Buffer.from('Created cloud session: session_' + id + ' nothing from this folder is copied into it.');
  const replay = Buffer.from('session_B ⏺Agent(bounded wait 358) ⎿ Backgrounded agent ⏺Stop Task ⎿ bounded wait 358·stopped ⏺Agent"bounded wait 358"was stopped by Claude ⏺STOP_CONFIRMED_358 ∷Session resumed');
  const link = {session_id: 'id', task_id: 'task', tool_use_id: 'tool', run_id: 'run'};
  return {launch: launch('A'), stopLaunch: launch('B'), history: Buffer.from('session_A ⏺CLOUD_OK_358 ∷Session resumed'),
    first: replay, second: Buffer.concat([replay, Buffer.from('different screen')]),
    attach: Buffer.from('Attaching to an existing cloud session is not enabled'),
    sdk: lines([{type: 'assistant', message: {content: [{type: 'tool_use', name: 'Agent', id: 'tool',
      input: {isolation: 'remote', run_in_background: true}}]}},
      {...link, subtype: 'task_started', task_type: 'local_agent'},
      {...link, subtype: 'task_notification', status: 'completed', summary: 'RC_OK_358'}])};
}

test('358 requires stop evidence and two matching history spans from the same cloud task', () => {
  const data = cloud();
  assert.equal(compareCloud358(data).authenticatedAgentLocation, 'local_agent');
  assert.throws(() => compareCloud358({...data, sdk: Buffer.from('sensitive')}),
    {message: 'malformed private SDK recording'});
  assert.throws(() => compareCloud358({...data, sdk: Buffer.from(data.sdk.toString().replace('true', 'false'))}), /background/);
  assert.throws(() => compareCloud358({...data, second: data.first}), /duplicate/);
  assert.throws(() => compareCloud358({...data, second: Buffer.from(data.second.toString().replace('session_B', 'session_A'))}), /different cloud/);
  assert.throws(() => compareCloud358({...data, second: Buffer.from(data.second.toString().replace('stopped', 'running'))}), /changed/);
  assert.throws(() => compareCloud358({...data, history: Buffer.from('session_A CLOUD_OK_358 ⏺retry ∷Session resumed')}), /assistant receipt/);
});
