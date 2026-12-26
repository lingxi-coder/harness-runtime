// node scripts/tests/browser_oracle.mjs /path/to/2.1.358 [--check] [--wire] [--harness /path/to/lingxi-cli]
// Enumerate tools and send invalid batches that fail before browser I/O.
// All model calls use a temporary home and a loopback fixture account.
import assert from 'node:assert/strict';
import { execFile } from 'node:child_process';
import { createHash } from 'node:crypto';
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { promisify } from 'node:util';
import { environmentFor, provisionAnthropicFixtureAccount } from './headless-fixtures/capture.mjs';
import { dummyApiKey, startProvider } from './headless-fixtures/loopback-provider.mjs';

const binary = resolve(process.argv[2]);
const bytes = readFileSync(binary);
const sha = value => createHash('sha256').update(value).digest('hex');
const binarySha256 = sha(bytes);
const versions = new Map([
  ['5dc9dac5dede526b8c9fc7b8cceebc3c8b731f0bf705ba59b569897412894e57', 347],
  // Signed macOS arm64 app bundle and the standalone release manifest.
  ['3d2258f595959d3fc8034b80c91dde095774637dbaddc791b21f5013c35e1763', 358],
  ['82c0947e258f28cc8531d6d37fb367f06f2731c9bc06368a54038250c34b8d89', 358],
]);
const version = versions.get(binarySha256);
assert.ok(version, 'Unrecognized Claude Code binary: ' + binarySha256);
if (process.argv.includes('--expect-347')) assert.equal(version, 347, 'Expected Claude Code 2.1.347');
const harnessFlag = process.argv.indexOf('--harness');
const harness = harnessFlag < 0 ? undefined : resolve(process.argv[harnessFlag + 1]);
if (harness) assert.equal(version, 358, 'Use the current reference to compare the shipped CLI');
const home = mkdtempSync(join(tmpdir(), 'chrome-mcp-' + version + '-'));
const env = {HOME:home, TMPDIR:home, CLAUDE_CONFIG_DIR:join(home,'reference-state'), PATH:'/usr/bin:/bin',
  DISABLE_AUTOUPDATER:'1', CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC:'1'};
function run(args, input = '', extra = {}, command = binary) {
  const result = promisify(execFile)(command, args, {
    cwd:home, env:{...env, ...extra}, timeout:command === harness ? 90000 : 20000,
  });
  result.child.stdin.end(input);
  return result;
}

function checkOrWrite(name, contents) {
  const path = new URL('../../crates/' + name, import.meta.url);
  if (process.argv.includes('--check')) assert.ok(readFileSync(path).equals(Buffer.from(contents)), name);
  else writeFileSync(path, contents);
}

function encode(tools, server, deferred = false) {
  return JSON.stringify(tools.map(({name, description, inputSchema}) => ({
    name: 'mcp__' + server + '__' + name, description, input_schema: inputSchema,
    ...(deferred ? {defer_loading:true} : {}),
  })).sort((a, b) => a.name.localeCompare(b.name, 'en')));
}

const canonical = 'claude-in-chrome';
const alias = 'browser-oracle';
const aliasConfig = JSON.stringify({
  mcpServers:{[alias]:{command:binary, args:['--claude-in-chrome-mcp']}},
});
const account = harness && JSON.parse(readFileSync(
  new URL('./headless-fixtures/harness-config.example.json', import.meta.url), 'utf8'));
if (account) account.command = harness;
const locations = {state:join(home, 'harness'), workspace:home, tmp:home};

