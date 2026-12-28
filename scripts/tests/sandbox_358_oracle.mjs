#!/usr/bin/env node
// Capture real model requests without a real account, model, or network destination.
// The fixture server returns text, printf, or cat against disposable files only.
import assert from 'node:assert/strict';
import {createHash, randomUUID} from 'node:crypto';
import {execFile} from 'node:child_process';
import {promisify} from 'node:util';
import {mkdir, mkdtemp, readFile, rm, writeFile} from 'node:fs/promises';
import path from 'node:path';
import {createReadStream} from 'node:fs';
import {productConfigDirectory, referenceConfigDirectory} from './permission_classifier_brand.mjs';
import {dummyApiKey, startProvider} from './headless-fixtures/loopback-provider.mjs';

const [binary, out, mode] = process.argv.slice(2);
assert(binary && out && [undefined, '--refresh', '--lingxi'].includes(mode),
  'Usage: node scripts/tests/sandbox_358_oracle.mjs <binary> <new capture directory> [--refresh|--lingxi]');
const lingxi = mode === '--lingxi';
const hash = bytes => createHash('sha256').update(bytes).digest('hex');
const digest = createHash('sha256');
for await (const chunk of createReadStream(binary)) digest.update(chunk);
const capturedSha256 = digest.digest('hex');
const binarySha256 = '3d2258f595959d3fc8034b80c91dde095774637dbaddc791b21f5013c35e1763';
if (!lingxi) {
  assert.equal(capturedSha256, binarySha256);
  await promisify(execFile)('/usr/bin/codesign', ['--verify', path.resolve(binary)]);
}
const root = path.resolve(out);
await mkdir(root, {mode: 0o700});
const home = path.join(root, 'home');
const cwd = path.join(root, 'work');
const cases = [
  ['off', {enabled: false}],
  ['enabled', {}],
  ['standard', {credentials: {preset: 'standard'}}],
  ['none', {credentials: {preset: 'none'}}],
  ['partial', {filesystem: {allowRead: ['~/.ssh', '~/.aws', '~/.config/gcloud']}}],
  ['ask', {filesystem: {ask: ['~/fixture', '~/fixture']}}],
  ['askRead', {filesystem: {ask: ['~/fixture'], allowRead: ['~/fixture']}}],
  ['askRelaxed', {filesystem: {disabled: true, ask: ['~/fixture']}}],
  ['strict', {network: {strictAllowlist: true}}],
  ['locked', {allowUnsandboxedCommands: false,
    network: {deniedDomains: ['deny.example', 'deny.example'], allowUnixSockets: ['/tmp/a.sock', '/tmp/a.sock']},
    ignoreViolations: {'*': ['ignored<>&']}}],
  ['allowed', {network: {allowedDomains: ['docs.example', '*.cdn.example']}}],
  ['denied', {network: {deniedDomains: ['deny.example', '*.private.example', 'deny.example']}}],
  ['both', {network: {allowedDomains: ['docs.example'], deniedDomains: ['deny.example']}}],
  ['bothStrict', {network: {strictAllowlist: true, allowedDomains: ['docs.example'], deniedDomains: ['deny.example']}}],
  ['emptyDomains', {network: {allowedDomains: [], deniedDomains: []}}],
  ['emptySockets', {network: {allowUnixSockets: []}}],
  ['apple', {allowAppleEvents: true, network: {allowLocalBinding: true}}],
  ['relaxed', {filesystem: {disabled: true}}],
  ['lean', {}, ['--model', 'claude-opus-5']],
  ['sonnet56', {network: {deniedDomains: ['deny.example']}}, ['--model', 'claude-sonnet-5-6']],
  ['opus56', {network: {deniedDomains: ['deny.example']}}, ['--model', 'claude-opus-5-6']],
  ['bare', {}, ['--bare']],
  ['noBash', {}, ['--tools', 'Read']],
];
// These two refinement arrays render to exactly 4000 and 4001 UTF-16 units.
const boundary = length => [
  ...Array(5).fill('bad'), ...Array(4).fill('[::]:111'), 'a'.repeat(length) + '.b',
];
const calls = {
  valid: ['docs.example:443', '*.cdn.example', '192.0.2.1', '[::1]'],
  wrongType: 42,
  wrongItems: [4, false, {}],
  malformed: ['https://docs.example'],
  tooLong: ['a'.repeat(261)],
  tooMany: Array(101).fill('a.example'),
  mixed: ['bad', 42],
  offInput: ['docs.example'],
  invalidPort: ['a.example:65536'],
  ipv6: ['[2001:0db8::0001]'],
  numeric: ['127.1', '192.0.2.000', 'example.1', '*.a.0xfeed'],
  aliases: ['0.0.0.0', '0.1.2.3:80', '*.0.0.0.0', '[::]', '[::ffff:c000:201]:443',
    '[64:ff9b::c000:201]', '[64:ff9b:1::1]'],
  canonical: ['127.0.0.1', '[::1]', '[64:ff9b:0:1::1]', 'docs.1a', 'test.0xffg'],
  rawBoundary: boundary(255),
  groupedBoundary: boundary(256),
  lastParameter: Array(21).fill(false),
  mixedLimits: [...Array(22).fill(false), ...Array(21).fill('bad')],
  mixedSize: ['a'.repeat(261), false],
  empty: [],
};
const protectedFile = path.join(cwd, 'protected');
const ask = [protectedFile];
const reads = [
  ['controlRead', {filesystem: {ask}}, 'cat control'],
  ['pendingSilent', {filesystem: {ask}}, 'cat protected 2>/dev/null'],
  ['pendingRead', {filesystem: {ask}}, 'cat protected'],
  ['deniedRead', {filesystem: {denyRead: ask}}, 'cat protected'],
  ['denyOverridesAsk', {filesystem: {ask, denyRead: ask}}, 'cat protected'],
  ['pendingChild', {filesystem: {ask: [path.join(cwd, 'restricted')]}}, 'cat restricted/item'],
];
await writeFile(path.join(root, 'binary.json'), JSON.stringify({lingxi, capturedSha256}) + '\n');
const fixture = {version: '2.1.358', binarySha256, reminders: [], validation: [], reads: []};
const live = [];
let disabledDescription;
// The macOS supervisor opens a Unix socket under TMPDIR. An evidence path
// in a long checkout can exceed the platform socket path limit.
const tmp = lingxi ? await mkdtemp('/private/tmp/lxs358-') : path.join(root, 'tmp');
const config = path.join(home, referenceConfigDirectory);
const stateRoot = lingxi ? path.join(tmp, 'state') : config;

