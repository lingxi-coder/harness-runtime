import assert from 'node:assert/strict';
import {isAbsolute, join} from 'node:path';
import {sdkFrames} from './agent-sdk-348.mjs';
import {sessionIdFor} from './capture.mjs';

const uuid = /^[a-f0-9]{8}-(?:[a-f0-9]{4}-){3}[a-f0-9]{12}$/;
const decode = bytes => new TextDecoder('utf-8', {fatal: true, ignoreBOM: true}).decode(bytes);
const line = row => JSON.stringify(row) + '\n';
const diagnostic = 'Hook failed Ω 🌿\nsecond line\n';
const pair = ['system/hook_started', 'system/hook_response'];
const init = 'system/init', assistant = 'assistant/parent', result = 'result/success';

function checkInput(record, fixture, sid, transcript) {
  const raw = decode(Buffer.from(record.stdin, 'base64'));
  const row = JSON.parse(raw);
  assert.equal(raw, line(row), 'command stdin bytes');
  assert.equal(record.event, fixture.event);
  assert.equal(row.hook_event_name, fixture.event);
  assert.equal(row.session_id, sid);
  assert.equal(row.transcript_path, transcript);
  assert.match(row.prompt_id, uuid);
  row.transcript_path = '<transcript>';
  row.prompt_id = '<prompt>';
  if (fixture.event === 'UserPromptSubmit') {
    assert.equal(row.prompt, fixture.turns[0]);
  } else {
    const tool = fixture.responses[0].tool;
    assert.equal(row.tool_name, tool.name);
    assert.equal(JSON.stringify(row.tool_input), JSON.stringify(tool.input), 'command tool input');
    if (fixture.event !== 'PermissionRequest') assert.equal(row.tool_use_id, 'tool_headless_1');
  }
  if (fixture.event === 'PostToolUseFailure') {
    assert.ok(Number.isSafeInteger(row.duration_ms) && row.duration_ms >= 0);
    assert.equal(row.error, 'Exit code 1');
    assert.equal(row.is_interrupt, false);
    row.duration_ms = '<elapsed>';
  }
  return {kind: fixture.id, raw, stable: line(row)};
}

function checkResponse(fixture, record, frames, rows) {
  const started = rows.find(row => row.subtype === 'hook_started');
  const response = rows.find(row => row.subtype === 'hook_response');
  const name = fixture.event + (fixture.event === 'UserPromptSubmit' ? '' : ':Bash');
  assert.match(started.hook_id, uuid);
  assert.equal(response.hook_id, started.hook_id, 'callback ownership');
  const timeout = fixture.path === 'timeout';
  const failure = ['failure', 'blocked'].includes(fixture.path);
  const stderr = failure ? diagnostic : '';
  assert.equal(response.stdout, record.stdout);
  if (fixture.race) {
    const decision = JSON.parse(response.stdout).hookSpecificOutput;
    assert.equal(decision.hookEventName, 'PermissionRequest');
    assert.equal(decision.decision.behavior, fixture.path, 'hook verdict');
    assert.notEqual(fixture.approval, fixture.path, 'race must have opposing verdicts');
  }
  assert.equal(response.stderr, stderr);
  assert.equal(response.output, stderr || record.stdout);
  assert.equal(response.exit_code, fixture.path === 'blocked' ? 2 : timeout || failure ? 1 : 0);
  assert.equal(response.outcome, timeout ? 'cancelled' : failure ? 'error' : 'success');
  if (timeout) {
    const elapsed = Date.parse(response.written_at) - Date.parse(started.written_at);
    assert.ok(elapsed >= 900 && elapsed < 5000, '1s deadline must precede natural command exit');
  }
  return frames.filter(frame => pair.includes(frame.kind)).map(frame => {
    const row = JSON.parse(frame.stable);
    assert.equal(row.hook_name, name);
    assert.equal(row.hook_event, fixture.event);
    row.hook_id = '<hook>';
    frame.stable = frame.contract = JSON.stringify(row);
    return frame;
  });
}

function blockedPath(fixture, argv, recorder) {
  const settings = JSON.parse(argv[argv.indexOf('--settings') + 1]);
  const cmd = settings.hooks[fixture.event][0].hooks[0].command;
  assert.ok(isAbsolute(recorder) && cmd.includes(recorder), 'recorder path');
  return 'PreToolUse:Bash hook error: [' + cmd + ']: ' + diagnostic;
}