async function captureMessages(provider, args, responses, deferred, local, extra = {}) {
  const state = provider.begin({responses}, home);
  const environment = local ? environmentFor(account, locations, provider)
    : {ANTHROPIC_BASE_URL:provider.baseUrl, ANTHROPIC_API_KEY:dummyApiKey};
  const {stdout, stderr} = await run(['-p', 'fixture', '--strict-mcp-config', ...args,
    '--setting-sources', '', '--no-session-persistence', '--model', 'claude-sonnet-4-6'], '',
    {...environment, ENABLE_TOOL_SEARCH:String(deferred), ...extra}, local ? harness : binary);
  await provider.settle();
  assert.deepEqual(state.unexpected, []);
  const messages = state.requests.filter(item => item.url.startsWith('/v1/messages'));
  assert.equal(messages.length, responses.length, 'Unexpected number of model calls');
  const bodies = messages.map(item => readFileSync(join(home, 'provider',
    String(item.ordinal).padStart(3, '0') + '.request-body.bin')));
  return {stdout, stderr, bodies};
}

// The builtin name is reserved. Capture the official MCP server under an
// alias. The local host can use the canonical name directly.
async function checkWire(provider, tools, omitted = [], deferred = false, instructions) {
  const local = instructions !== undefined;
  const name = local ? canonical : alias;
  const prefix = 'mcp__' + name + '__';
  const selection = omitted.length ? ['--disallowedTools', ...omitted.map(t => prefix + t)] : [];
  const args = local ? ['--chrome'] : ['--mcp-config', aliasConfig, ...selection];
  const query = 'select:' + tools.map(t => prefix + t.name).join(',');
  const responses = deferred ? [{tool:{name:'ToolSearch', input:{query}}}, {text:'done'}] : [{text:'done'}];
  const {bodies} = await captureMessages(provider, args, responses, deferred, local,
    local ? {LINGXI_DESKTOP_BROWSER_DESCRIPTOR:descriptor} : {});
  const browserTools = body => JSON.parse(body).tools.filter(t => t.name.startsWith(prefix));
  if (deferred) assert.equal(browserTools(bodies[0]).length, 0);
  if (local) {
    const encoded = Buffer.from(JSON.stringify('## ' + canonical + '\n' + instructions + '\n</system-reminder>').slice(1,-1));
    for (const body of bodies) {
      assert.ok(body.includes(encoded), 'Missing or different Chrome instructions');
      assert.equal(body.indexOf(encoded), body.lastIndexOf(encoded), 'Repeated Chrome instructions');
    }
  }
  const body = bodies.at(-1);
  const expected = encode(tools, name, deferred);
  const actual = browserTools(body);
  assert.deepEqual(actual.map(t => t.name), JSON.parse(expected).map(t => t.name));
  assert.equal(sha(JSON.stringify(actual)), sha(expected), 'Browser definition bytes');
  // Check the original HTTP body too. A DeferredToolPlaceholder may be
  // interleaved between browser tools on a ToolSearch request.
  if (deferred) {
    let offset = 0;
    for (const item of actual) {
      const raw = Buffer.from(JSON.stringify(item));
      const index = body.indexOf(raw, offset);
      assert.ok(index >= 0, item.name);
      offset = index + raw.length;
    }
  } else {
    assert.ok(body.includes(Buffer.from(expected.slice(1, -1))), 'MCP tool bytes or ordering changed');
  }
  return sha(expected);
}

const descriptor = join(home, 'browser.json');
async function checkMalformedBatches(provider, local) {
  const name = 'mcp__' + (local ? canonical : alias) + '__browser_batch';
  const args = local ? ['--chrome'] : ['--mcp-config', aliasConfig];
  const batches = [[{name:'browser_batch',input:{actions:[]}}], null, [{}]];
  const responses = batches.map(actions => ({tool:{name, input:{actions}}}));
  responses.push({text:'done'});
  const {bodies} = await captureMessages(provider, [...args, '--permission-mode', 'default', '--allowedTools', name], responses,
    false, local, local ? {LINGXI_DESKTOP_BROWSER_DESCRIPTOR:descriptor} : {});
  const results = JSON.parse(bodies.at(-1)).messages.flatMap(m => m.content).filter(b => b.type === 'tool_result');
  assert.equal(results.length, batches.length);
  const badName = "browser_batch: every action needs a string tool name (and batches don't nest)";
  const expected = [badName, 'browser_batch: actions must be an array', badName];
  for (const [index, result] of results.entries()) {
    assert.equal(result.is_error, true);
    // A separate reminder about the remaining token budget can follow the error.
    const error = result.content.replace(/\n\n<system-reminder>[^]*?<\/system-reminder>$/u, '');
    assert.equal(error, expected[index]);
    assert.ok(bodies.at(-1).includes(Buffer.from(expected[index])));
  }
  return results.length;
}