// Host protection lists include session files, installed plugins, and the
// product's own settings. Preserve every other field and its JSON spelling.
function portableFilesystem(line) {
  if (line.startsWith('Filesystem: {')) {
    const {write} = JSON.parse(line.slice('Filesystem: '.length));
    assert(write.denyWithinAllow.length > 0);
    const list = '"denyWithinAllow":' + JSON.stringify(write.denyWithinAllow);
    assert(line.includes(list));
    line = line.replace(list, '"denyWithinAllow":["<host>"]');
  }
  return line.replaceAll(path.join(home, lingxi ? productConfigDirectory : referenceConfigDirectory, 'debug'), '<debug>')
    .replaceAll(stateRoot, '<config>').replaceAll(home, '<home>')
    .replaceAll('/private/tmp/cc-daemon-' + process.getuid(), '<daemon>')
    .replaceAll('/private/tmp/claude-' + process.getuid() + '/', '<tmp>/')
    .replace("Leave LingXi Code's own settings", "Leave Claude Code's own settings");
}
try {
  await Promise.all((lingxi ? [home, cwd] : [home, cwd, tmp]).map(p => mkdir(p)));
  await mkdir(path.join(cwd, 'restricted'));
  await writeFile(path.join(cwd, 'control'), 'control');
  await writeFile(protectedFile, 'synthetic');
  await writeFile(path.join(cwd, 'restricted/item'), 'synthetic');
  await capture();
} finally {
  if (lingxi) await rm(tmp, {recursive: true, force: true});
}

