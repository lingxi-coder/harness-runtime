#!/usr/bin/env node
// Focused checks over the unmodified captures. The generic differential
// continues to own the whole-process verdict, including volatile fields.
import assert from 'node:assert/strict';
import {readFile, readdir} from 'node:fs/promises';
import path from 'node:path';
import {agentProbes as agent347Probes} from './headless-fixtures/agent-347.mjs';
import {agent348Probes} from './headless-fixtures/agent-348.mjs';
import {agent358Probes} from './headless-fixtures/agent-358.mjs';
import {expectedAgents, hostContract} from './headless-fixtures/agent-host-358.mjs';
import {compareSdk, sdkFrames} from './headless-fixtures/agent-sdk-348.mjs';
import {sha256} from './headless-fixtures/capture.mjs';

const root = process.argv[2];
if (!root) throw new Error('Expected the directory from headless_native_differential.mjs');
// A replacement character from decoding malformed UTF-8 must never pass
// as evidence of byte equality.
const decode = new TextDecoder('utf-8', {fatal: true, ignoreBOM: true});
const sourceText = async file => decode.decode(await readFile(file));
const read = async file => JSON.parse(await sourceText(file));
const report = await read(path.join(root, 'report.json'));
const pinned = report.baseline.version;
const agentProbes = new Map([
  ['2.1.347', agent347Probes], ['2.1.348', agent348Probes], ['2.1.358', agent358Probes],
]).get(pinned);
assert.ok(agentProbes, 'unsupported Agent baseline');
const modern = pinned !== '2.1.347';
const branded = pinned === '2.1.358';
const prefix = branded ? 'agent-native-baseline-' : 'headless-native-baseline-';
const baseline = await read(new URL('../../docs/parity/' + prefix + pinned + '.json', import.meta.url));
assert.equal(report.baseline.version, baseline.version);
assert.equal(report.baseline.binary.sha256, baseline.binary.sha256);
assert.equal(report.nativeNativeCompletedBeforeHarness, true);
assert.ok(report.harnessBinary?.sha256);
assert.equal(report.protocolContext.nativeRepetitions, 2);
assert.equal(report.protocolContext.lifecycleResearch, true);
assert.ok(agentProbes.every(fixture => report.fixtureIds.includes(fixture.id)), 'missing Agent probes');
const counts = {};
const failures = [];
const details = [];
function compare(name, id, values, required = true) {
  const stat = counts[name] ??= {matched: 0, total: 0};
  stat.total++;
  const equal = values.every(value => value === values[0]);
  if (equal) stat.matched++;
  else if (required) failures.push({name, id});
  return equal;
}
// Require an exact source substring on each wire. JSON.parse alone would
// silently accept key reordering, whitespace and escape spelling changes.
function bytes(raw, value) {
  const source = JSON.stringify(value);
  assert.ok(source !== undefined && raw.includes(source), 'field was not byte-preserving');
  return source;
}

// Session storage keeps product-specific replay and hook fields. Validate
// the exact report spans and their owner against the original SDK frame.
async function checkSessionReport(dir, result) {
  const projects = path.join(dir, 'processes/0/sessions/projects');
  const folders = (await readdir(projects, {withFileTypes: true})).filter(entry => entry.isDirectory());
  assert.equal(folders.length, 1, 'one fixture project');
  assert.match(result.session_id, /^[0-9a-f]{8}-(?:[0-9a-f]{4}-){3}[0-9a-f]{12}$/);
  const log = await sourceText(path.join(projects, folders[0].name, result.session_id + '.jsonl'));
  const rows = log.trimEnd().split('\n').map(line => JSON.parse(line)).filter(row => row.toolResultParts);
  assert.equal(rows.length, 1, 'one stored report');
  const [row] = rows;
  const item = row.message.content[0];
  assert.equal(row.version, pinned);
  assert.equal(row.toolUseResult.agentId, result.tool_use_result.agentId);
  assert.equal(item.tool_use_id, result.tool_result_meta[0].id);
  const report = typeof item.content === 'string' ? item.content : item.content[0].text;
  assert.equal(report, result.message.content[0].content[0].text, 'persisted report text');
  assert.equal(bytes(log, row.toolResultParts), JSON.stringify(result.tool_result_meta[0].parts), 'persisted report parts');
}