async function checkFlags(provider) {
  const cases = [['--chrome'], ['--no-chrome'], ['--chrome','--no-chrome'], ['--no-chrome','--chrome']];
  const help = async command => (await run(['--help'], '', {}, command)).stdout
    .split('\n').filter(line => /^  --(?:no-)?chrome /.test(line));
  const referenceHelp = await help(binary);
  assert.equal(referenceHelp.length, 2);
  if (harness) assert.deepEqual(await help(harness), referenceHelp);
  for (const flags of cases) {
    // Dummy API-key sessions have no Chrome OAuth binding. With --no-chrome,
    // also ensure a descriptor inherited by the local CLI cannot leak tools.
    const reference = await captureMessages(provider, flags, [{text:'done'}], false, false);
    const runs = [reference];
    if (harness) runs.push(await captureMessages(provider, flags, [{text:'done'}], false, true,
      flags.at(-1) === '--no-chrome' ? {LINGXI_DESKTOP_BROWSER_DESCRIPTOR:descriptor} : {}));
    for (const run of runs) {
      assert.equal(run.stdout, 'done\n');
      assert.equal(run.stderr, '');
      const request = JSON.parse(run.bodies[0]);
      assert.ok(!request.tools.some(t => t.name === 'browser' || t.name.startsWith('mcp__claude-in-chrome__')));
      assert.ok(!run.bodies[0].includes('## claude-in-chrome'));
    }
  }
  return cases.length;
}

let provider;

