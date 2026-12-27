#!/usr/bin/env node
// Exercise the actual CLIs, MCP peer and model requests with no inherited
// account, connector, workspace or model provider.
import assert from 'node:assert/strict';
import {createHash} from 'node:crypto';
import {createReadStream, existsSync} from 'node:fs';
import {mkdir, mkdtemp, readFile, rm, writeFile} from 'node:fs/promises';
import {tmpdir} from 'node:os';
import {join, resolve} from 'node:path';
import {captureProcess, provisionAnthropicFixtureAccount, writeFixturePluginManifest} from './headless-fixtures/capture.mjs';
import {startProvider} from './headless-fixtures/loopback-provider.mjs';
import {serve} from './headless-fixtures/mcp-347-server.mjs';

const [reference, candidate, output, ...options] = process.argv.slice(2);
assert(output, 'Expected <claude-2.1.347-or-358> <lingxi-cli> <new-output-dir> [--mcp-only] [case ...]');
const scoped = options[0] === '--mcp-only';
const only = scoped ? options.slice(1) : options;
const previous = JSON.parse(await readFile(new URL('../../docs/parity/headless-native-baseline-2.1.347.json', import.meta.url)));
async function hashFile(path) {
  const hash = createHash('sha256');
  for await (const chunk of createReadStream(path)) hash.update(chunk);
  return hash.digest('hex');
}
const [nativeHash, candidateHash] = await Promise.all([reference, candidate].map(hashFile));
const current = nativeHash === '3d2258f595959d3fc8034b80c91dde095774637dbaddc791b21f5013c35e1763';
assert(current || nativeHash === previous.binary.sha256, 'unexpected Claude Code binary');
const version = current ? '2.1.358' : previous.version;
const matrix = ['plain', 'no-init', 'cli-tool', 'cli-server', 'pages', 'change', 'retry', 'resources', 'search', 'multi', 'structured', 'error',
  'http', 'http-cut', 'http-500', 'http-modern', 'http-eof', 'default',
  ...current ? ['malformed', 'http-modern-malformed', 'visibility', 'plugin-file', 'plugin-inline',
    'plugin-skip', 'plugin-strict', 'plugin-implicit', 'plugin-mixed', 'plugin-duplicate'] : []];
const cases = only.length ? only : matrix;
assert(cases.every(mode => matrix.includes(mode)));
const root = resolve(output);
await mkdir(root);
const temp = await mkdtemp(join(tmpdir(), 'mcp-' + version + '-'));
const provider = await startProvider();
const cli = {command: resolve(candidate), env: {
  LINGXI_API_BASE_URL: '{{provider}}', LINGXI_NATIVE_ANTHROPIC_ENDPOINT: '{{provider}}',
  LINGXI_CONFIG_DIR: '{{state}}', LINGXI_DATA_DIR: '{{state}}',
}};