async function load(fixture, label) {
  const dir = path.join(root, fixture.id, label);
  const receipt = await read(path.join(dir, 'receipt.json'));
  assert.equal(receipt.validation, true, dir);
  assert.equal(receipt.label, label);
  const {providerDelayMs, startupSettleMs, textStdin} = report.protocolContext;
  const captured = {...fixture, providerDelayMs, startupSettleMs, ...textStdin ? {textStdin} : {}};
  assert.equal(receipt.fixtureSha256, sha256(JSON.stringify(captured)), 'fixture changed since capture at ' + dir);
  const files = (await readdir(path.join(dir, 'provider'))).filter(f => f.endsWith('.request-body.bin')).sort();
  const requests = new Map();
  let sessionDevice;
  for (const file of files) {
    const raw = await sourceText(path.join(dir, 'provider', file));
    if (!raw) continue;
    const body = JSON.parse(raw);
    const last = body.messages.at(-1);
    const child = body.system?.some(block => block.text?.includes('cc_is_subagent=true;'));
    // On text-capable routes a countdown may follow the result as its
    // own system turn. Keep those exact bytes in the required comparison.
    const previous = body.messages.at(-2);
    const carrier = last.role === 'system' ? previous : last;
    const result = carrier?.role === 'user' && Array.isArray(carrier.content)
      && carrier.content.find(block => block.type === 'tool_result');
    const countdown = result && carrier !== last ? bytes(raw, last) : undefined;
    if (countdown) {
      assert.equal(last.content.length, 1);
      assert.match(last.content[0].text, /^<total_tokens>\d+ tokens left<\/total_tokens>$/);
    }
    const kind = child ? 'child' : result ? 'result' : JSON.stringify(last).includes('<task-notification>') ? 'notification' : 'initial';
    assert.ok(!requests.has(kind), dir + ' duplicate ' + kind);
    const definitions = (body.tools ?? []).filter(tool => tool.name === 'Agent');
    assert.ok(definitions.length <= 1);
    const agent = definitions[0] && bytes(raw, definitions[0]);
    const send = (body.tools ?? []).filter(tool => tool.name === 'SendMessage');
    assert.ok(send.length <= 1);
    const sendMessage = send[0] && bytes(raw, send[0]);
    const device = JSON.parse(body.metadata.user_id).device_id;
    assert.match(device, /^[a-f0-9]{64}$/);
    if (branded) {
      sessionDevice ??= device;
      assert.equal(device, sessionDevice, 'device changed within one session');
    }
    const identity = bytes(raw, body.metadata);
    const withoutDevice = raw.replace(identity, identity.replace(device, '<device>'));
    const projected = branded ? hostContract(withoutDevice, body, label, child, fixture) : {};
    requests.set(kind, {raw, agent, sendMessage, withoutDevice, ...projected, system: bytes(raw, body.system), messages: bytes(raw, body.messages),
      // The inherited roster is product-specific. Independently verify
      // the exact launching assistant and the synthetic fork directive.
      forkTail: child && fixture.id.endsWith('-fork') ? bytes(raw, body.messages.at(-2)) + ',' + bytes(raw, last) : undefined,
      result: result && bytes(raw, result), isError: result?.is_error, countdown,
      notification: kind === 'notification' ? bytes(raw, last) : undefined});
  }
  const expected = {catalog: ['initial'], error: ['initial', 'result'], foreground: ['child', 'initial', 'result'],
    background: ['child', 'initial', 'notification', 'result']}[fixture.outcome];
  assert.deepEqual([...requests.keys()].sort(), expected, dir);
  const stdout = await sourceText(path.join(dir, 'processes/0/stdout.bin'));
  const output = stdout.trimEnd().split('\n').map(line => JSON.parse(line));
  const inits = output.filter(row => row.type === 'system' && row.subtype === 'init');
  assert.ok(inits.length, dir);
  const result = output.find(row => row.type === 'user' && !row.parent_tool_use_id && row.message?.content?.some(block => block.type === 'tool_result'));
  const data = result?.tool_use_result;
  let lifecycle;
  if (fixture.outcome === 'foreground' || fixture.outcome === 'background') {
    assert.equal(data?.status, fixture.outcome === 'foreground' ? 'completed' : 'async_launched', dir);
    assert.ok(data.agentId);
    if (branded) {
      assert.match(data.agentId, label === 'harness'
        ? /^[0-9a-f]{8}-(?:[0-9a-f]{4}-){3}[0-9a-f]{12}$/ : /^a[0-9a-f]{16}$/);
      const wire = JSON.parse(requests.get('result').result).content[0].text;
      const rendered = result.message.content[0].content[0].text;
      assert.equal(wire, rendered + (fixture.model === 'claude-sonnet-4-6' ? '\n' : ''), 'SDK/provider report link');
    }
    const task = output.find(row => row.type === 'system' && row.subtype === 'task_started');
    assert.ok(task?.task_id, dir);
    assert.equal(task.is_backgrounded, fixture.outcome === 'background');
    assert.equal(task.tool_use_id, result.message.content[0].tool_use_id);
    assert.equal(data.prompt, fixture.responses[0].tool.input.prompt);
    // Keep SDK lifecycle separate from model-facing notifications. They
    // describe the same work but only background completions reach the model.
    const events = output.filter(row => row.type === 'system' && row.task_id === task.task_id &&
      ['task_started', 'task_updated', 'task_notification'].includes(row.subtype));
    assert.deepEqual(events.map(row => row.subtype), ['task_started', 'task_updated', 'task_notification'], dir);
    const [, update, receipt] = events;
    assert.equal(update.patch.status, 'completed', dir);
    assert.ok(Number.isInteger(update.patch.end_time), dir);
    assert.equal(receipt.status, 'completed', dir);
    assert.equal(receipt.tool_use_id, task.tool_use_id, dir);
    assert.equal(receipt.summary, fixture.responses[1].text, dir);
    assert.equal(receipt.summary_is_report, fixture.outcome === 'background' ? true : undefined, dir);
    assert.equal(receipt.usage.total_tokens, 18, dir);
    assert.equal(receipt.usage.tool_uses, 0, dir);
    assert.ok(Number.isInteger(receipt.usage.duration_ms) && receipt.usage.duration_ms >= 0, dir);
    if (branded && fixture.outcome === 'background') {
      const notice = requests.get('notification').notification;
      for (const [tag, value] of [['task-id', data.agentId], ['duration_ms', receipt.usage.duration_ms]]) {
        assert.equal(notice.split('<' + tag + '>').length, 2, 'single ' + tag);
        assert.ok(notice.includes('<' + tag + '>' + value + '</' + tag + '>'), 'notification link ' + tag);
      }
    }
    lifecycle = JSON.stringify([task.tool_use_id, task.description, task.subagent_type, task.is_backgrounded,
      task.task_type, task.prompt, update.patch.status, receipt.summary, receipt.summary_is_report,
      receipt.usage.total_tokens, receipt.usage.tool_uses]);
    assert.ok(!requests.get('result').isError, dir);
    if (fixture.outcome === 'foreground') {
      if (branded) await checkSessionReport(dir, result);
      assert.equal(data.totalTokens, 18);
      assert.equal(data.totalToolUseCount, 0);
      assert.equal(data.content[0].text, fixture.responses[1].text);
    }
  } else if (fixture.outcome === 'error') {
    assert.equal(requests.get('result').isError, true, dir);
    assert.ok(!output.some(row => row.subtype === 'task_started'), dir);
  }
  const sdkData = data && typeof data === 'object' && data.agentId ? bytes(stdout, data) : undefined;
  const agents = inits.map(init => branded && label !== 'harness' ? expectedAgents(init.agents, fixture.bare) : init.agents);
  const sdkName = JSON.stringify(inits.map(init => init.tools.filter(name => name === 'Task' || name === 'Agent')));
  return {requests, stdout, sdkData, lifecycle, agents, sdkName, data};
}

