#!/usr/bin/env node
// Focused checks over the unmodified captures. The generic differential
// continues to own the whole-process verdict, including volatile fields.
import assert from 'node:assert/strict';
import {readFile, readdir} from 'node:fs/promises';
import path from 'node:path';
import {agentProbes as agent347Probes} from './headless-fixtures/agent-347.mjs';
import {agent348Probes} from './headless-fixtures/agent-348.mjs';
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
const modern = report.baseline.version === '2.1.348';
const agentProbes = modern ? agent348Probes : agent347Probes;
const pinned = modern ? '2.1.348' : '2.1.347';
const baseline = await read(new URL('../../docs/parity/headless-native-baseline-' + pinned + '.json', import.meta.url));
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
  for (const file of files) {
    const raw = await sourceText(path.join(dir, 'provider', file));
    if (!raw) continue;
    const body = JSON.parse(raw);
    const last = body.messages.at(-1);
    const child = body.system?.some(block => block.text?.includes('cc_is_subagent=true;'));
    const result = Array.isArray(last.content) && last.content.find(block => block.type === 'tool_result');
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
    const identity = bytes(raw, body.metadata);
    const withoutDevice = raw.replace(identity, identity.replace(device, '<device>'));
    requests.set(kind, {raw, agent, sendMessage, withoutDevice, system: bytes(raw, body.system), messages: bytes(raw, body.messages),
      // The inherited roster is product-specific. Independently verify
      // the exact launching assistant and the synthetic fork directive.
      forkTail: child && fixture.id.endsWith('-fork') ? bytes(raw, body.messages.at(-2)) + ',' + bytes(raw, last) : undefined,
      result: result && bytes(raw, result), isError: result?.is_error,
      notification: kind === 'notification' ? bytes(raw, last) : undefined});
  }
  const expected = {catalog: ['initial'], error: ['initial', 'result'], foreground: ['child', 'initial', 'result'],
    background: ['child', 'initial', 'notification', 'result']}[fixture.outcome];
  assert.deepEqual([...requests.keys()].sort(), expected, dir);
  const stdout = await sourceText(path.join(dir, 'processes/0/stdout.bin'));
  const output = stdout.trimEnd().split('\n').map(line => JSON.parse(line));
  const init = output.find(row => row.type === 'system' && row.subtype === 'init');
  assert.ok(init, dir);
  const result = output.find(row => row.type === 'user' && !row.parent_tool_use_id && row.message?.content?.some(block => block.type === 'tool_result'));
  const data = result?.tool_use_result;
  let lifecycle;
  if (fixture.outcome === 'foreground' || fixture.outcome === 'background') {
    assert.equal(data?.status, fixture.outcome === 'foreground' ? 'completed' : 'async_launched', dir);
    assert.ok(data.agentId);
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
    lifecycle = JSON.stringify([task.tool_use_id, task.description, task.subagent_type, task.is_backgrounded,
      task.task_type, task.prompt, update.patch.status, receipt.summary, receipt.summary_is_report,
      receipt.usage.total_tokens, receipt.usage.tool_uses]);
    assert.ok(!requests.get('result').isError, dir);
    if (fixture.outcome === 'foreground') {
      assert.equal(data.totalTokens, 18);
      assert.equal(data.totalToolUseCount, 0);
      assert.equal(data.content[0].text, fixture.responses[1].text);
    }
  } else if (fixture.outcome === 'error') {
    assert.equal(requests.get('result').isError, true, dir);
    assert.ok(!output.some(row => row.subtype === 'task_started'), dir);
  }
  const sdkData = data && typeof data === 'object' && data.agentId ? bytes(stdout, data) : undefined;
  return {requests, stdout, sdkData, lifecycle, sdkName: init.tools.filter(name => name === 'Task' || name === 'Agent').join(','), data};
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

for (const fixture of agentProbes) {
  const id = fixture.id;
  try {
    const runs = await Promise.all(['native-a', 'native-b', 'harness'].map(label => load(fixture, label)));
    compare('sdkAgentName', id, runs.map(run => run.sdkName));
    for (const [kind, reference] of runs[0].requests) {
      const key = id + '/' + kind;
      const rows = runs.map(run => run.requests.get(kind));
      const values = field => rows.map(row => row[field]);
      assert.equal(Boolean(reference.agent), !(id.endsWith('-bare') || id.endsWith('-no-agent') || id.endsWith('-tool-denied') ||
        kind === 'child' && ['-explore', '-plan', '-custom'].some(suffix => id.endsWith(suffix))), key);
      compare(reference.agent ? 'agentDefinitionBytes' : 'agentAbsent', key, values('agent'));
      if (modern) {
        if (fixture.tools.split(',').includes('SendMessage')) assert.ok(reference.sendMessage, 'missing SendMessage ' + key);
        compare(reference.sendMessage ? 'sendMessageDefinitionBytes' : 'sendMessageAbsent', key, values('sendMessage'));
      }
      const whole = compare('rawRequestBody', key, values('raw'), false);
      const device = compare('bodyExceptDevice', key, values('withoutDevice'), false);
      if (kind === 'child') {
        compare('childSystemBytes', key, values('system'));
        if (id.endsWith('-fork')) compare('forkTailBytes', key, values('forkTail'));
        compare('childRawBody', key, values('raw'), false);
        compare('childMessageBytes', key, values('messages'), !id.endsWith('-fork'));
        compare('childBodyExceptDevice', key, values('withoutDevice'), modern && !id.endsWith('-fork'));
      }
      if (kind === 'result') {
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
        compare('notificationExceptTaskIdAndDuration', key, values('notification').map(value =>
          value.replace(/<task-id>[^<]+<\/task-id>/, '<task-id/>').replace(/<duration_ms>\d+<\/duration_ms>/, '<duration_ms/>')));
      }
      details.push({key, whole, device, definitionSha256: values('agent').map(value => value ? sha256(value) : null)});
    }
    if (modern) {
      for (const run of runs) run.frames = sdkFrames(run.stdout, fixture);
      compareSdk(runs, id, compare);
    }
  } catch (error) {
    failures.push({id, error: error.message});
  }
}
console.log(JSON.stringify({version: baseline.version, binary: report.harnessBinary.sha256, counts, failures, details}, null, 2));
if (failures.length) process.exitCode = 1;