async function capture() {
  const server = await startProvider();
  const launch = {cwd, timeout: 90000, env: {HOME: home, TMPDIR: tmp + '/', SHELL: '/bin/zsh',
        PATH: '/usr/bin:/bin:/opt/homebrew/bin', CLAUDE_CONFIG_DIR: config,
        ANTHROPIC_API_KEY: dummyApiKey, ANTHROPIC_BASE_URL: server.baseUrl,
        CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC: '1', DISABLE_AUTOUPDATER: '1', ENABLE_TOOL_SEARCH: 'false'}};
  try {
    if (lingxi) {
      // A root below the child's TMPDIR selects the disposable credential store.
      await mkdir(stateRoot);
      Object.assign(launch.env, {
        LINGXI_CONFIG_DIR: stateRoot, LINGXI_DATA_DIR: stateRoot,
        LINGXI_API_BASE_URL: server.baseUrl, LINGXI_NATIVE_ANTHROPIC_ENDPOINT: server.baseUrl,
        DISABLE_TELEMETRY: '1', DO_NOT_TRACK: '1',
      });
      const setup = server.begin({responses: []}, path.join(root, 'setup'));
      const account = promisify(execFile)(path.resolve(binary), [
        'provider', 'accounts', 'add', 'anthropic', '--execution-binding', 'anthropic',
        '--name', 'Sandbox fixture', '--api-key-stdin', '--json',
      ], launch);
      account.child.stdin.on('error', () => {});
      account.child.stdin.end(dummyApiKey + '\n');
      assert.equal(JSON.parse((await account).stdout).ok, true);
      await server.settle();
      assert.equal(setup.requests.length, 0);
    }
    const validations = Object.entries(calls).map(([name, allowed_domains]) =>
      [name, {enabled: name !== 'offInput'}, [], {command: 'printf ok', allowed_domains}]);
    const fileCalls = reads.map(([name, settings, command]) => [name, settings, [], {command}]);
    for (const [name, settings, args = [], input] of [...cases, ...validations, ...fileCalls]) {
      const sandbox = {enabled: true, ...settings};
      const lean = args.includes('--model');
      const dir = path.join(root, name);
      const responses = input ? [{tool: {name: 'Bash', input}}, {text: 'ok'}] : [{text: 'ok'}];
      const state = server.begin({responses}, dir);
      const run = promisify(execFile)(path.resolve(binary), [
        '-p', 'sandbox fixture', '--strict-mcp-config', '--setting-sources', '', '--no-session-persistence',
        '--output-format', 'json', '--settings', JSON.stringify({sandbox}),
        '--permission-mode', 'default', ...(args.includes('--model') ? [] : ['--model', 'claude-sonnet-4-6']), ...args,
      ], launch);
      run.child.stdin.end();
      await run;
      await server.settle();
      assert.deepEqual(state.unexpected, [], name);
      assert.equal(state.messageCount, responses.length, name);
      const bodies = await Promise.all(state.requests.filter(r => r.method === 'POST').map(r =>
        readFile(path.join(dir, 'provider', String(r.ordinal).padStart(3, '0') + '.request-body.bin'), 'utf8')));
      const [first, next] = bodies.map(b => JSON.parse(b));
      const bash = first.tools.find(tool => tool.name === 'Bash');
      const reminders = first.messages.flatMap(m => m.content).filter(block => block.text?.includes('## Bash command sandbox'));
      assert(reminders.length <= 1, name);
      const reminder = reminders[0]?.text;
      assert.equal(Boolean(reminder), sandbox.enabled && !['bare', 'noBash'].includes(name), name);
      if (reminder && !lean) assert.equal(first.messages[0].content[0].text, reminder, name);
      if (name === 'noBash') { assert(!bash); continue; }
      const schema = JSON.stringify(bash.input_schema);
      assert(bodies[0].includes(schema), 'raw schema spelling and key order');
      assert.equal(Boolean(bash.input_schema.properties.allowed_domains), sandbox.enabled, name);
      if (name === 'off') {
        disabledDescription = bash.description;
        fixture.disabledSchemaSha256 = hash(schema);
      }
      if (!lean && name !== 'bare') assert.equal(bash.description, disabledDescription, name);
      assert(!bash.description.toLowerCase().includes('sandbox'));
      if (name === 'enabled') fixture.schema = bash.input_schema;
      if (sandbox.enabled && name !== 'bare') assert.equal(schema, JSON.stringify(fixture.schema), name);
      if (!sandbox.enabled) assert.equal(hash(schema), fixture.disabledSchemaSha256, name);
      if (name === 'bare') fixture.bareSchemaSha256 = hash(schema);
      if (input) {
        const result = next.messages.flatMap(message => message.content).find(block => block.type === 'tool_result');
        const text = result.content.split('\n\n<system-reminder>')[0];
        if (!(name in calls)) {
          assert.equal(result.is_error, name !== 'controlRead', name);
          assert(!text.includes('synthetic'), name);
          fixture.reads.push({name, text: text.replaceAll(cwd, '<cwd>')});
          continue;
        }
        const error = text.match(/^<tool_use_error>InputValidationError: ([\s\S]+)<\/tool_use_error>$/)?.[1];
        assert.equal(result.is_error, Boolean(error), name);
        if (!error) assert.equal(text, 'ok', name);
        fixture.validation.push({name, enabled: sandbox.enabled, domains: calls[name], errorSha256: error ? hash(error) : null});
        continue;
      }
      if (!reminder) continue;
      // Lean bundles inline several adjacent reminders. Keep exactly this section.
      const section = reminder.slice(reminder.indexOf('## Bash command sandbox')).split('\n</system-reminder>')[0].split('\n\n# ')[0];
      const end = section.split('\n').findIndex(line => line.startsWith(' - For temporary files,'));
      assert(end >= 0);
      const content = section.split('\n').slice(0, end + 1).join('\n');
      if (!lean) assert.equal(reminder, '<system-reminder>\n' + content + '\n</system-reminder>');
      const filesystem = content.split('\n').find(line => line.startsWith('Filesystem: '));
      assert(filesystem);
      if (sandbox.filesystem?.disabled) assert(filesystem.includes('set up to work in: ["."].'), name);
      const normalized = content.replace(filesystem, 'Filesystem: <host>')
        .replace('LingXi Code sign-in tokens', 'Claude Code sign-in tokens');
      const facts = {name, settings: sandbox, sha256: hash(normalized),
        filesystemSha256: hash(portableFilesystem(filesystem))};
      fixture.reminders.push(facts);
      live.push({...facts, filesystem, sha256: hash(content), bytes: Buffer.byteLength(content)});
    }
    // The prompt delta and the cached tool shape have separate lifetimes.
    fixture.resume = [];
    for (const initial of [true, false]) {
      const states = initial ? [true, true, false, false, true] : [false, true, true, false, true];
      const session = randomUUID();
      const settings = path.join(root, 'settings.json');
      const counts = [];
      let previous = false;
      let count = 0;
      for (const [turn, enabled] of states.entries()) {
        await writeFile(settings, JSON.stringify({sandbox: {enabled}}));
        const dir = path.join(root, 'resume-' + initial + '-' + turn);
        const state = server.begin({responses: [{text: 'ok'}]}, dir);
        const process = promisify(execFile)(path.resolve(binary), [
          '-p', 'sandbox turn ' + turn, '--strict-mcp-config', '--setting-sources', '',
          '--output-format', 'json', '--settings', settings, '--model', 'claude-sonnet-4-6',
          turn === 0 ? '--session-id' : '--resume', session,
        ], launch);
        process.child.stdin.end();
        await process;
        await server.settle();
        assert.deepEqual(state.unexpected, []);
        assert.equal(state.messageCount, 1);
        const request = JSON.parse(await readFile(path.join(dir, 'provider/000.request-body.bin'), 'utf8'));
        const blocks = request.messages.flatMap(m => m.content).filter(block => block.text?.includes('command sandbox'));
        if (previous !== enabled) {
          count++;
          assert.equal(request.messages[turn * 2].content[0].text, blocks.at(-1).text);
        }
        assert.equal(blocks.length, count);
        if (!enabled && previous) {
          const message = blocks.at(-1).text;
          assert(message.startsWith('<system-reminder>\n') && message.endsWith('\n</system-reminder>'));
          fixture.disabledReminder ??= message.split('\n')[1];
          assert.equal(message, '<system-reminder>\n' + fixture.disabledReminder + '\n</system-reminder>');
        }
        const schema = request.tools.find(t => t.name === 'Bash').input_schema;
        assert.equal(hash(JSON.stringify(schema)), initial ? hash(JSON.stringify(fixture.schema)) : fixture.disabledSchemaSha256);
        assert.equal(Boolean(schema.properties.allowed_domains), initial);
        counts.push(blocks.length);
        previous = enabled;
      }
      fixture.resume.push({states, counts});
    }
  } finally {
    await server.close();
  }
}
await writeFile(path.join(root, 'live.json'), JSON.stringify(live, null, 2) + '\n');
const expected = new URL('./fixtures/sandbox_358.json', import.meta.url);
const bytes = JSON.stringify(fixture, null, 2) + '\n';
if (mode === '--refresh') await writeFile(expected, bytes);
else assert.equal(bytes, await readFile(expected, 'utf8'));
console.log('Verified', cases.length, 'profiles,', fixture.validation.length,
  'Bash validation cases,', fixture.reads.length, 'file reads and', fixture.resume.length, 'five-turn resume sequences');
