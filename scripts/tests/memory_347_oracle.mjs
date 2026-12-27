// node scripts/tests/memory_347_oracle.mjs /absolute/path/to/cli [--refresh]
// Only the pinned CLI, a disposable home and the loopback fixture provider.
// No real account, model service, project files or user settings are involved.
import {memoryReference} from './headless-fixtures/memory-reference.mjs';
import assert from 'node:assert/strict';
import {execFile} from 'node:child_process';
import {createHash} from 'node:crypto';
import {mkdir, mkdtemp, readFile, realpath, rm, utimes, writeFile} from 'node:fs/promises';
import {tmpdir} from 'node:os';
import {dirname, join, resolve} from 'node:path';
import {promisify} from 'node:util';
import {dummyApiKey, startProvider} from './headless-fixtures/loopback-provider.mjs';

const [executable, mode] = process.argv.slice(2);
assert(executable && [undefined, '--check', '--refresh'].includes(mode));
const binary = resolve(executable);
const hash = data => createHash('sha256').update(data).digest('hex');
const {binarySha256, version, fixture} = memoryReference(binary, 'memory');
const inputs = JSON.parse(await readFile(new URL(
  '../../crates/memory/tests/fixtures/memory_storage_2_1_319.json', import.meta.url)));
const canonical = '/fixture/记忆 🧠/memdir';
const output = {version, binarySha256, canonical, prompts: [], indices: [], reads: [], writes: [], agents: []};
const digest = text => ({bytes: Buffer.byteLength(text), sha256: hash(text)});
const root = await mkdtemp(join(await realpath(tmpdir()), 'memory-'));
const home = join(root, 'home');
const cwd = join(root, 'work');
const store = join(cwd, '记忆 🧠', 'memdir');
const index = join(store, 'MEMORY.md');
const standard = 'claude-sonnet-4-6';
const lean = 'claude-opus-5';
const provider = await startProvider();
let ordinal = 0;

async function capture({model = standard, enabled = true, env, flags = [], tool, directory = store, session} = {}) {
  const folder = join(root, String(ordinal++));
  const responses = [...(tool ? [{tool}] : []), {text: 'ok'}];
  const state = provider.begin({responses}, folder);
  const settings = {autoMemoryDirectory: directory, autoMemoryEnabled: enabled};
  const run = promisify(execFile)(binary, [
    '-p', 'Check the editor preference.', '--model', model, '--output-format', 'json',
    '--strict-mcp-config', '--setting-sources', session ? 'project' : '',
    ...(session ? (session === 'resume' ? ['--continue'] : []) : ['--no-session-persistence']),
    '--settings', JSON.stringify(settings), ...flags, ...(tool ? ['--allowedTools', tool.name] : []),
  ], {cwd, timeout: 30000, env: {
    HOME: home, TMPDIR: root + '/', PATH: '/usr/bin:/bin', SHELL: '/bin/zsh',
    CLAUDE_CONFIG_DIR: join(home, '.claude'), ANTHROPIC_API_KEY: dummyApiKey,
    ANTHROPIC_BASE_URL: provider.baseUrl, CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC: '1',
    DISABLE_AUTOUPDATER: '1', ENABLE_TOOL_SEARCH: 'false',
    // Isolate the tool's own text from the unrelated token counter.
    CLAUDE_CODE_MODEL_CAPABILITIES: '-total_tokens_reminder', ...env,
  }});
  run.child.stdin.end();
  await run;
  await provider.settle();
  assert.deepEqual(state.unexpected, []);
  assert.equal(state.messageCount, responses.length);
  return Promise.all(state.requests.filter(r => r.method === 'POST').map(async r => {
    const raw = await readFile(join(folder, 'provider', String(r.ordinal).padStart(3, '0') + '.request-body.bin'));
    const body = JSON.parse(raw);
    const blocks = body.messages.flatMap(m => m.content);
    const text = blocks.filter(b => b.type === 'text').map(b => b.text);
    const result = blocks.find(b => b.type === 'tool_result');
    if (result) {
      assert(!result.is_error);
      assert(raw.includes(JSON.stringify(result.content)));
    }
    const systemRows = body.messages.filter(m => m.role === 'system').flatMap(m => m.content);
    return {raw, system: body.system.map(b => b.text), tools: body.tools.map(t => t.name),
      systemRows, text, result: result?.content};
  }));
}

