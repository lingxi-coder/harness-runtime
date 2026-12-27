// node scripts/tests/memory_toggle_358_oracle.mjs /path/to/2.1.358 [--check | --refresh] [--resume]
// With --resume, also replay the captured setting changes across process
// restarts using the first process's session ID and compare every turn.
import assert from 'node:assert/strict';
import {execFile, spawn} from 'node:child_process';
import {once} from 'node:events';
import {mkdir, mkdtemp, readdir, readFile, realpath, rm, writeFile} from 'node:fs/promises';
import {tmpdir} from 'node:os';
import {join, resolve} from 'node:path';
import {createInterface} from 'node:readline';
import {promisify} from 'node:util';
import {dummyApiKey, startProvider} from './headless-fixtures/loopback-provider.mjs';
import {memoryReference} from './headless-fixtures/memory-reference.mjs';

const [executable, ...flags] = process.argv.slice(2);
assert(executable && flags.every(f => ['--check', '--refresh', '--resume'].includes(f)));
assert(!(flags.includes('--check') && flags.includes('--refresh')));
const binary = resolve(executable);
const {version, binarySha256, fixture} = memoryReference(binary, 'memory_toggle');
assert.equal(version, '2.1.358');
const output = {version, binarySha256, cases: []};
const provider = await startProvider();
const root = await mkdtemp(join(await realpath(tmpdir()), 'memory-toggle-'));
const prompt = i => `Reply with ok for turn ${i + 1}.`;