async function capture(mode, lane) {
  const dest = join(root, mode, lane);
  const tmp = join(temp, mode);
  const locations = {tmp, workspace: join(tmp, 'workspace'), state: join(tmp, 'state')};
  await rm(tmp, {recursive: true, force: true});
  await Promise.all([dest, locations.workspace, locations.state].map(dir => mkdir(dir, {recursive: true})));
  const peer = await serve(mode, join(dest, 'peer.jsonl'));
  let closing;
  const closePeer = () => closing ??= Promise.resolve(peer.close());
  const plugin = mode.startsWith('plugin-');
  const mixed = mode === 'plugin-mixed';
  const skip = mode === 'plugin-skip' || mode === 'plugin-strict';
  const duplicate = mode === 'plugin-duplicate';
  const server = duplicate ? 'manual' : plugin ? 'plugin:probe:fixture' : 'fixture';
  const name = 'mcp__' + server.replaceAll(':', '_') + '__echo';
  const flags = [];
  if (plugin) {
    const dir = join(locations.state, 'probe');
    const skill = join(dir, 'skills', 'paper');
    await mkdir(skill, {recursive: true});
    if (mode !== 'plugin-implicit') {
      await writeFixturePluginManifest(dir, {
        name: 'probe', version: '1.0.0', description: 'Local fixture',
        ...mode === 'plugin-inline' || skip ? {mcpServers: {fixture: peer.config}} : {},
      });
    }
    await writeFile(join(skill, 'SKILL.md'), '---\ndescription: Print the paper.\n---\nBody');
    if (mode !== 'plugin-inline') {
      await writeFile(join(dir, '.mcp.json'), JSON.stringify({fixture: peer.config}));
    }
    flags.push('--setting-sources', 'user', mode === 'plugin-skip' ? '--plugin-dir-no-mcp' : '--plugin-dir', dir);
    if (mode === 'plugin-strict') flags.push('--strict-mcp-config');
    if (duplicate) flags.push('--mcp-config', JSON.stringify({
      mcpServers: {manual: {...peer.config, env: {MANUAL_EXTRA: 'chosen'}}},
    }));
    if (mixed) {
      const owned = join(locations.state, 'owned');
      await mkdir(join(owned, 'commands'), {recursive: true});
      await writeFile(join(owned, 'commands', 'helpme.md'), '---\ndescription: Local help.\n---\nHelp');
      await writeFile(join(owned, 'commands', 'manual.md'), '---\ndescription: Explicit only.\ndisable-model-invocation: true\n---\nManual');
      await writeFile(join(owned, 'commands', 'internal.md'), '---\ndescription: Hidden.\nuser-invocable: false\n---\nHidden');
      const extra = await serve(mode, join(dest, 'suppressed.jsonl'));
      await writeFixturePluginManifest(owned, {
        name: 'owned', mcpServers: {other: extra.config},
      });
      flags.push('--plugin-dir-no-mcp', owned);
    }
  } else {
    flags.push('--strict-mcp-config', '--mcp-config', JSON.stringify({mcpServers: {fixture: peer.config}}));
  }
  const search = mode === 'search';
  const read = {subtype: 'mcp_read_resource', serverName: 'fixture', uri: 'ui://fixture/text'};
  const cliRules = mode.startsWith('cli-');
  const responses = [
    ...search ? [{tool: {name: 'ToolSearch', input: {query: 'select:' + name}}}] : [],
    ...skip ? [] : [{tool: {name, input: {value: 'foo Ω', foo: 7}}}],
    ...mode === 'resources' ? [
      {tool: {name: 'ListMcpResourcesTool', input: {}}},
      {tool: {name: 'ReadMcpResourceTool', input: {server: 'fixture', uri: 'test://text'}}},
    ] : [],
    {text: 'Done.'},
  ];
  const fixture = {
    id: 'mcp' + version.split('.').at(-1) + '-' + mode, turns: ['Use fixture'], responses,
    tools: mode === 'default' ? 'default' : search ? 'ToolSearch'
      : mode === 'resources' ? 'ListMcpResourcesTool,ReadMcpResourceTool' : '',
    format: 'stream-json', input: 'stream-json', initialize: mode !== 'no-init', bare: false,
    ...mode === 'resources' ? {
      controls: [{id: 'read-pending', request: read}],
      afterResultControls: [{id: 'read-connected', request: read}],
    } : {},
    ...mode === 'visibility' ? {afterResultControls: [{id: 'status', request: {subtype: 'mcp_status'}}]} : {},
    startupSettleMs: mode === 'no-init' ? 0 : mode.startsWith('http') || mode === 'retry' ? 2200 : 500,
    providerDelayMs: 120, env: {ENABLE_TOOL_SEARCH: search ? 'true' : 'false'},
    ...cliRules ? {permission: 'dontAsk', prompts: 'none'} : {permission: 'manual', prompts: 'host', approval: 'allow'},
    flags: [...cliRules ? ['--allowedTools=' + (mode === 'cli-server' ? 'mcp__fixture' : name),
      '--disallowedTools=mcp__fixture__Zed'] : ['--permission-prompt-tool', 'stdio'],
      ...flags],
  };
  const engine = lane === 'candidate' ? cli : {command: resolve(reference)};
  const state = provider.begin(fixture, dest);
  try {
    if (engine === cli) await provisionAnthropicFixtureAccount(engine, locations, provider, dest, 20000);
    const result = await captureProcess({engine, fixture, captureDir: dest, locations, provider,
      providerState: state, timeoutMs: 30000});
    await provider.settle();
    assert.equal(result.timedOut, false, mode + ' timed out');
    assert.equal(result.exit.code, 0, mode + ' exited unsuccessfully');
    assert.equal(result.resultCount, 1);
    assert.deepEqual(state.unexpected, []);
    assert.equal(state.messageCount, responses.length);
    const requests = (await Promise.all(state.requests.filter(row => row.fixtureResponse !== null)
      .map(row => readFile(join(dest, 'provider', String(row.ordinal).padStart(3, '0') + '.request-body.bin'), 'utf8')))).map(parseRequest);
    if (cliRules) {
      assert.equal(result.permissionRequests, 0);
      assert.deepEqual(requests[0].value.tools.map(tool => tool.name), ['mcp__fixture__apple', name]);
    }
    await closePeer();
    const trace = join(dest, 'peer.jsonl');
    if (mixed) assert(!existsSync(join(dest, 'suppressed.jsonl')), 'caller-owned MCP started alongside regular plugin');
    if (skip) assert(!existsSync(trace), 'suppressed plugin MCP was started');
    const wire = skip ? '' : await readFile(trace, 'utf8');
    const frames = skip ? [] : wire.trimEnd().split('\n').map(line => JSON.parse(line));
    const calls = frames.filter(frame => frame.method === 'tools/call');
    assert.equal(calls.length, skip ? 0 : 1, mode + ' unexpected call count');
    if (!skip) {
      assert.equal(calls[0].params.name, 'echo');
      assert.deepEqual(calls[0].params.arguments, {value: 'foo Ω', foo: 7});
    }
    const stdout = (await readFile(join(dest, 'stdout.bin'), 'utf8')).trimEnd().split('\n');
    const init = stdout.find(line => JSON.parse(line).subtype === 'init');
    assert(init, 'missing SDK init');
    const initFrame = parseRequest(init);
    const servers = rawField(initFrame, 'mcp_servers');
    assert.deepEqual(initFrame.value.mcp_servers, skip ? [] :
      [{name: server, status: 'connected', source: plugin && !duplicate ? 'plugin' : 'dynamic'}]);
    let plugins = '', status = '';
    if (plugin) {
      for (const key of ['plugins', 'skills', 'slash_commands']) rawField(initFrame, key);
      const entries = initFrame.value.plugins.filter(p => ['probe', 'owned'].includes(p.name));
      assert.equal(entries.length, mixed ? 2 : 1);
      const commands = ['skills', 'slash_commands'].map(key => initFrame.value[key].filter(s => /^(probe|owned):/.test(s)));
      assert.deepEqual(commands[0], mixed ? ['owned:manual', 'probe:paper'] : ['probe:paper']);
      assert.deepEqual(commands[1], mixed ? ['owned:helpme', 'owned:manual', 'probe:paper'] : ['probe:paper']);
      const response = stdout.find(line => JSON.parse(line).response?.request_id === 'fixture-initialize');
      const all = JSON.parse(response).response.response.commands;
      assert(response.includes('"commands":' + JSON.stringify(all)));
      const descriptors = all.filter(t => /^(probe|owned):/.test(t.name));
      assert.deepEqual(descriptors.map(t => t.name), commands[1]);
      plugins = JSON.stringify([entries, ...commands, descriptors]);
    }
    if (mode === 'visibility') {
      const response = stdout.find(line => JSON.parse(line).response?.request_id === 'fixture-status');
      const tools = JSON.parse(response).response.response.mcpServers[0].tools;
      assert(tools.some(t => t.name === 'panel'));
      status = JSON.stringify(tools);
      assert(response.includes('"tools":' + status));
    }
    rawField(initFrame, 'tools');
    const names = initFrame.value.tools.filter(t => /^(mcp__|ListMcp|ReadMcp|McpAuth)/.test(t));
    const reads = stdout.filter(line => JSON.parse(line).response?.request_id?.startsWith('fixture-read-'));
    if (mode === 'resources') {
      assert.equal(reads.length, 2);
      assert.match(JSON.parse(reads[0]).response.error, /status: pending/);
      assert.equal(JSON.parse(reads[1]).response.subtype, 'success');
    }
    if (skip) assert.deepEqual(names, []);
    if (mode === 'visibility' || mode.endsWith('malformed')) {
      assert.deepEqual(names, ['mcp__fixture__apple', name, 'mcp__fixture__Zed']);
    }
    return {wire, requests, servers, names, reads, plugins, status};
  } finally {
    await closePeer();
  }
}

