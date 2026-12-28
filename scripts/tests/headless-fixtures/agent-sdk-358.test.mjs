import assert from 'node:assert/strict';
import {product} from './agent-host-358.mjs';
import {readFileSync} from 'node:fs';
import test from 'node:test';
import {agent358Probes, suite358} from './agent-358-scenarios.mjs';
import {agentScheduling358, checkCloudOff358, localScheduling358, childRows358, frames358} from './agent-sdk-358.mjs';
import {hookFrames358} from './hooks-358.mjs';
import {sessionIdFor} from './capture.mjs';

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

test('358 reads the candidate message UUID from the owning child transcript and checks its content', () => {
  const fixture = probe('foreground');
  const [assignment, report] = children.foreground;
  const path = 'projects/work/' + assignment.sessionId + '/subagents/agent-agent:' + report.agentId + '.jsonl';
  const durable = [assignment, report].map(({type, uuid, agentId}, i) => ({
    agent_id: agentId, message: {role: type, id: uuid, content: [
      {type: 'text', text: i ? fixture.responses[1].text : fixture.responses[0].tool.input.prompt},
    ]},
  }));
  const child = (file = path) => childRows358(lines(durable), file, fixture, false);
  assert.deepEqual(child(), children.foreground);
  assert.throws(() => child(path.replace(assignment.sessionId, 'other')), /directory/);
  assert.throws(() => child(path.replace(report.agentId, 'other')), /agent file/);
  durable[1].message.id = 'wrong';
  assert.throws(() => frames358(read('remote-foreground.jsonl'), fixture, child()), /durable child report/);
  durable[1].message.content[0].text = 'wrong';
  assert.throws(() => child(), /durable child content/);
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
  // Synthetic request containers. Live verification reads all three HTTP bodies.
  const parent = {messages: [{role: 'system', content: [{type: 'text',
    text: 'UserPromptSubmit hook additional context: Hook Ω 🌿\nsecond line'}]}]};
  const requests = [parent, {messages: []}, {messages: [{role: 'system', content: parent.messages[0].content[0].text}]}];
  if (change) change(records, rows, requests);
  const stdout = lines(rows);
  const run = hookFrames358(lines(records), stdout, requests.map(r => Buffer.from(JSON.stringify(r))), probe('foreground'));
  return {...run, frames: frames358(stdout, probe('foreground'), children.hooks, run.sdk)};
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

test('358 preserves hook placement around the assignment and scopes context to the parent', () => {
  const {frames} = hooks();
  assert.equal(frames.length, 23);
  assert.deepEqual(Buffer.from(frames.map(f => f.raw + '\n').join('')), read('hook-events.jsonl'));
  const swapped = hooks((_, rows) => { [rows[10], rows[11]] = [rows[11], rows[10]]; });
  assert.notDeepEqual(swapped.frames.map(f => f.contract), frames.map(f => f.contract));
  assert.throws(() => hooks((_, __, requests) => { requests[1] = requests[0]; }), /context count/);
  assert.throws(() => hooks((_, __, requests) => { requests[1].system = 'Hook Ω 🌿\nsecond line'; }), /unscoped context/);
  assert.throws(() => hooks((_, __, requests) => { requests[0].messages[0].content[0].type = 'thinking'; }), /context owner/);
  assert.throws(() => hooks((_, __, requests) => { requests[2].messages[0].role = 'user'; }), /context owner/);
});

test('358 isolates candidates and preserves disabled-background flags on both inputs', () => {
  const suite = args => suite358(args, 'compare');
  assert.equal(suite([]).scenarios.length, 4);
  assert.equal(suite(['--legacy-remote']).scenarios.length, 8);
  assert.equal(suite(['--hooks']).scenarios[0].id, 'agent-358-foreground');
  assert.equal(suite(['--legacy-remote', '--hooks']).scenarios[0].id, 'agent-358-remote-foreground');
  const {label, scenarios} = suite(['--no-background', '--candidate=harness-r2']);
  assert.equal(label, 'harness-r2');
  assert.equal(scenarios.length, 1);
  for (const {env, responses} of scenarios) {
    assert.equal(Object.keys(env).filter(k => k.endsWith('_DISABLE_BACKGROUND_TASKS') && env[k] === '1').length, 2);
    assert.equal(responses[0].tool.input.run_in_background, true);
  }
  assert.throws(() => suite(['--hooks', '--no-background']));
  assert.throws(() => suite(['--candidate=../native-a']));
  assert.throws(() => suite(['--reference-only', '--candidate=harness']));
  assert.throws(() => suite(['--cloud-off', '--hooks']));
  assert.throws(() => suite358(['--cloud-off'], 'native'));
  assert.throws(() => suite(['--cloud-off', '--reference-only']));
  assert.throws(() => suite(['--repeat']));
  assert.deepEqual(suite(['--cloud-off', '--repeat', '--candidate=harness-verify']).candidates,
    ['harness-verify', 'harness-verify-repeat']);
});

function cloudArgv(fixture) {
  return ['--print', '--output-format', 'stream-json', '--model', 'claude-sonnet-5-5',
    '--system-prompt', 'You are a local deterministic headless fixture.', '--tools', fixture.tools, '--permission-mode', 'dontAsk',
    '--permission-prompts', 'none', '--verbose', '--session-id', sessionIdFor(fixture.id), ...fixture.flags, fixture.turns[0]];
}

test('358 preserves local scheduling bytes and rejects hidden remote execution', () => {
  const fixtures = suite358(['--cloud-off'], 'compare').scenarios.filter(f => !f.rejectAtStartup);
  assert.equal(fixtures.length, 4);
  const body = isolation => Buffer.from(JSON.stringify({tools: [{name: 'Agent',
    input_schema: {properties: {isolation, run_in_background: {type: 'boolean'}}}}]}));
  const description = 'Isolation mode. "worktree" creates a temporary git worktree so the agent works on an isolated copy of the repo.';
  const native = body({description: description + ' "remote" launches the agent in a remote cloud environment (always runs in background; availability is gated).',
    type: 'string', enum: ['worktree', 'remote']});
  const local = body({description, type: 'string', enum: ['worktree']});
  const raw = agentScheduling358(native, fixtures[0]);
  assert.equal(localScheduling358(raw), agentScheduling358(local, fixtures[0], true));
  assert.throws(() => localScheduling358(raw.replace('cloud environment', 'host')));
  assert.throws(() => agentScheduling358(native, fixtures[0], true));
  const empty = Buffer.alloc(0);
  const args = cloudArgv(fixtures[0]);
  assert.throws(() => checkCloudOff358(null, [], fixtures[0], [{}], empty, args), /child transcript/);
  assert.throws(() => checkCloudOff358(null, [local, local, local], fixtures[0], [], empty, args), /child model/);
  const hidden = "Agent type 'offline-cloud-role' not found. Available agents: general-purpose";
  const unavailable = 'Cloud Agent execution is unavailable in ' + product + '. Omit isolation for a local agent or use "worktree".';
  const invalid = '<tool_use_error>InputValidationError: ' + JSON.stringify([
    {code: 'invalid_value', values: ['worktree'], path: ['isolation'], message: 'Invalid input: expected "worktree"'},
  ], null, 2) + '</tool_use_error>';
  for (const fixture of fixtures) {
    // Synthetic refusals exercise the checker without launching any child.
    const rows = parse(read('remote-role-denied.jsonl'));
    for (const row of rows) row.session_id = sessionIdFor(fixture.id);
    if (fixture.id.endsWith('-alias')) rows[0].agents.push('offline_cloud_role');
    rows[1].message.content[0].input = fixture.responses[0].tool.input;
    const block = rows[2].message.content[0];
    const expected = fixture.id.endsWith('-alias') ? unavailable : fixture.id.endsWith('-definition') ? hidden : invalid;
    block.content = expected;
    const continuation = JSON.parse(local);
    continuation.messages = [{role: 'user', content: [block]}];
    const argv = cloudArgv(fixture);
    const stored = [rows[1], {...rows[2], sessionId: rows[2].session_id, sourceToolAssistantUUID: rows[1].uuid}];
    const run = (actual = argv, history = stored) => checkCloudOff358(lines(rows),
      [local, Buffer.from(JSON.stringify(continuation))], fixture, [], empty, actual, lines(history));
    run();
    assert.throws(() => run(argv, [...stored, stored[1]]), /single stored/);
    assert.throws(() => run(argv, [stored[0], {...stored[1], sourceToolAssistantUUID: 'other'}]), /refusal owner/);
    assert.throws(() => checkCloudOff358(lines(rows), [local, lines([continuation])], fixture, [], empty, argv,
      Buffer.from(lines(stored).toString().replace('"tool_result",', '"tool_result", '))), /stored refusal bytes/);
    [rows[2], rows[3]] = [rows[3], rows[2]];
    assert.throws(() => run(), /cloud refusal event order/);
    [rows[2], rows[3]] = [rows[3], rows[2]];
    assert.throws(() => run(['--safe-mode', ...argv]), /invocation bytes/);
    if (argv.includes('--agents')) {
      assert.throws(() => run(argv.map(arg => arg.replace('"remote"', '"worktree"'))), /invocation bytes/);
    }
    for (const wrong of [hidden, unavailable, invalid, 'Unsupported isolation']) {
      if (wrong === expected) continue;
      block.content = wrong;
      assert.throws(() => run(), /cloud guard|hidden role refusal|schema validation/);
    }
    if (expected === hidden) {
      block.content = hidden + ', offline-cloud-role';
      assert.throws(() => run(), /hidden role suggested/);
    }
    block.content = expected;
    rows[0].agents.push('offline-cloud-role');
    assert.throws(run, /hidden role/);
    rows[0].agents.pop();
    block.is_error = false;
    assert.throws(run, /accepted/);
  }
});

test('358 requires the main cloud role to fail before SDK or provider activity', () => {
  const fixture = suite358(['--cloud-off'], 'compare').scenarios.find(f => f.rejectAtStartup);
  assert.deepEqual(fixture.flags.slice(-2), ['--agent', 'offline-cloud-role']);
  const stderr = Buffer.from('lingxi-cli: orchestrator construction failed: Cloud Agent execution is unavailable in ' + product + '. Omit isolation for a local agent or use "worktree".\n');
  const empty = Buffer.alloc(0);
  const argv = cloudArgv(fixture);
  const check = (stdout, bodies, err, actual = argv) => checkCloudOff358(stdout, bodies, fixture, [], err, actual);
  check(empty, [], stderr);
  assert.throws(() => check(empty, [], stderr, argv.filter(arg => arg !== '--agent')), /invocation bytes/);
  assert.throws(() => check(empty, [], stderr, ['--agent=other', ...argv]), /invocation bytes/);
  assert.throws(() => check(empty, [], stderr.subarray(0, -1)), /startup refusal/);
  assert.throws(() => check(empty, [empty], stderr), /reached the model/);
  assert.throws(() => check(lines([{type: 'system'}]), [], stderr), /SDK session/);
});

test('358 checks the scheduling schema even when the tool requests a disabled background launch', () => {
  const body = properties => Buffer.from(JSON.stringify({tools: [{name: 'Agent', input_schema: {properties}}]}));
  const isolation = {type: 'string', enum: ['worktree', 'remote']};
  const enabled = body({isolation, run_in_background: {type: 'boolean'}});
  const disabled = body({isolation});
  assert.ok(agentScheduling358(enabled, probe('background')));
  assert.ok(agentScheduling358(disabled, probe('no-background')));
  assert.throws(() => agentScheduling358(enabled, probe('no-background')), /schema gate/);
  assert.throws(() => agentScheduling358(disabled, probe('background')), /schema gate/);
  assert.throws(() => agentScheduling358(body({isolation: {enum: ['worktree']}}), probe('no-background')));
});
