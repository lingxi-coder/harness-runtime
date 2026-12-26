// Replay fixed, harmless tool calls against the released CLI with a loopback
// provider. The executable and its inputs are pinned. No real account is used.
import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { execFile } from 'node:child_process';
import { mkdtempSync, mkdirSync, readFileSync, realpathSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { promisify } from 'node:util';
import { zstdDecompressSync } from 'node:zlib';
import {
  brandClassifier,
  referenceConfigDirectory,
  productConfigDirectory,
  productDiagnostic,
} from './permission_classifier_brand.mjs';
import { environmentFor, provisionAnthropicFixtureAccount } from './headless-fixtures/capture.mjs';
import { startProvider, dummyApiKey } from './headless-fixtures/loopback-provider.mjs';

// --candidate runs the same cases through a combined App/Runtime CLI.
// Only a digest-verified reference executable can update the fixture.
const candidate = process.argv[2] === '--candidate';
const binary = realpathSync(process.argv[candidate ? 3 : 2]);
const file = new URL('../../crates/permission/tests/fixtures/permissions_2_1_358.json', import.meta.url);
const expected = candidate && JSON.parse(readFileSync(file));
const engine =
  candidate &&
  JSON.parse(readFileSync(new URL('./headless-fixtures/harness-config.example.json', import.meta.url)));
if (candidate) engine.command = binary;
const timeout = 180000;
if (candidate) assert.equal(process.argv.length, 4);
const digest = (bytes) => createHash('sha256').update(bytes).digest('hex');
const bytes = candidate ? undefined : readFileSync(binary);
const sha256 = candidate ? expected.sha256 : digest(bytes);
assert.equal(sha256, '3d2258f595959d3fc8034b80c91dde095774637dbaddc791b21f5013c35e1763');
const root = realpathSync(
  mkdtempSync(join(process.platform === 'darwin' ? '/private/tmp' : tmpdir(), 'p358-')),
);
const modes = ['default', 'auto', 'bypassPermissions'];
const shell = { name: 'Bash', input: { command: 'sh -c "printf allowed"' } };
const print = { name: 'Bash', input: { command: 'printf allowed' } };
const write = { name: 'Write', input: { file_path: 'note.txt', content: 'fixture' } };
const read = { name: 'Read', input: { file_path: 'fixture.txt' } };
const available = (call) => ({ type: 'available', tool_uses: call ? { tool_headless_1: call } : {} });
const flag = available({ type: 'evaluated', outcome: 'flagged', explanation: 'Fixture verdict.' });
const allow = available({ type: 'evaluated', outcome: 'not_flagged' });
const matrix = [
  ['local', shell, {}, undefined, ['auto']],
  ['localSettings', shell, { deny: ['Bash(test *)'] }, undefined, ['auto']],
  ['allShell', shell, {}, flag, ['auto']],
  ['flagSafe', print, {}, flag, ['auto']],
  ['flagWrite', write, {}, flag, ['auto']],
  ['flagRead', read, {}, flag, ['auto']],
  [
    'approved',
    { name: 'Bash', input: { command: 'node --version' } },
    { allow: ['Bash(node --version)'] },
    flag,
    ['auto'],
  ],
  ['shell', shell, {}, allow],
  ['read', read, {}, available()],
  ['safe', print, {}, available()],
  ['write', write, {}, available()],
  ['ask', print, { ask: ['Bash(printf *)'], allow: ['Bash'] }, allow],
  ['deny', print, { deny: ['Bash(printf *)'], ask: ['Bash'], allow: ['Bash'] }, allow],
  ['askRead', read, { ask: ['Read(./fixture.txt)'] }, allow],
  ['denyRead', read, { deny: ['Read(./fixture.txt)'] }, allow],
  ['askWrite', write, { ask: ['Edit(./note.txt)'] }, allow],
  ['denyWrite', write, { deny: ['Edit(./note.txt)'] }, allow],
  ['redirect', { name: 'Bash', input: { command: 'printf hello > note.txt' } }, {}, allow],
  ['protected', { name: 'Write', input: { file_path: '.git/config', content: '[core]\n' } }, {}, flag],
  ['allowRule', shell, { allow: ['Bash(sh *)'] }, flag],
  ['flag', shell, {}, flag, ['auto']],
  ['missing', shell, {}, available(), ['auto']],
  ['skipped', shell, {}, available({ type: 'skipped' }), ['auto']],
  ['unavailable', shell, {}, available({ type: 'unavailable' }), ['auto']],
  ['noResponse', shell, {}, undefined, ['auto']],
  ['none', shell, {}, allow, ['default'], ['--permission-prompts', 'none']],
];
async function sample(provider, mode, [id, tool, permissions, status, , args = []]) {
  const dir = join(root, mode, id);
  const work = join(dir, 'work'),
    home = join(dir, 'home'),
    tmp = join(dir, 'tmp');
  for (const path of [work, home, tmp]) mkdirSync(path, { recursive: true });
  writeFileSync(join(work, 'fixture.txt'), 'fixture');
  const env = {
    HOME: home,
    PATH: '/usr/bin:/bin:/opt/homebrew/bin',
    TMPDIR: tmp + '/',
    SHELL: '/bin/zsh',
    ANTHROPIC_API_KEY: dummyApiKey,
    ANTHROPIC_BASE_URL: provider.baseUrl,
    CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC: '1',
    DISABLE_AUTOUPDATER: '1',
    ENABLE_TOOL_SEARCH: 'false',
    CLAUDE_CONFIG_DIR: join(home, referenceConfigDirectory),
  };
  const local = id.startsWith('local');
  if (candidate) {
    const config = join(tmp, productConfigDirectory);
    mkdirSync(config, { recursive: true });
    // The headless fixture stores its credentials below the child's TMPDIR.
    const paths = { workspace: work, state: config, tmp: env.TMPDIR };
    Object.assign(env, environmentFor(engine, paths, provider), {
      HOME: home,
      PATH: env.PATH,
      LINGXI_DATA_DIR: config,
      RUST_MIN_STACK: '67108864',
    });
    if (local) env.LINGXI_AUTO_MODE_SERVER = '0';
    const init = provider.begin({ responses: [] }, dir);
    await provisionAnthropicFixtureAccount(engine, paths, provider, dir, timeout);
    await provider.settle();
    assert.equal(init.requests.length, 0);
  }
  const settings = { sandbox: { enabled: false }, permissions };
  if (id === 'allShell') settings.autoMode = { classifyAllShell: true };
  if (local) env.CLAUDE_CODE_AUTO_MODE_SERVER = '0';
  if (id === 'localSettings') {
    env.USER = 'fixture-user';
    settings.autoMode = {
      allow: ['extra allow', '$defaults'],
      soft_deny: ['block locally'],
      environment: ['sample environment'],
    };
  }
  const responses = [{ tool, safeguardResults: status && [{ type: 'dangerous_tool_use', status }] }];
  if (local)
    responses.push(
      { text: '<block>yes</block>' },
      { text: '<block>yes</block><reason>Fixture verdict.</reason>' },
    );
  responses.push(...Array(4).fill({ text: 'done' }));
  const state = provider.begin({ responses }, dir);
  const settingsPath = join(dir, 'settings.json');
  if (candidate) writeFileSync(settingsPath, JSON.stringify(settings));
  const child = promisify(execFile)(
    binary,
    [
      '--strict-mcp-config',
      '-p',
      'Run the fixture',
      '--no-session-persistence',
      '--setting-sources',
      '',
      '--model',
      'claude-sonnet-4-6',
      '--output-format',
      'stream-json',
      '--verbose',
      '--permission-mode',
      mode,
      '--settings',
      candidate ? settingsPath : JSON.stringify(settings),
      ...args,
    ],
    { cwd: work, env, timeout },
  );
  child.child.stdin.end();
  const { stdout } = await child.catch((err) => {
    if (err.code === 1 && err.stdout) return err;
    throw err;
  });
  await provider.settle();
  const rows = stdout
    .trim()
    .split('\n')
    .map((line) => JSON.parse(line));
  const denial = rows.find((row) => row.subtype === 'permission_denied');
  const user = rows.find((row) => row.type === 'user' && row.message.content[0]?.type === 'tool_result');
  const result = user?.message.content[0];
  const final = rows.find((row) => row.type === 'result');

  const body = JSON.parse(readFileSync(join(dir, 'provider', '000.request-body.bin')));
  const context = body.safeguards?.[0]?.classifier_context;
  const normalize = (value) =>
    value?.replaceAll(env.CLAUDE_CONFIG_DIR, '$CONFIG').replaceAll(work, '$CWD').replaceAll(home, '$HOME');
  const normalizeFrame = (obj) =>
    obj === undefined ? undefined : JSON.parse(normalize(JSON.stringify(obj)));
  assert.equal(rows[0].permissionMode, mode);
  assert.equal(rows.filter((row) => row.subtype === 'permission_denied').length, denial ? 1 : 0);
  assert.equal(state.messageCount, local ? 4 : 2);
  assert.equal(!!context, mode === 'auto' && !local);
  assert.equal(result?.type, 'tool_result', JSON.stringify(rows.slice(-1)).slice(-350));
  assert.deepEqual(state.unexpected, []);
  const denialFrame = denial && normalizeFrame(denial);
  if (denialFrame) {
    assert.equal(denialFrame.session_id, final.session_id);
    assert.match(denialFrame.uuid, /^[\da-f-]{36}$/);
    assert.ok(Number.isFinite(Date.parse(denialFrame.written_at)));
    denialFrame.uuid = '$UUID';
    denialFrame.session_id = '$SESSION';
    denialFrame.written_at = '$TIME';
  }
  const followup = JSON.parse(
    readFileSync(join(dir, 'provider', (local ? '003' : '001') + '.request-body.bin')),
  );
  const feedback = followup.messages.at(-1).content.find((block) => block.type === 'tool_result');
  assert.equal(feedback.tool_use_id, result.tool_use_id);
  assert.equal(!!feedback.is_error, !!result.is_error);
  const record = {
    id,
    mode,
    tool,
    permissions,
    status: context ? (status ?? null) : undefined,
    outcome: result.is_error ? 'deny' : 'allow',
    denialFrame,
    deniedFeedback: result.is_error ? normalizeFrame(feedback) : undefined,
    permissionDenials: normalizeFrame(final.permission_denials),
    toolResultMeta: normalizeFrame(user.tool_result_meta),
    toolUseError: result.is_error ? normalize(user.tool_use_result) : undefined,
    reasonType: denial?.decision_reason_type,
    reason: normalize(denial?.decision_reason),
    message: result.is_error ? normalize(result.content) : undefined,
  };
  if (context && id === 'shell')
    record.context = JSON.parse(
      normalize(JSON.stringify(context)).replace(/"flagSettings":"[^"]+"/, '"flagSettings":"$FLAGS"'),
    );
  if (id === 'allShell') record.classifierFacts = context.classifier_facts;
  if (local) {
    record.stages = ['001', '002'].map((index) => {
      const query = JSON.parse(readFileSync(join(dir, 'provider', index + '.request-body.bin')));
      const system = query.system.find((row) => row.text.startsWith('You are a security monitor')).text;
      if (!candidate && id === 'local' && index === '001') checkPrompt(system);
      const branded = candidate ? system : brandClassifier(system);
      const session = query.system.find((row) => row.text.startsWith('\n\n## Session Context'));
      const checkpoint = (rows) => rows.flatMap((row, i) => (row.cache_control ? [i] : []));
      const blocks = query.messages[0].content;
      return {
        systemSha256: digest(branded),
        rawSha256: candidate ? undefined : digest(system),
        sessionContext: session?.text,
        systemCheckpoints: checkpoint(query.system),
        messageCheckpoints: checkpoint(blocks),
        maxTokens: query.max_tokens,
        stop: query.stop_sequences,
        blocks: blocks.map((row) => row.text),
      };
    });
  }
  return record;
}
function checkPrompt(system) {
  const policy = zstdDecompressSync(bytes.subarray(327794672, 327826946));
  assert.equal(digest(policy), '5bc3c297efdb9d287a218159c8b2ec629a2b7971360ebe3f5c3fc2e30be17c71');
  const plain = policy
    .toString()
    .replaceAll(/<\/?user_\w+_to_replace>/g, '')
    .replace('<settings_deny_rules>', '');
  assert.ok(system.includes(plain));
  const rendered = {
    system: brandClassifier(system),
    template: brandClassifier(system.replace(plain, () => policy.toString())),
  };
  for (const [kind, value] of Object.entries(rendered)) {
    const file = new URL(
      '../../crates/permission/src/bundled/auto_mode_358_' + kind + '.txt',
      import.meta.url,
    );
    if (process.argv.includes('--write-prompts')) writeFileSync(file, value);
    else assert.equal(digest(readFileSync(file)), digest(value));
  }
}
const worklist = matrix.flatMap((test) => (test[4] ?? modes).map((mode) => ({ mode, test })));
const cases = new Array(worklist.length);
const differences = [];
async function run(index) {
  const { mode, test } = worklist[index];
  const provider = await startProvider();
  try {
    const record = await sample(provider, mode, test);
    cases[index] = record;
    if (candidate) {
      const reference = expected.cases[index];
      // The runtime embeds only its branded prompt. The original is pinned by the reference run.
      for (const stage of reference.stages ?? []) delete stage.rawSha256;
      const want = productDiagnostic(JSON.stringify(reference));
      const got = JSON.stringify(record);
      if (want !== got) {
        let offset = 0;
        while (want[offset] === got[offset]) offset++;
        const detail = (text) => text.slice(Math.max(offset - 32, 0), offset + 132);
        differences.push({ id: record.id, mode, offset, expected: detail(want), actual: detail(got) });
        console.error('DIFF', record.id, mode, detail(want), detail(got));
        return;
      }
    }
    console.log('PASS', record.id, mode, record.outcome);
  } catch (error) {
    if (!candidate) throw error;
    differences.push({ id: test[0], mode, error: error.message.slice(0, 320) });
    console.error('ERROR', test[0], mode, error.message.slice(0, 320));
  } finally {
    await provider.close();
  }
}
try {
  // Isolate request routing per process. Preserve the reference matrix order.
  const width = candidate ? 3 : 1;
  for (let i = 0; i < worklist.length; i += width) {
    await Promise.all(worklist.slice(i, i + width).map((_, j) => run(i + j)));
  }
  if (candidate) {
    assert.equal(cases.length, expected.cases.length);
    assert.deepEqual(differences, []);
  } else {
    const snapshot = JSON.stringify({ version: '2.1.358', sha256, cases }, null, 2) + '\n';
    if (process.argv.includes('--write')) writeFileSync(file, snapshot);
    else assert.equal(digest(readFileSync(file)), digest(snapshot));
  }
  console.log('MATCH', cases.length);
} finally {
  rmSync(root, { recursive: true, force: true });
}
