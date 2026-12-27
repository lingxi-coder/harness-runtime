// node scripts/tests/slash_arguments_358.mjs [path-to-native-2.1.358]
// Recheck the indexed argument bytes in the offline fixture against a disposable
// custom skill. The only HTTP endpoint is a loopback server with dummy responses.
import assert from 'node:assert/strict';
import {spawn} from 'node:child_process';
import {createHash} from 'node:crypto';
import {once} from 'node:events';
import {createReadStream} from 'node:fs';
import {mkdir, mkdtemp, readFile, rm, writeFile} from 'node:fs/promises';
import {homedir, tmpdir} from 'node:os';
import {join, resolve} from 'node:path';
import {createInterface} from 'node:readline';
import {dummyApiKey, startProvider} from './headless-fixtures/loopback-provider.mjs';

const fixture = JSON.parse(await readFile(new URL('../../docs/parity/slash-arguments-2.1.358.json', import.meta.url)));
const binary = resolve(process.argv[2] ?? join(homedir(), '.local/share/claude/versions/2.1.358'));
const digest = createHash('sha256');
for await (const chunk of createReadStream(binary)) digest.update(chunk);
assert.equal(digest.digest('hex'), fixture.binary_sha256, 'Expected the pinned native arm64 executable');

const provider = await startProvider();
const root = await mkdtemp(join(tmpdir(), 'slash-arguments-358-'));
try {
  const home = join(root, 'home');
  const cwd = join(root, 'workspace');
  const config = join(home, 'config');
  const skill = join(config, 'skills', 'probe');
  await mkdir(cwd);
  await mkdir(skill, {recursive: true});
  await writeFile(join(skill, 'SKILL.md'),
    `---\ndescription: parser probe\narguments: first second\n---\n${fixture.template}\n`);
  const state = provider.begin({responses: fixture.argumentCases.map(() => ({text: 'ok'}))}, root);
  const child = spawn(binary, [
    '-p', '--input-format', 'stream-json', '--output-format', 'stream-json', '--verbose',
    '--no-session-persistence', '--strict-mcp-config', '--tools', '',
  ], {cwd, timeout: 120000, killSignal: 'SIGKILL', env: {
    PATH: '/usr/bin:/bin', HOME: home, TMPDIR: root, LANG: 'en_US.UTF-8',
    CLAUDE_CONFIG_DIR: config, ANTHROPIC_API_KEY: dummyApiKey, ANTHROPIC_BASE_URL: provider.baseUrl,
    CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC: '1', DISABLE_AUTOUPDATER: '1',
    DISABLE_ERROR_REPORTING: '1', DISABLE_TELEMETRY: '1', CLAUDE_CODE_MAX_RETRIES: '0',
  }});
  const exit = once(child, 'close');
  let stderr = '';
  child.stderr.on('data', chunk => { stderr += chunk; });
  const lines = createInterface({input: child.stdout})[Symbol.asyncIterator]();
  try {
    for (const {input} of fixture.argumentCases) {
      const content = input ? `/probe ${input}` : '/probe';
      child.stdin.write(JSON.stringify({type: 'user', message: {role: 'user', content},
        parent_tool_use_id: null, session_id: ''}) + '\n');
      for (;;) {
        const {value, done} = await lines.next();
        assert(!done, `Missing result for ${content}: ${stderr}`);
        const frame = JSON.parse(value);
        if (frame.type !== 'result') continue;
        assert.equal(frame.subtype, 'success', frame.result);
        break;
      }
    }
    child.stdin.end();
    assert.deepEqual(await exit, [0, null], stderr);
  } finally {
    if (child.exitCode === null && !child.signalCode) child.kill('SIGKILL');
    await exit;
  }
  await provider.settle();
  assert.deepEqual(state.unexpected, []);
  const requests = state.requests.filter(row => row.fixtureResponse !== null);
  assert.equal(requests.length, fixture.argumentCases.length);
  for (const [index, {ordinal}] of requests.entries()) {
    const {input, parsed, count} = fixture.argumentCases[index];
    assert.equal(count, parsed.length);
    const raw = await readFile(join(root, 'provider', String(ordinal).padStart(3, '0') + '.request-body.bin'));
    const {messages} = JSON.parse(raw);
    const turn = messages.slice(messages.findLastIndex(m => m.role === 'assistant') + 1);
    const text = turn.flatMap(m => m.content).find(b => b.text?.startsWith('Base directory for this skill: '))?.text;
    assert(text && raw.includes(JSON.stringify(text)), `Missing prompt for ${input}`);
    const expected = fixture.template.replace(/\$ARGUMENTS\[(\d+)\]/g, (token, i) => parsed[i] ?? token);
    assert.equal(text.slice(text.indexOf('\n\n') + 2), expected + '\n', input);
  }
  console.log(`Claude Code ${fixture.version} matched ${requests.length} indexed argument expansions`);
} finally {
  await provider.close();
  await rm(root, {recursive: true, force: true});
}