function observe(raw, i, enabled) {
  const {messages, system} = JSON.parse(raw);
  const header = system.map(b => b.text.match(/^# (?:auto memory|Memory)\n/m)?.[0]).find(Boolean);
  if (header) assert(raw.includes(JSON.stringify(header).slice(1, -1)));
  // Earlier turns can still contain their original toggle notices.
  const latest = messages.slice(messages.findLastIndex(m => m.role === 'assistant') + 1);
  const blocks = latest.flatMap(({role, content}) =>
    (typeof content === 'string' ? [{text: content}] : content).map(({text}) => ({role, text})));
  const user = blocks.findIndex(b => b.role === 'user' && b.text === prompt(i));
  assert(user >= 0, `missing user turn ${i + 1}`);
  const notices = blocks.filter(b => b.text?.includes('Auto-memory was turned'));
  assert(notices.length <= 1);
  const notice = notices[0] ?? null;
  if (notice) {
    assert(raw.includes(JSON.stringify(notice.text)));
    assert.equal(notice.role, notice.text.startsWith('<system-reminder>\n') ? 'user' : 'system');
    assert.equal(blocks.indexOf(notice), user + (notice.role === 'system' ? 1 : -1));
  }
  return {enabled, systemMemory: Boolean(header), notice};
}

async function readAttachments(home, turns) {
  const projects = join(home, 'config', 'projects');
  const files = (await readdir(projects, {recursive: true})).filter(name => name.endsWith('.jsonl'));
  assert.equal(files.length, 1);
  const transcript = await readFile(join(projects, files[0]), 'utf8');
  // The mock emits exactly one assistant message per turn. A notice may
  // precede or follow the user in the transcript, but must precede the reply.
  let i = 0;
  for (const turn of turns) turn.attachment = null;
  for (const line of transcript.split('\n').filter(Boolean)) {
    const row = JSON.parse(line);
    if (row.type === 'assistant') i++;
    if (row.type !== 'attachment' || row.attachment?.type !== 'critical_system_reminder'
        || !Object.hasOwn(row.attachment, 'autoMemory')) continue;
    const turn = turns[i];
    assert.equal(turn.attachment, null);
    const {type, content, autoMemory} = row.attachment;
    assert.equal(autoMemory, turn.enabled);
    assert(line.includes(JSON.stringify(content)));
    assert.equal(turn.notice.text, turn.notice.role === 'system'
      ? content : `<system-reminder>\n${content}\n</system-reminder>\n`);
    turn.attachment = {type, content, autoMemory};
  }
  assert.equal(i, turns.length);
}

async function runResumed(settings, model, directory, options) {
  let sessionId;
  for (const [i, enabled] of settings.entries()) {
    const run = promisify(execFile)(binary, [
      '-p', prompt(i), '--model', model, '--output-format', 'json',
      '--strict-mcp-config', '--setting-sources', '',
      '--settings', JSON.stringify({autoMemoryEnabled: enabled, autoMemoryDirectory: directory}),
      ...(i ? ['--resume', sessionId] : []),
    ], options);
    run.child.stdin.end();
    const result = JSON.parse((await run).stdout);
    assert.equal(result.subtype, 'success', result.result);
    if (i === 0) {
      sessionId = result.session_id;
      assert(sessionId);
    }
    assert.equal(result.session_id, sessionId);
  }
}

async function runLive(settings, model, directory, options) {
  const child = spawn(binary, [
    '-p', '--verbose', '--model', model, '--input-format', 'stream-json', '--output-format', 'stream-json',
    '--strict-mcp-config', '--setting-sources', '',
    '--settings', JSON.stringify({autoMemoryEnabled: settings[0], autoMemoryDirectory: directory}),
  ], options);
  const exit = once(child, 'close');
  const lines = createInterface({input: child.stdout})[Symbol.asyncIterator]();
  let stderr = '';
  child.stderr.on('data', data => { stderr += data; });
  async function send(frame, type) {
    child.stdin.write(JSON.stringify(frame) + '\n');
    for (;;) {
      const {done, value} = await lines.next();
      assert(!done, `expected ${type}: ${stderr}`);
      const event = JSON.parse(value);
      if (event.type === type) return event;
    }
  }
  async function control(request_id, request) {
    const {response} = await send({type: 'control_request', request_id, request}, 'control_response');
    assert.equal(response.request_id, request_id);
    assert.equal(response.subtype, 'success', JSON.stringify(response));
  }
  try {
    await control('init', {subtype: 'initialize'});
    for (const [i, enabled] of settings.entries()) {
      if (i) await control('toggle-' + i, {subtype: 'apply_flag_settings', settings: {autoMemoryEnabled: enabled}});
      const result = await send({type: 'user', message: {role: 'user', content: prompt(i)}}, 'result');
      assert.equal(result.subtype, 'success', result.result);
    }
    child.stdin.end();
    assert.deepEqual(await exit, [0, null], stderr);
  } finally {
    if (child.exitCode === null && !child.signalCode) child.kill('SIGKILL');
    await exit;
  }
}

async function capture(model, initial, resume = false) {
  const settings = [initial, !initial, !initial, initial];
  const folder = join(root, resume ? 'resumed' : 'live', model + '-' + initial);
  const home = join(folder, 'home');
  const cwd = join(folder, 'work');
  await Promise.all([mkdir(home, {recursive: true}), mkdir(cwd, {recursive: true})]);
  const state = provider.begin({responses: settings.map(() => ({text: 'ok'}))}, folder);
  const run = resume ? runResumed : runLive;
  await run(settings, model, join(folder, 'memory'), {cwd, timeout: 30000, killSignal: 'SIGKILL', env: {
    HOME: home, TMPDIR: folder + '/', PATH: '/usr/bin:/bin', SHELL: '/bin/zsh',
    CLAUDE_CONFIG_DIR: join(home, 'config'), ANTHROPIC_API_KEY: dummyApiKey,
    ANTHROPIC_BASE_URL: provider.baseUrl, CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC: '1',
    DISABLE_AUTOUPDATER: '1', ENABLE_TOOL_SEARCH: 'false', CLAUDE_CODE_MODEL_CAPABILITIES: '-total_tokens_reminder',
  }});
  await provider.settle();
  assert.deepEqual(state.unexpected, []);
  assert.equal(state.messageCount, settings.length);
  const turns = await Promise.all(state.requests.filter(r => r.method === 'POST').map(async (r, i) => {
    const raw = await readFile(join(folder, 'provider', String(r.ordinal).padStart(3, '0') + '.request-body.bin'));
    return observe(raw, i, settings[i]);
  }));
  assert.deepEqual(turns.map(t => t.systemMemory), settings.map(() => initial));
  assert.deepEqual(turns.map(t => Boolean(t.notice)), [false, initial, false, initial]);
  await readAttachments(home, turns);
  assert.deepEqual(turns.map(t => Boolean(t.attachment)), [false, initial, false, initial]);
  return {model, initial, turns};
}

try {
  for (const model of ['claude-sonnet-4-6', 'claude-opus-5']) {
    for (const initial of [true, false]) output.cases.push(await capture(model, initial));
  }
  const bytes = JSON.stringify(output, null, 2) + '\n';
  if (flags.includes('--resume')) {
    for (const live of output.cases) assert.deepEqual(await capture(live.model, live.initial, true), live);
    console.log('Cold resume matches live memory toggles:', output.cases.length, 'sessions');
  }
  if (flags.includes('--refresh')) await writeFile(fixture, bytes);
  else assert.equal(await readFile(fixture, 'utf8'), bytes);
  console.log('Claude Code', version, 'memory toggles:', output.cases.length, 'sessions');
} finally {
  await provider.close();
  await rm(root, {recursive: true, force: true});
}