// Compare the original UTF-8 slices. Fail if parsing and re-encoding would
// alter any of the captured bytes, including field order or escaping.
function parseRequest(raw) {
  return {raw, value: JSON.parse(raw), fields: new Map()};
}

function rawField({raw, value, fields}, key) {
  if (fields.has(key)) return fields.get(key);
  const encoded = JSON.stringify(value[key]);
  assert(encoded && raw.includes(JSON.stringify(key) + ':' + encoded), 'non-literal ' + key);
  fields.set(key, encoded);
  return encoded;
}

function diff(left, right) {
  if (left === right) return null;
  const a = Buffer.from(left), b = Buffer.from(right);
  let at = 0;
  while (at < Math.min(a.length, b.length) && a[at] === b[at]) at++;
  return {at, leftBytes: a.length, rightBytes: b.length,
    left: a.subarray(at, at + 85).toString(), right: b.subarray(at, at + 85).toString()};
}

// Report the raw difference too. Allow only the known product identity at
// the two protocol-owned locations for the separate structural comparison.
const identity = (name, title, version, description) => JSON.stringify({
  name, title, version, description, websiteUrl: 'https://claude.com/claude-code',
});
const upstream = identity('claude-code', 'Claude Code', version, "Anthropic's agentic coding tool");
const product = identity('lingxi', 'LingXi', '0.12.0', 'An agentic coding tool');
const identityAdjusted = wire => ['clientInfo', 'io.modelcontextprotocol/clientInfo']
  .reduce((s, key) => s.replaceAll('"' + key + '":' + product, '"' + key + '":' + upstream), wire);