function memorySection({raw, system}) {
  const sections = system.flatMap(s => {
    const match = /\n\n(# (?:auto memory|Memory)\n[\s\S]*?)\n\n# Environment\n/.exec(s);
    return match ? [match[1]] : [];
  });
  assert(sections.length <= 1);
  if (!sections.length) return null;
  const [source] = sections;
  assert(source.includes('`' + store + '/`'));
  assert(raw.includes(JSON.stringify(source).slice(1, -1)));
  // The path varies per capture. Keep its separator, every LF and all prose.
  const portable = source.replace(store, canonical);
  return {native: digest(portable), host: digest(portable
    .replaceAll('CLAUDE.md', 'LINGXI.md').replaceAll('Claude Code', 'LingXi'))};
}

function indexBlock({raw, text}) {
  const blocks = text.filter(line => line.includes(" (user's auto-memory, persists across conversations):"));
  assert(blocks.length <= 1);
  if (!blocks.length) return null;
  const [block] = blocks;
  assert(raw.includes(JSON.stringify(block)));
  assert(block.includes(index));
  return digest(block.replace(store, canonical));
}

try {
  await Promise.all([mkdir(home), mkdir(store, {recursive: true})]);
  await writeFile(index, 'editor preference');
  for (const [name, model, enabled, env, flags] of [
    ['standard', standard, true], ['lean', lean, true], ['sonnet', 'claude-sonnet-5-5', true],
    ['rewrite', lean, true, {CLAUDE_CODE_MODEL_CAPABILITIES: 'lean_prompt,temporal_hare'}],
    ['disabled', standard, false], ['kill', standard, true, {CLAUDE_CODE_DISABLE_AUTO_MEMORY: '1'}],
    ['force', standard, false, {CLAUDE_CODE_DISABLE_AUTO_MEMORY: '0'}],
    ['bare', standard, true, {}, ['--bare']],
  ]) {
    const [request] = await capture({model, enabled, env, flags});
    const section = memorySection(request);
    const body = indexBlock(request);
    assert.equal(Boolean(section), Boolean(body), name);
    output.prompts.push({name, model, enabled, disable: env?.CLAUDE_CODE_DISABLE_AUTO_MEMORY ?? null,
      section, index: body});
  }
  // Reuse only historical INPUTS. All expected bytes come from this release.
  const indices = ['index_cases', 'loaded_index_cases', 'index_frontmatter_cases']
    .flatMap(group => inputs[group].map(({name, input}, i) => ({name, input, source: {group, i}})));
  for (const [name, input] of Object.entries({
    'comment-block': 'before\n\n<!-- note -->\n\nafter',
    'comment-residue': 'a\n<!-- first -->also<!-- second -->\n\nb',
    'comment-paragraph': 'a\n <!-- inline -->\nmore',
    'comment-heading': '# heading\n <!-- omit -->\n\nnext',
    'comment-code': 'a\n```md\n<!-- note -->\n```\nend',
    'post-sanitize-trim': '\u200b   rules  \u200b',
    'only-hidden': '\u200b', 'literal-import': '@topic.md\nlist',
    'unicode-tags': inputs.sanitize_cases.map(({input}, i) => 'case' + i + ' ' + input + ';').join('\n'),
  })) indices.push({name, input, source: {text: input}});
  if (version === '2.1.358') {
    for (const [name, input] of [
      ['quoted-lines', 'A\n> Yes\n>> two\n>nospace\n>\n> \n>\tB\n > outer\n> > C\n>  D\n\nend'],
      ['quoted-start', ' > > > test\n>> test\n>  text'],
      ['hidden-space', '\u200b   \u200b'],
      ['quoted-tags', '\u200b    a\n\n <system-reminder>hello</system-reminder>\n\rX\r\nlast   \u200b'],
    ]) indices.push({name, input, source: {text: input}});
  }
  for (const size of [4194304, 4194305]) {
    indices.push({name: 'size-' + size, input: 'x'.repeat(size), source: {size}});
  }
  for (const {name, input, source} of indices) {
    await writeFile(index, input);
    const [request] = await capture();
    assert(memorySection(request), name);
    output.indices.push({name, source, expected: indexBlock(request)});
  }
  await writeFile(index, 'editor preference');
  for (const [path, days, text, range = {}, enabled = true] of [
    ['fresh.md', 1, 'one\ntwo\n'], ['old.md', 2, 'one\ntwo\n'],
    ['nested/notes.txt', 7, 'a\n🧠\nb', {offset: 2, limit: 1}],
    ['empty.md', 5, ''], ['short.md', 5, 'line', {offset: 50}],
    ['blank.md', 7, 'line\n\nlast', {offset: 2, limit: 1}],
    ['../memdir-other/topic.md', 4, 'outside'], ['off.md', 7, 'off', {}, false],
    ['MEMORY.md', 10, '# topic\n'],
  ]) {
    const file_path = join(store, path);
    await mkdir(dirname(file_path), {recursive: true});
    await writeFile(file_path, text);
    const time = new Date(Date.now() - (days + 0.5) * 86400000);
    await utimes(file_path, time, time);
    const [, reply] = await capture({enabled, tool: {name: 'Read', input: {file_path, ...range}}});
    assert.equal(typeof reply.result, 'string');
    output.reads.push({path, days, text, range, enabled, expected: reply.result});
  }
  for (const [unit, count, path = 'MEMORY.md', model = standard, name = 'Write'] of [
    ['x\n', 159], ['x\n', 160], ['x\n', 200], ['x\n', 201],
    ['x', 19999], ['x', 20000], ['😀', 12501], ['x\n', 201, 'topic.md'],
    ['x\n', 160, 'MEMORY.md', lean], ['x\n', 201, 'MEMORY.md', standard, 'Edit'],
  ]) {
    const directory = join(cwd, 'write-' + ordinal);
    await mkdir(directory);
    const file_path = join(directory, path);
    const content = unit.repeat(count);
    const input = name === 'Write' ? {file_path, content} : {file_path, old_string: 'seed', new_string: content};
    if (name === 'Edit') await writeFile(file_path, 'seed');
    const [, reply] = await capture({directory, model, tool: {name, input}});
    assert.equal(await readFile(file_path, 'utf8'), content);
    const start = reply.result.indexOf('\n\n<system-reminder>');
    const notice = start === -1 ? null : reply.result.slice(start);
    const label = 'PostToolUse:' + name + ' hook additional context: ';
    if (notice) assert(notice.startsWith('\n\n<system-reminder>\n' + label));
    const system = reply.systemRows.find(block => block.text?.startsWith(label))?.text ?? null;
    assert.equal(reply.text.filter(block => block.includes(label)).length, system ? 1 : 0);
    assert.equal(Boolean(system), model === lean);
    output.writes.push({unit, count, path, name, model, notice, system});
  }
  // --agent selects a role for the main request. No child model runs.
  await writeFile(index, 'editor preference');
  for (const [scope, unit, options = {}] of [
    ['user', null], ['project', ' \t\n'], ['local', 'plain 🧠'],
    ['user', '---\ntitle: example\n---\n\n<!-- keep -->\n# Sample 🧠\n\n'],
    ['project', '\u200b  note\n<system-reminder>tag</system-reminder>\n'],
    ['local', 'x\n', {count: 205}], ['user', 'x', {count: 25001}],
    ['user', 'x', {count: 4194305}], ['user', 'a', {count: 24999, tail: '🧠'}],
    ['local', '\u200b'], ['project', [65, 255, 66]],
    ['project', 'namespaced', {agent: 'plug:Case_A-1.2'}],
    ['project', 'unicode', {agent: 'café hello 🧠'}],
    ['local', 'lean', {model: lean}], ['user', 'off', {enabled: false}],
    ['user', 'no write', {denied: ['Write']}],
    ['local', 'custom', {custom: 'CUSTOM'}], ['user', 'append', {append: 'ADDITIONAL'}],
  ]) {
    const {agent = 'fixture', count = 1, tail, model = standard, enabled = true, denied = [], custom, append} = options;
    const config = scope === 'user' ? join(home, '.claude') : join(cwd, '.claude');
    const directory = join(config, scope === 'local' ? 'agent-memory-local' : 'agent-memory',
      agent.replace(/[^A-Za-z0-9_-]/g, '-'));
    if (unit !== null) {
      await mkdir(directory, {recursive: true});
      await writeFile(join(directory, 'MEMORY.md'),
        Array.isArray(unit) ? Buffer.from(unit) : unit.repeat(count) + (tail ?? ''));
    }
    const def = {[agent]: {description: 'Fixture', prompt: 'You are the fixture.',
      tools: ['Read'], disallowedTools: denied, memory: scope}};
    const flags = ['--agents', JSON.stringify(def), '--agent', agent];
    if (custom) flags.push('--system-prompt', custom);
    if (append) flags.push('--append-system-prompt', append);
    const [request] = await capture({model, enabled, flags});
    const source = request.system.at(-1);
    assert(request.raw.includes(JSON.stringify(source)));
    assert.equal(source.includes('# Persistent Agent Memory\n'), enabled && !custom);
    if (enabled && !custom) assert(source.includes(directory + '/'));
    const portable = source.replace(config, '/fixture/config');
    output.agents.push({scope, unit, count, tail, agent, model, enabled, denied, custom, append,
      tools: request.tools, native: digest(portable),
      host: digest(portable.replaceAll('CLAUDE.md', 'LINGXI.md').replaceAll('Claude Code', 'LingXi'))});
  }
  if (version === '2.1.358') {
    // A single durable announcement can produce separate instructions and
    // auto-memory blocks. Include the final newline inserted at a user seam.
    output.sessions = [];
    for (const model of [standard, lean]) {
      const turns = [];
      for (const [project, memory] of [
        ['first project', 'first index'], ['first project', 'second index'],
        ['changed project', 'third index'], ['changed project', ''], ['changed project', ''],
        ['changed project', 'fourth index'],
      ]) {
        await writeFile(join(cwd, 'CLAUDE.md'), project);
        await writeFile(index, memory);
        const [{raw}] = await capture({model, session: turns.length ? 'resume' : 'start'});
        const {messages} = JSON.parse(raw);
        assert.equal(messages.filter(m => m.role === 'assistant').length, turns.length);
        const latest = messages.slice(messages.findLastIndex(m => m.role === 'assistant') + 1);
        const blocks = latest.flatMap(m => m.content.filter(b => b.text?.includes(cwd + '/CLAUDE.md')
          || b.text?.includes(index)).map(b => {
          assert(raw.includes(JSON.stringify(b.text)));
          assert.equal(m.role, 'user');
          return digest(b.text.replaceAll(cwd, '/fixture'));
        }));
        assert.equal(blocks.length, [2, 1, 2, 1, 0, 1][turns.length]);
        turns.push({project, memory, blocks});
      }
      output.sessions.push({model, turns});
    }
  }
  const bytes = JSON.stringify(output, null, 2) + '\n';
  if (mode === '--refresh') await writeFile(fixture, bytes);
  else assert.equal(await readFile(fixture, 'utf8'), bytes);
  console.log('Claude Code', version, 'memory captures match:', ordinal, 'cases, SHA-256', hash(bytes));
} finally {
  await provider.close();
  await rm(root, {recursive: true, force: true});
}