function checkHost(lines, stdin, fixture, events) {
  const index = lines.findIndex(s => s && JSON.parse(s).type === 'control_request');
  assert.equal(index, fixture.race ? 2 : 4, 'host permission request order');
  const requestLine = lines[index];
  const request = JSON.parse(requestLine);
  assert.equal(JSON.stringify(request), requestLine, 'host request bytes');
  assert.match(request.request_id, uuid);
  const tool = fixture.responses[0].tool;
  assert.equal(request.request.subtype, 'can_use_tool');
  assert.equal(request.request.tool_name, tool.name);
  assert.equal(request.request.tool_use_id, 'tool_headless_1');
  assert.deepEqual(request.request.input, tool.input);
  const raw = decode(stdin);
  const rows = raw.trimEnd().split('\n').map(JSON.parse);
  assert.equal(rows.map(line).join(''), raw, 'host stdin bytes');
  assert.deepEqual(rows.map(r => r.type), ['user', 'control_response']);
  assert.deepEqual(rows[0], {type: 'user', session_id: sessionIdFor(fixture.id), parent_tool_use_id: null,
    message: {role: 'user', content: fixture.turns[0]}}, 'host prompt ownership');
  const response = rows[1].response;
  assert.equal(response.request_id, request.request_id, 'host response ownership');
  assert.equal(response.subtype, 'success');
  assert.equal(response.response.behavior, fixture.approval);
  if (fixture.approval === 'allow') assert.deepEqual(response.response.updatedInput, tool.input);
  else assert.equal(response.response.message, 'The local fixture denied this tool.');
  let cancel;
  if (fixture.race) {
    assert.equal(response.response.toolUseID, request.request.tool_use_id, 'reply tool ownership');
    // Independent stdin and stdout captures cannot establish which callback
    // was sent first. Verify the runner's live timeline before masking IDs.
    const schedule = decode(events).trimEnd().split('\n').map(JSON.parse)
      .filter(event => event.kind.startsWith('permission-'));
    const hookFirst = fixture.race === 'hook';
    assert.deepEqual(schedule.map(e => e.kind), hookFirst
      ? ['permission-request', 'permission-hook-response', 'permission-cancel', 'permission-reply']
      : ['permission-request', 'permission-reply', 'permission-hook-response'], 'concurrent permission schedule');
    for (const e of schedule) if (['permission-cancel', 'permission-reply'].includes(e.kind)) {
      assert.equal(e.requestId, request.request_id, 'scheduled reply ownership');
    }
    if (hookFirst) {
      const raw = lines.splice(5, 1)[0];
      assert.equal(raw, JSON.stringify({type: 'control_cancel_request', request_id: request.request_id}),
        'cancel bytes and ownership');
      const stable = JSON.stringify({type: 'control_cancel_request', request_id: '<request>'});
      cancel = {raw, kind: 'control_cancel_request', stable, contract: stable};
    }
  }
  lines.splice(index, 1);
  request.request_id = response.request_id = '<request>';
  const stable = JSON.stringify(request);
  return {index, cancel, frame: {raw: requestLine, kind: 'control_request/can_use_tool', stable, contract: stable},
    reply: line(rows[1])};
}

// Compare only the durable tool receipt. Session-level bookkeeping and
// storage layout remain host-specific. Bind the receipt to both SDK rows
// and to the original prompt, before replacing any generated values.
function receiptBytes(saved, call, echo, record, stable) {
  const entries = decode(saved).trimEnd().split('\n').flatMap(raw => {
    const row = JSON.parse(raw);
    if (row.type !== 'user' || !Array.isArray(row.message?.content)) return [];
    return row.message.content.filter(block => block.type === 'tool_result').map(() => ({raw, row}));
  });
  assert.equal(entries.length, 1, 'one durable tool receipt');
  const {raw, row} = entries[0];
  assert.equal(row.uuid, echo.uuid, 'durable receipt id');
  assert.equal(row.sourceToolAssistantUUID, call.uuid, 'durable assistant id');
  assert.equal(row.promptId, JSON.parse(decode(Buffer.from(record.stdin, 'base64'))).prompt_id, 'durable prompt id');
  assert.deepEqual(row.message.content, echo.message.content, 'durable tool block');
  assert.deepEqual(row.toolUseResult, echo.tool_use_result, 'durable result display');
  assert.equal(row.permissionDecision.decision, echo.tool_result_meta[0].permission_decision.decision);
  assert.equal(row.permissionDecision.source, echo.tool_result_meta[0].permission_decision.source, 'durable permission owner');
  const values = ['message', 'toolUseResult', 'toolDenialKind', 'permissionDecision', 'toolResultScreened'];
  const parts = Object.keys(row).filter(k => values.includes(k)).map(k => {
    const part = JSON.stringify(k) + ':' + JSON.stringify(row[k]);
    assert.ok(raw.includes(part), 'noncanonical receipt bytes ' + k);
    return part;
  });
  return stable(parts.join(','));
}

