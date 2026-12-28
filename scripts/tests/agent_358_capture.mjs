// Run both references before the candidate, in fresh state directories.
// No cleanup or reuse of an existing capture directory.
import assert from 'node:assert/strict';
import {createHash} from 'node:crypto';
import {createReadStream} from 'node:fs';
import {mkdir, readFile, writeFile} from 'node:fs/promises';
import {join, resolve} from 'node:path';
import {fileURLToPath} from 'node:url';
import {execFileSync} from 'node:child_process';
import {suite358, native358Sha256 as pinned} from './headless-fixtures/agent-358-scenarios.mjs';
import {captureProcess, provisionAnthropicFixtureAccount} from './headless-fixtures/capture.mjs';
import {startProvider} from './headless-fixtures/loopback-provider.mjs';

const [mode, executable, output, ...args] = process.argv.slice(2);
assert.ok(['native', 'harness'].includes(mode) && output,
  'Usage: node agent_358_capture.mjs native|harness EXECUTABLE DIRECTORY [--hooks|--hook-paths|--hook-host|--hook-grant|--hook-race|--no-background|--cloud-off [--repeat]] [--legacy-remote] [--candidate=harness-r2]');
const {hooks, paths, scenarios, label: candidate, candidates, cloudOff} = suite358(args, mode);
const root = resolve(output);
const fresh = mode === 'native' || cloudOff;
if (fresh) await mkdir(root);
const workspace = join(root, 'work');
if (fresh) await mkdir(workspace);
try {
  execFileSync('git', ['rev-parse', '--git-dir'], {cwd: workspace, stdio: 'pipe', env: {PATH: '/usr/bin:/bin', LC_ALL: 'C'}});
  throw new Error('Choose an output directory outside any Git repository');
} catch (error) {
  if (error.status !== 128 || !error.stderr.toString().includes('not a git repository')) throw error;
}
async function digest(command) {
  const hash = createHash('sha256');
  for await (const chunk of createReadStream(command)) hash.update(chunk);
  return hash.digest('hex');
}
const command = resolve(executable);
const engine = mode === 'native' ? {command} :
  {...JSON.parse(await readFile(new URL('./headless-fixtures/harness-config.example.json', import.meta.url))), command};
const hash = await digest(command);
if (mode === 'native') {
  assert.equal(hash, pinned, 'Use the pinned 2.1.358 macOS arm64 executable');
} else {
  assert.notEqual(hash, pinned, 'Expected an independent candidate');
  if (!cloudOff) assert.equal((await readFile(join(root, 'native.sha256'), 'utf8')).trim(), pinned);
}
function hookFlags(dir, fixture) {
  const recorder = fileURLToPath(new URL('./headless-fixtures/hook-recorder-358.mjs', import.meta.url));
  const command = [process.execPath, recorder, join(dir, 'hooks.jsonl'), ...fixture.path ? [fixture.path] : [], ...fixture.race ? [fixture.race] : []]
    .map(arg => "'" + arg.replaceAll("'", "'\\''") + "'").join(' ');
  if (fixture.event) {
    const spec = {type: 'command', command};
    if (fixture.path === 'timeout') spec.timeout = 1;
    const settings = {hooks: {[fixture.event]: [{hooks: [spec]}]}};
    if (fixture.event === 'PermissionRequest' || fixture.approval) settings.permissions = {ask: ['Bash']};
    if (fixture.rule) settings.permissions = {allow: [fixture.rule]};
    return ['--include-hook-events', '--settings', JSON.stringify(settings)];
  }
  const events = ['SessionStart', 'UserPromptSubmit', 'PreToolUse', 'SubagentStart',
    'SubagentStop', 'PostToolUse', 'PostToolUseFailure', 'Stop', 'SessionEnd'];
  const hooks = Object.fromEntries(events.map(event => [event, [{hooks: [{type: 'command', command}]}]]));
  return ['--include-hook-events', '--settings', JSON.stringify({hooks})];
}
const provider = await startProvider();
try {
  for (const label of mode === 'native' ? ['native-a', 'native-b'] : candidates) {
    assert.equal(await digest(command), hash, 'binary changed during capture');
    for (const probe of scenarios) {
      const fixture = structuredClone(probe);
      const captureDir = join(root, fixture.id, label);
      // The macOS supervisor binds <TMPDIR>/lxs-<16 hex>/socket. A
      // long scenario name can exceed sockaddr_un even under a short root.
      // Keep state under TMPDIR for the isolated credential store.
      const socketBytes = dir => Buffer.byteLength(join(dir, 'lxs-0123456789abcdef', 'socket'));
      const mac = mode === 'harness' && process.platform === 'darwin';
      const tmp = mac && socketBytes(captureDir) >= 104 ? root : captureDir;
      if (mac) assert.ok(socketBytes(tmp) < 104, 'Choose a shorter temporary capture root');
      const locations = {workspace, state: join(captureDir, 'state'), tmp};
      if (label === 'native-a' || (cloudOff && label === candidate)) await mkdir(join(root, fixture.id));
      await mkdir(captureDir);
      await mkdir(locations.state);
      if (fixture.rejectAtStartup) await mkdir(join(captureDir, 'provider'));
      if (hooks || paths) fixture.flags.push(...hookFlags(captureDir, fixture));
      const providerState = provider.begin(fixture, captureDir);
      if (engine.provisionAnthropicAccount) {
        await provisionAnthropicFixtureAccount(engine, locations, provider, captureDir, 30000);
        await provider.settle();
        assert.equal(providerState.requests.length, 0);
      }
      const observation = await captureProcess({
        engine, fixture, captureDir, locations, provider, providerState, timeoutMs: 30000,
      });
      await provider.settle();
      const {messageCount, unexpected, socketErrors, requests} = providerState;
      const routes = requests.filter(r => r.fixtureResponse !== null).map(r => r.fixtureResponse);
      await writeFile(join(captureDir, 'provider.json'), JSON.stringify({messageCount, unexpected, socketErrors, routes}) + '\n');
      console.log(fixture.id, label, observation.exit.code, observation.resultCount, messageCount, unexpected);
    }
  }
} finally {
  await provider.close();
}
assert.equal(await digest(command), hash, 'binary changed during capture');
await writeFile(join(root, (mode === 'native' ? mode : candidate) + '.sha256'), hash + '\n', {flag: 'wx'});
