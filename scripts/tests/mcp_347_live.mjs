#!/usr/bin/env node
// Exercise the actual CLIs, MCP peer and model requests with no inherited
// account, connector, workspace or model provider.
import assert from 'node:assert/strict';
import {createHash} from 'node:crypto';
import {createReadStream} from 'node:fs';
import {mkdir, mkdtemp, readFile, rm, writeFile} from 'node:fs/promises';
import {tmpdir} from 'node:os';
import {join, resolve} from 'node:path';
import {captureProcess, provisionAnthropicFixtureAccount} from './headless-fixtures/capture.mjs';
import {startProvider} from './headless-fixtures/loopback-provider.mjs';
import {serve} from './headless-fixtures/mcp-347-server.mjs';

const [reference, candidate, output, ...only] = process.argv.slice(2);
assert(output, 'Expected <claude-2.1.347> <lingxi-cli> <new-output-dir> [case ...]');
const baseline = JSON.parse(await readFile(new URL('../../docs/parity/headless-native-baseline-2.1.347.json', import.meta.url)));
async function hashFile(path) {
  const hash = createHash('sha256');
  for await (const chunk of createReadStream(path)) hash.update(chunk);
  return hash.digest('hex');
}
const [nativeHash, candidateHash] = await Promise.all([reference, candidate].map(hashFile));
assert.equal(nativeHash, baseline.binary.sha256, 'unexpected Claude Code binary');
const matrix = ['plain', 'no-init', 'cli-tool', 'cli-server', 'pages', 'change', 'retry', 'resources', 'search', 'multi', 'structured', 'error',
  'http', 'http-cut', 'http-500', 'http-modern', 'http-eof', 'default'];
const cases = only.length ? only : matrix;
assert(cases.every(mode => matrix.includes(mode)));
const root = resolve(output);
await mkdir(root);
const temp = await mkdtemp(join(tmpdir(), 'mcp347-'));
const provider = await startProvider();
const cli = {command: resolve(candidate), env: {
  LINGXI_API_BASE_URL: '{{provider}}', LINGXI_NATIVE_ANTHROPIC_ENDPOINT: '{{provider}}',
  LINGXI_CONFIG_DIR: '{{state}}', LINGXI_DATA_DIR: '{{state}}',
}};
const name = 'mcp__fixture__echo';

