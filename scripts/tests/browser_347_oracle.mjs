// node scripts/tests/browser_347_oracle.mjs /path/to/2.1.347 [--check] [--wire]
// Only initialize and enumerate the Chrome server. No browser actions, user
// configuration, account credentials, or requests to a real model are needed.
import assert from 'node:assert/strict';
import { execFile } from 'node:child_process';
import { createHash } from 'node:crypto';
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { promisify } from 'node:util';
import { dummyApiKey, startProvider } from './headless-fixtures/loopback-provider.mjs';

const binary = resolve(process.argv[2]);
const bytes = readFileSync(binary);
const sha = value => createHash('sha256').update(value).digest('hex');
const binarySha256 = sha(bytes);
assert.equal(binarySha256, '5dc9dac5dede526b8c9fc7b8cceebc3c8b731f0bf705ba59b569897412894e57');
const home = mkdtempSync(join(tmpdir(), 'chrome-mcp-347-'));
const env = {HOME:home, PATH:'/usr/bin:/bin', DISABLE_AUTOUPDATER:'1', CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC:'1'};
function run(args, input = '', extra = {}) {
  const result = promisify(execFile)(binary, args, {cwd:home, env:{...env, ...extra}, timeout:20000});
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

async function checkWire(tools, omitted = [], deferred = false) {
  // The builtin name is reserved. Load the same official server under a test
  // name to observe the CLI's real MCP -> Messages projection without OAuth.
  const name = 'browser-oracle';
  const config = {mcpServers:{[name]:{command:binary, args:['--claude-in-chrome-mcp']}}};
  const prefix = 'mcp__' + name + '__';
  const selection = omitted.length ? ['--disallowedTools', ...omitted.map(t => prefix + t)] : [];
  const query = 'select:' + tools.map(t => prefix + t.name).join(',');
  const responses = deferred ? [{tool:{name:'ToolSearch', input:{query}}}, {text:'done'}] : [{text:'done'}];
  const provider = await startProvider();
  try {
    const state = provider.begin({responses}, home);
    await run(['-p', 'fixture', '--strict-mcp-config', '--mcp-config', JSON.stringify(config),
      ...selection, '--setting-sources', '', '--no-session-persistence', '--model', 'claude-sonnet-4-6'], '', {
      ANTHROPIC_BASE_URL:provider.baseUrl, ANTHROPIC_API_KEY:dummyApiKey, ENABLE_TOOL_SEARCH:String(deferred),
    });
    await provider.settle();
    assert.deepEqual(state.unexpected, []);
    const messages = state.requests.filter(item => item.url.startsWith('/v1/messages'));
    assert.equal(messages.length, responses.length);
    const read = item => readFileSync(join(home, 'provider', String(item.ordinal).padStart(3, '0') + '.request-body.bin'));
    const browserTools = body => JSON.parse(body).tools.filter(tool => tool.name.startsWith(prefix));
    if (deferred) assert.equal(browserTools(read(messages[0])).length, 0);
    const body = read(messages.at(-1));
    const expected = encode(tools, name, deferred);
    const actual = browserTools(body);
    assert.equal(JSON.stringify(actual), expected);
    // Check original bytes too. The CLI can interleave a non-browser
    // DeferredToolPlaceholder between discovered MCP tool definitions.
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
  } finally {
    await provider.close();
  }
}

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
  const prompt = bytes.subarray(80393227, 80396491).toString();
  assert.equal(sha(prompt), '2597c12b93aa73dc9e25ddb04b42d99083c57624e60bac5f11dca72f87f2907b');
  const guidance = prompt.slice(prompt.indexOf('## Console log debugging'));
  assert.ok(guidance.startsWith('## Console log debugging'));
  const loading = bytes.subarray(89855462, 89856024).toString('utf16le');
  assert.ok(loading.startsWith('## Loading deferred tools') && loading.endsWith('Start with the core set:'));
  const core = bytes.subarray(79926211, 79926680).toString().split('\n\n')[0];
  assert.ok(core.startsWith('ToolSearch with query "select:'));
  const wireSha256 = sha(encode(tools, 'claude-in-chrome'));
  assert.equal(wireSha256, 'cd60a7d4dbe6ee68f52c989fb84c24f597bfe74234eeafe93650a67b3f81bdab');
  const omitted = ['file_upload', 'gif_creator', 'select_browser', 'switch_browser', 'upload_image'];
  const active = tools.filter(t => !omitted.includes(t.name));
  assert.equal(active.length, 15);
  const profiles = [];
  const capture = process.argv.includes('--wire');
  const observedWireSha256 = capture ? await checkWire(tools) : undefined;
  for (const deferred of [false, true]) {
    const wire = encode(active, 'claude-in-chrome', deferred);
    const canonicalSha256 = sha(wire);
    assert.equal(canonicalSha256, deferred
      ? 'a6064cce222e7742a0fb91f832555eaca2db5db7de6b5b2293c27ace23cb5fe7'
      : '6c414628d50b6c3f3f22f36bc20429fe69fc10e7066de4397c6759cd098a4cca');
    const aliasSha256 = capture ? await checkWire(active, omitted, deferred) : undefined;
    profiles.push({tools:active.length, deferred, canonicalBytes:Buffer.byteLength(wire), canonicalSha256, aliasSha256});
  }
  checkOrWrite('tools/computer-use/fixtures/browser-2.1.347.json', list + '\n');
  checkOrWrite('orchestrator/src/prompt/browser_instructions_347.txt', guidance);
  checkOrWrite('orchestrator/src/prompt/browser_search_347.txt', loading + '\n\n' + core);
  const implementation = readFileSync(new URL('../../crates/tools/computer-use/src/browser/protocol.rs', import.meta.url),'utf8');
  const messageKeys = ['MALFORMED_BATCH', 'MULTIPLE_TABS', 'NEED_TAB', 'HISTORY_TAB', 'CLEANUP', 'INLINE_ONLY'];
  for (const key of messageKeys) {
    const literal = implementation.split('const ' + key + ': &str =')[1]?.trimStart().match(/^"(?:[^"\\]|\\.)*"/)?.[0];
    assert.ok(literal, key);
    const value = JSON.parse(literal);
    assert.ok(bytes.includes(Buffer.from(value, 'utf8')) || bytes.includes(Buffer.from(value, 'utf16le')), key);
  }
  console.log(JSON.stringify({binarySha256, tools:tools.length, toolsJsonSha256:sha(list), wireSha256, observedWireSha256, profiles}));
} finally {
  rmSync(home, {recursive:true, force:true});
}