try {
  const input = [
    {id:1, method:'initialize', params:{protocolVersion:'2025-06-18', clientInfo:{name:'fixture',version:'1'}, capabilities:{}}},
    {method:'notifications/initialized'},
    {id:2, method:'tools/list', params:{}},
  ].map(message => JSON.stringify({...message, jsonrpc:'2.0'}) + '\n').join('');
  const {stdout} = await run(['--claude-in-chrome-mcp'], input);
  const messages = stdout.trim().split('\n').map(line => JSON.parse(line));
  assert.equal(messages.find(x => x.id === 1).result.serverInfo.name, 'Claude in Chrome');
  const tools = messages.find(x => x.id === 2).result.tools;
  assert.equal(new Set(tools.map(t => t.name)).size, 20);
  const list = JSON.stringify(tools);
  assert.ok(stdout.includes(list));
  assert.equal(sha(list), '1ca002c3ea61a4a9b7609a8551aa7c8e45683713ef5329a708d6b45f4b50c74b');

  // Keep only guidance valid for the selected local browser. Do not promote
  // unsupported recording, uploads, pairing or changes to browser settings.
  const prompt = version === 358 ? bytes.subarray(80327264, 80330485).toString()
    : bytes.subarray(80393227, 80396491).toString();
  assert.equal(sha(prompt), version === 358
    ? '7477a50d77b24afd869d5ad7462b87e4cccba4f999f1027b2c20620baa678934'
    : '2597c12b93aa73dc9e25ddb04b42d99083c57624e60bac5f11dca72f87f2907b');
  const guidance = prompt.slice(prompt.indexOf('## Console log debugging'));
  assert.ok(guidance.startsWith('## Console log debugging'));
  const loadingStart = version === 358 ? 90551610 : 89855462;
  const loading = bytes.subarray(loadingStart, loadingStart + 562).toString('utf16le');
  assert.ok(loading.startsWith('## Loading deferred tools') && loading.endsWith('Start with the core set:'));
  const coreStart = version === 358 ? 80326399 : 79926211;
  const core = bytes.subarray(coreStart, coreStart + 469).toString().split('\n\n')[0];
  assert.ok(core.startsWith('ToolSearch with query "select:'));
  const search = loading + '\n\n' + core;
  assert.equal(sha(search), '2a439321f3f17d3ca970265248f931fc6ae52465238ed1e692a5eb81152cd44f');
  const wireSha256 = sha(encode(tools, 'claude-in-chrome'));
  assert.equal(wireSha256, 'cd60a7d4dbe6ee68f52c989fb84c24f597bfe74234eeafe93650a67b3f81bdab');
  const omitted = ['file_upload', 'gif_creator', 'select_browser', 'switch_browser', 'upload_image'];
  const active = tools.filter(t => !omitted.includes(t.name));
  assert.equal(active.length, 15);
  const profiles = [];
  if (process.argv.includes('--wire') || harness) provider = await startProvider();
  if (harness) {
    await provisionAnthropicFixtureAccount(account, locations, provider, home, 90000);
    // No valid action is requested. The descriptor never points to a real host.
    writeFileSync(descriptor, JSON.stringify({url:'http://127.0.0.1:1',token:'a'.repeat(32)}), {mode:0o600});
  }
  const flagCases = provider && version === 358 ? await checkFlags(provider) : undefined;
  const invalidBatches = provider && version === 358 ? await checkMalformedBatches(provider, false) : undefined;
  if (harness) assert.equal(await checkMalformedBatches(provider, true), invalidBatches);
  const observedWireSha256 = provider ? await checkWire(provider, tools) : undefined;
  for (const deferred of [false, true]) {
    const wire = encode(active, 'claude-in-chrome', deferred);
    const canonicalSha256 = sha(wire);
    assert.equal(canonicalSha256, deferred
      ? 'a6064cce222e7742a0fb91f832555eaca2db5db7de6b5b2293c27ace23cb5fe7'
      : '6c414628d50b6c3f3f22f36bc20429fe69fc10e7066de4397c6759cd098a4cca');
    const aliasSha256 = provider ? await checkWire(provider, active, omitted, deferred) : undefined;
    const instructions = deferred ? search + '\n\n' + guidance : guidance;
    const harnessSha256 = harness ? await checkWire(provider, active, [], deferred, instructions) : undefined;
    if (harness) assert.equal(harnessSha256, canonicalSha256);
    profiles.push({tools:active.length, deferred, canonicalBytes:Buffer.byteLength(wire),
      canonicalSha256, aliasSha256, harnessSha256});
  }
  checkOrWrite('tools/computer-use/fixtures/browser-2.1.347.json', list + '\n');
  checkOrWrite('orchestrator/src/prompt/browser_instructions_' + version + '.txt', guidance);
  checkOrWrite('orchestrator/src/prompt/browser_search_347.txt', search);
  const implementation = readFileSync(new URL('../../crates/tools/computer-use/src/browser/protocol.rs', import.meta.url),'utf8');
  const messageKeys = ['MALFORMED_BATCH', 'MULTIPLE_TABS', 'NEED_TAB', 'HISTORY_TAB', 'CLEANUP', 'INLINE_ONLY'];
  for (const key of messageKeys) {
    const literal = implementation.split('const ' + key + ': &str =')[1]?.trimStart().match(/^"(?:[^"\\]|\\.)*"/)?.[0];
    assert.ok(literal, key);
    const value = JSON.parse(literal);
    assert.ok(bytes.includes(Buffer.from(value, 'utf8')) || bytes.includes(Buffer.from(value, 'utf16le')), key);
  }
  console.log(JSON.stringify({version:'2.1.' + version, binarySha256, tools:tools.length,
    toolsJsonSha256:sha(list), wireSha256, observedWireSha256, flagCases, invalidBatches, profiles,
    guidanceSha256:sha(guidance), deferredGuidanceSha256:sha(search + '\n\n' + guidance)}));
} finally {
  await provider?.close();
  rmSync(home, {recursive:true, force:true});
}
