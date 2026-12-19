#!/usr/bin/env node
// Exercise two disposable CLI sessions. Both the session registry and the
// scripted provider are private to this run. No inherited provider accounts.
import assert from 'node:assert/strict';
import {spawn} from 'node:child_process';
import {randomUUID} from 'node:crypto';
import {once} from 'node:events';
import {existsSync, lstatSync} from 'node:fs';
import {mkdir, mkdtemp, readFile, rm, writeFile} from 'node:fs/promises';
import path from 'node:path';
import {createInterface} from 'node:readline';
import {setTimeout as delay} from 'node:timers/promises';
import {environmentFor, provisionAnthropicFixtureAccount} from './headless-fixtures/capture.mjs';
import {startProvider} from './headless-fixtures/loopback-provider.mjs';

const [cli, target, mode = 'send', flag] = process.argv.slice(2);
assert.ok(['send', 'deny', 'subscribe', 'both', 'summary', 'long'].includes(mode));
const reference = flag === '--reference';
if (!cli || !target) throw new Error('Expected path to CLI and new capture directory');
const engine = JSON.parse(await readFile(new URL('headless-fixtures/harness-config.example.json', import.meta.url)));
engine.command = path.resolve(cli);
if (reference) engine.env = {};
const evidence = path.resolve(target);
await mkdir(evidence);
const tmp = await mkdtemp('/tmp/agent-sdk-');
const locations = {workspace: path.join(tmp, 'workspace'), state: path.join(tmp, 'state'), tmp};
const sessions = [];
const recipient = 'test-' + randomUUID().slice(0, 8);
const marker = 'Delivery ' + randomUUID() + ' Ω 😀';
async function launch(name, responses) {
  const dir = path.join(evidence, name);
  await mkdir(dir);
  const provider = await startProvider();
  const id = randomUUID();
  const socket = path.join(tmp, name + '.sock');
  const session = {provider, dir, socket, rows: [], stdout: [], error: ''};
  sessions.push(session);
  const state = provider.begin({responses}, dir);
  session.state = state;
  if (sessions.length === 1 && !reference) await provisionAnthropicFixtureAccount(engine, locations, provider, dir, 45000);
  const denied = name === 'sender' && mode === 'deny';
  const args = ['--print', '--output-format', 'stream-json', '--input-format', 'stream-json', '--verbose',
    '--model', 'claude-sonnet-5-5', '--system-prompt', 'Local fixture.', '--name', name, '--session-id', id,
    '--tools', 'Agent,SendMessage', '--allowedTools=Agent,SendMessage', '--permission-mode', 'dontAsk',
    '--permission-prompts', 'none', '--messaging-socket-path', socket];
  if (denied) args.push('--disallowedTools=SendMessage');
  const proc = spawn(engine.command, args, {cwd: locations.workspace, env: environmentFor(engine, locations, provider)});
  session.proc = proc;
  session.exited = once(proc, 'close');
  session.record = path.join(locations.state, 'sessions', proc.pid + '.json');
  proc.stdout.on('data', bytes => session.stdout.push(bytes));
  createInterface({input: proc.stdout}).on('line', line => session.rows.push(JSON.parse(line)));
  proc.stderr.on('data', data => { session.error += data; });
  session.turn = content => proc.stdin.write(JSON.stringify({type: 'user', session_id: id,
    parent_tool_use_id: null, message: {role: 'user', content}}) + '\n');
  session.turn('Start the local fixture.');
  const deadline = Date.now() + 90000;
  while (!session.rows.some(r => r.type === 'result')) {
    if (proc.exitCode !== null || Date.now() > deadline) throw new Error(name + ' did not complete. ' + session.error.slice(0, 150));
    await delay(40);
  }
  const init = session.rows.find(r => r.subtype === 'init');
  assert.equal(init?.messaging_socket_path, socket);
  assert.equal(session.rows[0].subtype, 'session_title_changed');
  assert.equal(session.rows[0].title, name);
  const replay = session.rows.find(row => row.type === 'user' && row.isReplay);
  assert.match(replay?.uuid ?? '', /^[0-9a-f-]{36}$/, 'socket input replay identifier');
  assert.ok(lstatSync(socket).isSocket());
  const record = JSON.parse(await readFile(session.record));
  assert.ok(JSON.stringify(record).includes(socket) && JSON.stringify(record).includes(id), 'registration must belong to this process');
  assert.deepEqual(state.unexpected, []);
  return session;
}
try {
  await mkdir(locations.workspace);
  await mkdir(locations.state);
  await mkdir(path.join(locations.state, 'isolated-home'));
  const payload = mode === 'long' ? marker + 'x'.repeat(265) : marker;
  const input = {to: recipient};
  if (mode !== 'subscribe') input.message = payload;
  if (mode === 'summary') input.summary = 'Short summary';
  if (mode === 'subscribe' || mode === 'both') input.notify_when_idle = true;
  const receiver = await launch(recipient, [{text: 'READY'}, {text: 'SEEN'}, {text: 'OK'}]);
  const sender = await launch('sender', [
    {tool: {name: 'SendMessage', input}}, {text: 'SENT'},
  ]);
  const result = sender.rows.find(r => r.type === 'user' && r.message?.content?.[0]?.type === 'tool_result');
  if (mode === 'deny') {
    assert.ok(result?.message.content[0].is_error, 'disallowed tool must fail');
    assert.ok(!result.tool_use_result?.success);
  } else {
    assert.ok(result && !result.message.content[0].is_error, JSON.stringify(result));
    const data = result.tool_use_result;
    const display = sender.rows.find(row => row.type === 'assistant').message.content[0].input;
    assert.equal(display.recipient, recipient);
    assert.equal(display.recipient_kind, 'name');
    assert.equal(display.type, 'message');
    // The 48-column prefix leaves one column before the ellipsis.
    // The final two-column emoji stays whole or is omitted.
    assert.equal(display.content, mode === 'long' ? marker.slice(0, -2) + '…' : input.message ?? '');
    assert.equal(data.success, true);
    assert.ok(data.display.includes(recipient));
    assert.equal(data.msg_id !== undefined, mode !== 'subscribe');
    if (data.msg_id) assert.match(data.msg_id, /^[0-9a-f-]{36}$/);
    const shown = result.message.content[0].content;
    const {display: _omitted, ...wire} = data;
    assert.deepEqual(shown, [{type: 'text', text: JSON.stringify(wire)}]);
    const body = JSON.parse(await readFile(path.join(sender.dir, 'provider', '001.request-body.bin')));
    assert.deepEqual(body.messages.at(-1).content[0].content, shown);
    assert.deepEqual(body.messages.at(-2).content[0].input, input, 'display fields leaked into history');
    if (mode === 'summary') assert.ok(data.message.startsWith('“Short summary”'));
    if (mode === 'long') assert.ok(data.message.startsWith('“' + payload.slice(0, 199) + '…”'));
    if (input.notify_when_idle) assert.ok(data.message.includes('Subscribed'));
  }
  if (mode !== 'subscribe') {
    // An admitted local socket message must wake an idle receiver on its
    // own. Only the negative control sends a second human command.
    if (mode === 'deny') receiver.turn('Check the local inbox.');
    const until = Date.now() + 45000;
    while (receiver.state.messageCount < 2 && Date.now() < until) await delay(50);
    await receiver.provider.settle();
    const received = JSON.parse(await readFile(path.join(receiver.dir, 'provider', '001.request-body.bin')));
    assert.equal(JSON.stringify(received.messages).includes(payload), mode !== 'deny', 'delivery disagrees with permission');
  }
  if (mode === 'deny' || mode === 'subscribe') {
    assert.ok(!receiver.rows.some(r => r.origin?.kind === 'peer'), 'unexpected peer wake');
    if (mode === 'subscribe') assert.equal(receiver.state.messageCount, 1, 'subscription started a model turn');
  } else {
    const deadline = Date.now() + 45000;
    while (!receiver.rows.some(r => r.type === 'command_lifecycle' && r.state === 'completed')
      && Date.now() < deadline) await delay(50);
    const replay = receiver.rows.find(r => r.type === 'user' && r.isSynthetic && r.origin?.kind === 'peer');
    assert.ok(replay?.isReplay, 'missing synthetic replay');
    assert.equal(receiver.state.messageCount, 2, 'duplicate wake or missing peer request');
    assert.equal(replay.origin.verifiedPeerPid, sender.proc.pid);
    assert.equal(replay.origin.verifiedLocal, true);
    assert.equal(replay.origin.msg_id, result.tool_use_result.msg_id);
    assert.equal(replay.origin.body, payload);
    assert.equal(replay.origin.name, 'sender');
    assert.equal(replay.origin.fromMode, 'prompting');
    assert.deepEqual(receiver.rows.find(r => r.type === 'result' && r.origin)?.origin, replay.origin);
    const commands = receiver.rows.filter(r => r.type === 'command_lifecycle');
    assert.deepEqual(commands.map(r => r.command_uuid), [replay.uuid, replay.uuid]);
    assert.deepEqual(commands.map(r => r.state), ['started', 'completed']);
  }
  console.log('Isolated inbox, SDK and provider checks passed for ' + mode);
} finally {
  for (const session of sessions.reverse()) {
    const {proc, exited, socket, record, rows, provider, dir} = session;
    if (proc) {
      proc.stdin.end();
      const timer = setTimeout(() => proc.kill('SIGTERM'), 30000);
      await exited;
      clearTimeout(timer);
      await writeFile(path.join(dir, 'stdout.bin'), Buffer.concat(session.stdout));
      await writeFile(path.join(dir, 'events.json'), JSON.stringify(rows, null, 2));
      await writeFile(path.join(dir, 'stderr.log'), session.error);
      session.removed = !existsSync(socket) && !existsSync(record);
    }
    await provider.close();
  }
  await rm(tmp, {recursive: true, force: true});
}
assert.ok(sessions.every(s => s.removed && s.proc.exitCode === 0), 'socket cleanup or exit failed');
console.log('Both registrations and sockets removed on clean shutdown');