export function hookPathFrames358({stdout, stdin, records, bodies, fixture, transcript, saved, argv, dir,
  events, candidate = false}) {
  const sid = sessionIdFor(fixture.id);
  if (fixture.path === 'tool-failure') {
    const settings = JSON.parse(argv[argv.indexOf('--settings') + 1]);
    assert.deepEqual(settings.permissions, fixture.rule ? {allow: [fixture.rule]} : undefined,
      'settings grant differs from fixture');
    assert.deepEqual(argv.filter(flag => flag.startsWith('--allowedTools')), fixture.flags,
      'CLI grant differs from fixture');
  }
  let text = decode(stdout), host;
  if (fixture.approval) {
    const lines = text.split('\n');
    host = checkHost(lines, stdin, fixture, events);
    text = lines.join('\n');
  }
  const frames = sdkFrames(text, fixture);
  const hasTool = fixture.event !== 'UserPromptSubmit';
  // Keep the actual order and verdict for the byte comparison, including
  // product policy differences. LingXi must honor an in-flight hook denial.
  const policyDeny = candidate && fixture.race === 'host' && fixture.path === 'deny';
  const hostDecides = !!host && fixture.race !== 'hook' && !policyDeny;
  const verdict = hostDecides ? fixture.approval : fixture.path;
  const refused = ['deny', 'blocked'].includes(verdict);
  const denied = fixture.path === 'deny' && !fixture.race ? ['system/permission_denied'] : [];
  const immediate = fixture.race === 'host' && !candidate;
  const order = immediate
    ? [init, assistant, pair[0], 'user/parent', pair[1], assistant, result]
    : hasTool ? [init, assistant, ...pair, ...denied, 'user/parent', assistant, result]
    : [...pair, init, assistant, result];
  assert.deepEqual(frames.map(frame => frame.kind), order, 'hook stream order');
  const rows = frames.map(frame => JSON.parse(frame.raw));
  const start = rows.find(row => row.subtype === 'init');
  assert.equal(start.session_id, sid);
  assert.equal(start.claude_code_version, '2.1.358');
  assert.deepEqual(start.tools, ['Bash']);
  assert.equal(rows.at(-1).result, 'DONE_358');
  const record = JSON.parse(decode(records));
  const command = [checkInput(record, fixture, sid, transcript)];
  const sdk = checkResponse(fixture, record, frames, rows);
  assert.equal(bodies.length, hasTool ? 2 : 1);
  assert.ok(!decode(bodies[0]).includes('Hook failed Ω'), 'failed hook leaked into model input');
  if (!hasTool) return {frames, command, sdk};

  const tool = fixture.responses[0].tool;
  const call = rows[1].message.content[0];
  assert.equal(call.name, tool.name);
  assert.equal(call.id, 'tool_headless_1');
  assert.equal(JSON.stringify(call.input), JSON.stringify(tool.input));
  const index = order.indexOf('user/parent');
  const echo = rows[index];
  const block = echo.message.content[0];
  assert.equal(block.tool_use_id, call.id);
  assert.equal(block.is_error, verdict !== 'allow');
  const recorder = join(dir, 'hooks.jsonl');
  const expected = hostDecides && refused ? 'The local fixture denied this tool.'
    : verdict === 'allow' ? 'HOOK_TOOL_OK'
    : fixture.path === 'blocked' ? blockedPath(fixture, argv, recorder)
    : fixture.path === 'deny' ? 'Denied Ω 🌿' : 'Exit code 1';
  assert.equal(block.content, expected, 'SDK tool receipt');
  if (block.is_error) assert.equal(echo.tool_use_result, 'Error: ' + expected);
  const denials = refused ? [{tool_name: tool.name, tool_use_id: call.id, tool_input: tool.input}] : [];
  assert.deepEqual(rows.at(-1).permission_denials, denials);
  const meta = echo.tool_result_meta[0];
  assert.equal(meta.id, call.id);
  assert.equal(meta.permission_decision.decision, refused ? 'reject' : 'accept');
  const source = hostDecides ? (refused ? 'user_reject' : 'user_temporary')
    : fixture.path === 'tool-failure' ? 'config' : 'hook';
  assert.equal(meta.permission_decision.source, source);
  if (refused && !hostDecides) assert.equal(meta.refused_by, 'hook');
  const body = decode(bodies[1]);
  const turn = JSON.parse(body).messages.at(-1);
  assert.equal(turn.role, 'user');
  assert.equal(turn.content.length, 1);
  const raw = JSON.stringify(turn.content[0]);
  assert.ok(body.includes(raw), 'noncanonical provider tool result');
  assert.deepEqual(turn.content[0], {...block, cache_control: {type: 'ephemeral'}}, 'provider tool receipt');
  // A blocker quotes the exact registered command. Only its generated
  // recording destination can vary between the two runs.
  const stable = value => fixture.path === 'blocked'
    ? value.replaceAll(JSON.stringify(recorder).slice(1, -1), '<recorder>') : value;
  const frame = frames[index];
  frame.stable = stable(frame.stable);
  frame.contract = stable(frame.contract);
  if (host) frames.splice(host.index, 0, host.frame);
  if (host?.cancel) frames.splice(5, 0, host.cancel);
  return {frames, command, sdk, providerResult: stable(raw), hostReply: host?.reply,
    hostRequest: host?.frame.stable, hostCancel: host?.cancel?.stable,
    receipt: receiptBytes(saved, rows[1], echo, record, stable)};
}