// Leave the raw SDK comparison intact. Replace only the top-level fields
// known to vary for this run, preserving every other character and key order.
function stableSdkData({sdkData, data}) {
  let text = sdkData;
  for (const key of ['agentId', 'totalDurationMs', 'outputFile']) {
    if (Object.hasOwn(data, key)) {
      const field = JSON.stringify(key) + ':';
      text = text.replace(field + JSON.stringify(data[key]), field + '"<generated>"');
    }
  }
  return text;
}

function stableResult({requests, data}) {
  let text = requests.get('result').result;
  if (typeof data?.agentId === 'string') {
    text = text.replaceAll(data.agentId, '<id>');
    if (Number.isInteger(data.totalDurationMs)) {
      text = text.replace('duration_ms: ' + data.totalDurationMs + '</usage>', 'duration_ms: <elapsed></usage>');
    }
  }
  return text;
}

function stableNotification(value) {
  return value.replace(/<task-id>[^<]+<\/task-id>/, '<task-id/>').replace(/<duration_ms>\d+<\/duration_ms>/, '<duration_ms/>');
}

function stableParent(run, kind) {
  const row = run.requests.get(kind);
  let text = row.projectedBody;
  if (kind !== 'initial') {
    // The notification moves the last-message breakpoint to the new
    // user turn. Require the original result to reappear without it.
    function historical(value) {
      return kind === 'notification' ? value.replace(/,"cache_control":\{"type":"ephemeral"\}\}$/, '}') : value;
    }
    const result = historical(run.requests.get('result').result);
    assert.equal(text.split(result).length, 2, 'expected a single result');
    text = text.replace(result, () => historical(stableResult(run)));
  }
  if (kind === 'notification') {
    text = text.replace(row.notification, () => stableNotification(row.notification));
  }
  return text;
}