async function capture(mode, lane) {
  const dest = join(root, mode, lane);
  const tmp = join(temp, mode);
  const locations = {tmp, workspace: join(tmp, 'workspace'), state: join(tmp, 'state')};
  await rm(tmp, {recursive: true, force: true});
  await Promise.all([dest, locations.workspace, locations.state].map(dir => mkdir(dir, {recursive: true})));
  const peer = await serve(mode, join(dest, 'peer.jsonl'));
  let closing;
  const closePeer = () => closing ??= Promise.resolve(peer.close());
  const search = mode === 'search';
  const read = {subtype: 'mcp_read_resource', serverName: 'fixture', uri: 'ui://fixture/text'};
  const cliRules = mode.startsWith('cli-');
  const responses = [
    ...search ? [{tool: {name: 'ToolSearch', input: {query: 'select:' + name}}}] : [],
    {tool: {name, input: {value: 'foo Ω', foo: 7}}},
    ...mode === 'resources' ? [
      {tool: {name: 'ListMcpResourcesTool', input: {}}},
      {tool: {name: 'ReadMcpResourceTool', input: {server: 'fixture', uri: 'test://text'}}},
    ] : [],
    {text: 'Done.'},
  ];
  const fixture = {
    id: 'mcp347-' + mode, turns: ['Use fixture'], responses,
    tools: mode === 'default' ? 'default' : search ? 'ToolSearch'
      : mode === 'resources' ? 'ListMcpResourcesTool,ReadMcpResourceTool' : '',
    format: 'stream-json', input: 'stream-json', initialize: mode !== 'no-init', bare: false,
    ...mode === 'resources' ? {
      controls: [{id: 'read-pending', request: read}],
      afterResultControls: [{id: 'read-connected', request: read}],
    } : {},
    startupSettleMs: mode === 'no-init' ? 0 : mode.startsWith('http') || mode === 'retry' ? 2200 : 500,
    providerDelayMs: 120, env: {ENABLE_TOOL_SEARCH: search ? 'true' : 'false'},
    ...cliRules ? {permission: 'dontAsk', prompts: 'none'} : {permission: 'manual', prompts: 'host', approval: 'allow'},
    flags: [...cliRules ? ['--allowedTools=' + (mode === 'cli-server' ? 'mcp__fixture' : name),
      '--disallowedTools=mcp__fixture__Zed'] : ['--permission-prompt-tool', 'stdio'],
      '--strict-mcp-config', '--mcp-config',
      JSON.stringify({mcpServers: {fixture: peer.config}})],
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
    const wire = await readFile(join(dest, 'peer.jsonl'), 'utf8');
    const frames = wire.trimEnd().split('\n').map(line => JSON.parse(line));
    const calls = frames.filter(frame => frame.method === 'tools/call');
    assert.equal(calls.length, 1, mode + ' must call the tool exactly once');
    assert.equal(calls[0].params.name, 'echo');
    assert.deepEqual(calls[0].params.arguments, {value: 'foo Ω', foo: 7});
    const stdout = (await readFile(join(dest, 'stdout.bin'), 'utf8')).trimEnd().split('\n');
    const init = stdout.find(line => JSON.parse(line).subtype === 'init');
    assert(init, 'missing SDK init');
    const initFrame = parseRequest(init);
    const servers = rawField(initFrame, 'mcp_servers');
    assert.deepEqual(initFrame.value.mcp_servers, [{name: 'fixture', status: 'connected', source: 'dynamic'}]);
    rawField(initFrame, 'tools');
    const names = initFrame.value.tools.filter(t => /^(mcp__|ListMcp|ReadMcp|McpAuth)/.test(t));
    const reads = stdout.filter(line => JSON.parse(line).response?.request_id?.startsWith('fixture-read-'));
    if (mode === 'resources') {
      assert.equal(reads.length, 2);
      assert.match(JSON.parse(reads[0]).response.error, /status: pending/);
      assert.equal(JSON.parse(reads[1]).response.subtype, 'success');
    }
    return {wire, requests, servers, names, reads};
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
const upstream = identity('claude-code', 'Claude Code', baseline.version, "Anthropic's agentic coding tool");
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
      return start < 0 ? [] : [text.slice(start).split(/\n\n(?:The following skills|Today's date)/)[0]];
    }).join('\n');
    const results = body => body.value.messages.flatMap(m =>
      Array.isArray(m.content) ? m.content.filter(c => c.type === 'tool_result') : []).map(c => JSON.stringify(c)).join(',');
    const withoutDevice = body => body.replace(/\\"device_id\\":\\"[a-f0-9]{64}\\"/, '\\"device_id\\":\\"\\"');
    return {tools: section('tools'), messages: section('messages'), system: section('system'),
      mcp: diff(definitions(raw), definitions(other)), instructions: diff(instructions(raw), instructions(other)),
      results: diff(results(raw), results(other)),
      body: diff(raw.raw, other.raw), bodyExceptDevice: diff(withoutDevice(raw.raw), withoutDevice(other.raw))};
  });
  const sdk = {servers: diff(a.servers, b.servers), names: diff(JSON.stringify(a.names), JSON.stringify(b.names)),
    reads: diff(a.reads.join('\n'), b.reads.join('\n'))};
  return {peer, peerExceptIdentity, sdk, requests};
}

const report = {nativeHash, candidateHash, cases: {}};
try {
  for (const mode of cases) {
    const a = await capture(mode, 'native-a');
    const b = await capture(mode, 'native-b');
    const c = await capture(mode, 'candidate');
    const checks = {repeat: compare(a, b), candidate: compare(a, c)};
    report.cases[mode] = checks;
    await writeFile(join(root, 'report.json'), JSON.stringify(report, null, 2) + '\n');
    const differences = new Set();
    const widerDifferences = new Set();
    for (const [lane, comparison] of Object.entries(checks)) {
      if (comparison.peerExceptIdentity) differences.add(lane + '/peer');
      for (const [key, value] of Object.entries(comparison.sdk)) if (value) differences.add(lane + '/sdk/' + key);
      for (const row of comparison.requests) {
        for (const key of ['tools', 'messages', 'system', 'mcp', 'instructions', 'results', 'bodyExceptDevice']) {
          if (!row[key]) continue;
          // The default catalog also exposes unrelated product builtins,
          // skills and agent listings. Keep the whole request diff in the
          // report and independently verify every MCP definition and result.
          const wider = mode === 'default' && ['tools', 'messages', 'bodyExceptDevice'].includes(key);
          (wider ? widerDifferences : differences).add(lane + '/' + key);
        }
      }
    }
    console.log(mode, differences.size ? [...differences].join(' ') : 'MCP matched except identity and device',
      widerDifferences.size ? 'other differences ' + [...widerDifferences].join(' ') : '');
    if (differences.size) process.exitCode = 1;
  }
  assert.equal(await hashFile(candidate), candidateHash, 'CLI changed during capture');
} finally {
  await provider.close();
  await rm(temp, {recursive: true, force: true});
}