function compare(a, b) {
  assert.equal(a.requests.length, b.requests.length);
  const peer = diff(a.wire, b.wire);
  const peerExceptIdentity = diff(a.wire, identityAdjusted(b.wire));
  const requests = a.requests.map((raw, i) => {
    const other = b.requests[i];
    const section = key => diff(rawField(raw, key), rawField(other, key));
    const definitions = body => body.value.tools
      .filter(t => t.name.startsWith('mcp__') || /^(ListMcp|ReadMcp|McpAuth)/.test(t.name))
      .map(t => JSON.stringify(t)).join(',');
    const instructions = body => body.value.messages.flatMap(m => {
      if (m.role !== 'system') return [];
      const text = typeof m.content === 'string' ? m.content : m.content[0]?.text ?? '';
      const start = text.indexOf('# MCP Server Instructions');
      const deferred = text.split('\n').filter(line => line.startsWith('mcp__'));
      return start < 0 ? deferred : [...deferred, text.slice(start).split(/\n\n(?:The following skills|Today's date)/)[0]];
    }).join('\n');
    const results = body => body.value.messages.flatMap(m =>
      Array.isArray(m.content) ? m.content.filter(c => c.type === 'tool_result') : []).map(c => JSON.stringify(c)).join(',');
    const withoutDevice = body => body.replace(/\\"device_id\\":\\"[a-f0-9]{64}\\"/, '\\"device_id\\":\\"\\"');
    return {tools: section('tools'), messages: section('messages'), system: section('system'),
      mcp: diff(definitions(raw), definitions(other)), instructions: diff(instructions(raw), instructions(other)),
      results: diff(results(raw), results(other)),
      body: diff(raw.raw, other.raw), bodyExceptDevice: diff(withoutDevice(raw.raw), withoutDevice(other.raw))};
  });
  const sdk = {plugins: diff(a.plugins, b.plugins), statusTools: diff(a.status, b.status), servers: diff(a.servers, b.servers), names: diff(JSON.stringify(a.names), JSON.stringify(b.names)),
    reads: diff(a.reads.join('\n'), b.reads.join('\n'))};
  return {peer, peerExceptIdentity, sdk, requests};
}

const report = {version, nativeHash, candidateHash, scope: scoped ? 'mcp-plugin' : 'full', cases: {}};
try {
  for (const mode of cases) {
    let a, b, c;
    let lane = 'native-a';
    try {
      a = await capture(mode, lane);
      lane = 'native-b';
      b = await capture(mode, lane);
      lane = 'candidate';
      c = await capture(mode, lane);
    } catch (error) {
      report.cases[mode] = {captureFailure: {lane, error: String(error)}};
      await writeFile(join(root, 'report.json'), JSON.stringify(report, null, 2) + '\n');
      console.error(mode, lane, error);
      process.exitCode = 1;
      continue;
    }
    const checks = {repeat: compare(a, b), candidate: compare(a, c)};

    const differences = new Set();
    for (const [lane, comparison] of Object.entries(checks)) {
      if (comparison.peerExceptIdentity) differences.add(lane + '/peer');
      for (const [key, value] of Object.entries(comparison.sdk)) if (value) differences.add(lane + '/sdk/' + key);
      for (const row of comparison.requests) {
        for (const key of ['tools', 'messages', 'system', 'mcp', 'instructions', 'results', 'bodyExceptDevice']) {
          if (!row[key]) continue;
          differences.add(lane + '/' + key);
        }
      }
    }
    // Keep every full-provider difference, including unrelated host tools and
    // prompt text. The opt-in scope asserts the MCP and plugin slices only.
    const failures = [...differences].filter(key => !scoped ||
      !/\/(messages|system|bodyExceptDevice)$/.test(key) && !(mode === 'default' && key.endsWith('/tools')));
    report.cases[mode] = {...checks, differences: [...differences], failures};
    await writeFile(join(root, 'report.json'), JSON.stringify(report, null, 2) + '\n');
    console.log(mode, failures.length ? 'FAIL ' + failures.join(' ') : 'PASS',
      differences.size ? 'all differences: ' + [...differences].join(' ') : '');
    if (failures.length) process.exitCode = 1;
  }
  assert.equal(await hashFile(candidate), candidateHash, 'CLI changed during capture');
  assert.equal(await hashFile(reference), nativeHash, 'reference changed during capture');
  report.complete = true;
  await writeFile(join(root, 'report.json'), JSON.stringify(report, null, 2) + '\n');
} finally {
  await provider.close();
  await rm(temp, {recursive: true, force: true});
}