for (const fixture of agentProbes) {
  const id = fixture.id;
  try {
    const runs = await Promise.all(['native-a', 'native-b', 'harness'].map(label => load(fixture, label)));
    compare('sdkAgentName', id, runs.map(run => run.sdkName));
    if (branded) compare('sdkHostAgentCatalog', id, runs.map(run => JSON.stringify(run.agents)));
    for (const [kind, reference] of runs[0].requests) {
      const key = id + '/' + kind;
      const rows = runs.map(run => run.requests.get(kind));
      const values = field => rows.map(row => row[field]);
      assert.equal(Boolean(reference.agent), !(id.endsWith('-bare') || id.endsWith('-no-agent') || id.endsWith('-tool-denied') ||
        kind === 'child' && ['-explore', '-plan', '-custom'].some(suffix => id.endsWith(suffix))), key);
      compare(reference.agent ? 'agentDefinitionBytes' : 'agentAbsent', key, values('agent'), !branded || !reference.agent);
      if (branded && reference.agent) {
        compare('agentDefinitionExceptConfigDirectory', key, values('projectedAgent'));
      }
      if (modern) {
        if (fixture.tools.split(',').includes('SendMessage')) assert.ok(reference.sendMessage, 'missing SendMessage ' + key);
        compare(reference.sendMessage ? 'sendMessageDefinitionBytes' : 'sendMessageAbsent', key, values('sendMessage'));
      }
      const whole = compare('rawRequestBody', key, values('raw'), false);
      const device = compare('bodyExceptDevice', key, values('withoutDevice'), false);
      if (kind === 'child') {
        compare('childSystemBytes', key, values('system'), !branded);
        if (branded) compare('childSystemWithHostIdentity', key, values('projectedSystem'));
        if (id.endsWith('-fork')) compare('forkTailBytes', key, values('forkTail'));
        compare('childRawBody', key, values('raw'), false);
        compare('childMessageBytes', key, values('messages'), !id.endsWith('-fork'));
        compare('childBodyExceptDevice', key, values('withoutDevice'), modern && !branded && !id.endsWith('-fork'));
        if (branded) {
          compare('childBodyWithHostPolicyExceptDevice', key, values('projectedBody'));
        }
      } else if (branded && fixture.tools !== 'default') {
        compare('parentBodyExceptGeneratedAndHost', key, runs.map(run => stableParent(run, kind)));
      }
      if (kind === 'result') {
        if (rows.some(row => row.countdown)) compare('countdownBytes', key, values('countdown'));
        if (fixture.outcome === 'error') compare('errorResultBytes', key, values('result'));
        else {
          compare('sdkTaskLifecycle', key, runs.map(run => run.lifecycle));
          compare('sdkDataBytes', key, runs.map(run => run.sdkData), false);
          compare('sdkDataExceptAgentIdDurationAndOutputFile', key, runs.map(stableSdkData));
          compare('successfulResultBytes', key, values('result'), false);
          compare('successExceptAgentIdAndDuration', key, runs.map(stableResult));
        }
      }
      if (kind === 'notification') {
        compare('notificationBytes', key, values('notification'), false);
        compare('notificationExceptTaskIdAndDuration', key, values('notification').map(stableNotification));
      }
      details.push({key, whole, device, definitionSha256: values('agent').map(value => value ? sha256(value) : null)});
    }
    if (modern) {
      for (const run of runs) run.frames = sdkFrames(run.stdout, fixture, pinned);
      compareSdk(runs, id, compare);
    }
  } catch (error) {
    failures.push({id, error: error.message});
  }
}
console.log(JSON.stringify({version: baseline.version, binary: report.harnessBinary.sha256, counts, failures, details}, null, 2));
if (failures.length) process.exitCode = 1;
