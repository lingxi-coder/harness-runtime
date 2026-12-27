// node scripts/tests/memory_workers_347_oracle.mjs /path/to/cli [--check|--refresh] [--selector|--worker-read]
// Interactive post-turn capture. All homes, transcripts, preferences, replies
// and the only writable test store are disposable. No real model is called.
import {memoryReference} from './headless-fixtures/memory-reference.mjs';
import assert from 'node:assert/strict';
import {execFile} from 'node:child_process';
import {createHash} from 'node:crypto';
import {existsSync, mkdirSync, mkdtempSync, readFileSync, realpathSync, rmSync,
  statSync, utimesSync, writeFileSync} from 'node:fs';
import {createServer} from 'node:http';
import {tmpdir} from 'node:os';
import {dirname, join, resolve} from 'node:path';
import {fileURLToPath} from 'node:url';
import {promisify} from 'node:util';
import {dummyApiKey, providerBody} from './headless-fixtures/loopback-provider.mjs';

const [path, mode = '--check', suite] = process.argv.slice(2);
assert(path && ['--check', '--refresh'].includes(mode));
assert(suite === undefined || suite === '--selector' || suite === '--worker-read');
const selector = suite === '--selector';
const workerRead = suite === '--worker-read';
const binary = resolve(path);
const hash = value => createHash('sha256').update(value).digest('hex');
const digest = value => ({bytes: Buffer.byteLength(value), sha256: hash(value)});
const fixtureName = selector ? 'memory_selector' : workerRead ? 'memory_worker_read' : 'memory_workers';
const {binarySha256, version, fixture} = memoryReference(binary, fixtureName);
if (suite) assert.equal(version, '2.1.358');
const driver = fileURLToPath(new URL('./headless-fixtures/memory-worker-pty.py', import.meta.url));
const root = mkdtempSync(join(realpathSync(tmpdir()), 'workers-'));
const mkdir = folder => { mkdirSync(folder, {recursive: true}); return folder; };
const save = (file, bytes, time) => {
  mkdir(dirname(file));
  writeFileSync(file, bytes);
  if (time !== undefined) utimesSync(file, time / 1000, time / 1000);
};
const standard = 'claude-sonnet-4-6';
const lean = 'claude-opus-5';
const first = 'I prefer a dark editor theme. Remember my preference for future conversations.';
const second = 'Please check the other editor preference now.';
const third = 'I usually use short command names.';
const again = [first, second];
const directory = '/fixture/memory';
const transcripts = '/fixture/transcripts';
// Future mtimes keep the native, whole-day age hint off without rewriting any reminder text.
const epoch = selector ? 4102444800000 : 1700000000000;
const id = i => '12345678-1234-4123-8567-' + String(123456789000 + i);
const extract = 'You are now acting as the memory extraction subagent.';
const dream = '# Dream: Memory Consolidation';
const text = m => typeof m.content === 'string' ? [m.content] :
  m.content.filter(b => b.type === 'text').map(b => b.text);
const tools = m => Array.isArray(m.content) ? m.content.filter(b => b.type === 'tool_result') : [];
const fileNames = ['alpha.md', 'β beta.md', '.hidden.md', '.hidden/sub.md', 'x/.hidden.md',
  'AGENTS.md', 'nested/MEMORY.md', 'MEMORY.md', 'upper.MD', 'plain.txt', 'a/b/c/d/e/topic.md',
  'sessions/x.md', 'sessions/sub/y.md', 'agents/note.md', 'skills/foo.md', 'team/t.md',
  'inner/sessions/x.md', 'node_modules/info.md', 'session-memory/ok.md'];
const inventory = fileNames.map((name, i) => [name,
  '---\ntype: project\nmetadata:\n  type: feedback\ndescription: Example ' + i + '\n---\nbody']);
const metadata = ['type: user\ndescription: Foo', 'metadata:\n  type: user\ntype: feedback\ndescription: new',
  'name: title-only', 'type: invalid\ndescription: false', 'type: feedback\ndescription: "a\\nb"',
  'type: project\ndescription: "  a&b <file>  "', 'type: project\ndescription: "' + 'x'.repeat(300) + '"',
  'type: project\ndescription: one\n' + '# comment\n'.repeat(29)]
  .map((head, i) => ['entry' + i + '.md', '---\n' + head + '\n---\nBody']);

// Each letter names the initial request we must actually observe per turn.
// Subsequent tool-result requests are checked separately.
const recallOptions = {extractOn: false, flag: null, action: 'main-read'};
const cases = workerRead ? [
  ['deny', 'ED', {rule: ['deny', 'Read']}],
  ['ask', 'ED', {rule: ['ask', 'Read']}],
  ['deny-path', 'ED', {rule: ['deny', 'Read(./notes/blocked.md)']}],
  ['ask-path', 'ED', {rule: ['ask', 'Read(./notes/blocked.md)']}],
  ['outside', 'ED', {action: 'outside', rule: ['deny', 'Read(./input.txt)']}],
  ['no-read', 'ED', {tools: 'Bash,Write,Edit'}],
] : selector ? [
  ['selector-standard', '- -', {...recallOptions, files: inventory, prompts: again,
    picks: [['alpha.md', 'inner/sessions/x.md', 'β beta.md'], ['AGENTS.md']]}],
  ['selector-lean', '-', {...recallOptions, model: lean, files: metadata,
    picks: [['entry5.md', 'entry3.md']]}],
  ['selector-single-word', '- -', {...recallOptions, prompts: ['hello', '你好世界'], files: inventory, picks: []}],
] : [
  ['stock', '-', {extractOn: false, flag: null}],
  ['standard', 'ED'], ['lean', 'ED', {model: lean}],
  ['custom', 'ED', {custom: true}],
  ['off', '-', {enabled: false, setting: true}],
  ['off-env', '-', {disabled: true}],
  ['sdk', '-', {sdk: true, setting: true}],
  ['interactive-sdk', 'E', {sdkEntry: true}],
  ['two-words', 'D', {prompts: ['One two']}],
  ['three-words', 'E', {prompts: ['This is useful'], flag: null}],
  ['cjk', '-', {prompts: ['请务必记住我喜欢深色风格'], flag: null}],
  ['cursor', '- E', {prompts: ['ok', first], flag: null}],
  ['cadence', '- E -', {prompts: [first, second, third], every: 2, flag: null}],
  ['main-write', 'D', {action: 'main-write'}],
  ['main-read', 'E', {action: 'main-read', flag: null}],
  ['inventory', 'E', {files: inventory, flag: null}],
  ['metadata', 'E', {files: metadata, flag: null}],
  ['top-200', 'E', {mass: 222, flag: null}],
  ['deny-write', '-', {rule: ['deny', 'Write']}],
  ['ask-write', '-', {rule: ['ask', 'Write']}],
  ['deny-edit', '-', {rule: ['deny', 'Edit']}],
  ['dream-off', 'E', {setting: false}],
  ['no-rollout', '-', {extractOn: false, flag: null, setting: true}],
  ['available', 'D', {extractOn: false, flag: {available: true}, setting: true}],
  ['available-off', '-', {extractOn: false, flag: {available: true}}],
  ['invalid', '-', {extractOn: false, flag: {enabled: 'true', available: 1}, setting: true}],
  ['four-sessions', '-', {extractOn: false, sessions: 4}],
  ['old-session', '-', {extractOn: false, hours: 36, stale: true}],
  ['one-session', 'D', {extractOn: false, flag: {enabled: true, minSessions: 1}, sessions: 1}],
  ['throttle', '- -', {extractOn: false, prompts: again, sessions: 3}],
  ['recent', '-', {extractOn: false, hours: 23}],
  ['expired', 'D', {extractOn: false, hours: 25}],
  ['held', '-', {extractOn: false, hours: 0.5, live: true, flag: {enabled: true, minHours: 0.01}}],
  ['abandoned', 'D', {extractOn: false, hours: 0.5, flag: {enabled: true, minHours: 0.01}}],
  ['expired-live', 'D', {extractOn: false, hours: 1.1, live: true, flag: {enabled: true, minHours: 0.01}}],
  ['extract-cap', 'E', {flag: null, action: 'cap'}],
  ['dream-cap', 'D', {extractOn: false, action: 'cap'}],
  ['extract-deny', 'E', {flag: null, action: 'deny'}],
  ['dream-deny', 'D', {extractOn: false, action: 'deny'}],
  ['shell-deny', 'E', {flag: null, action: 'shell-deny'}],
  ['background-deny', 'E', {flag: null, action: 'background-deny'}],
  ['extract-notice', 'E E', {flag: null, prompts: again, action: 'topic'}],
  ['extract-index', 'E E', {flag: null, prompts: again, action: 'index'}],
  ['extract-mixed', 'E E', {flag: null, prompts: again, action: 'mixed'}],
  ['dream-notice', 'D -', {extractOn: false, prompts: again, action: 'mixed'}],
  ['dream-prune', 'D -', {extractOn: false, prompts: again, action: 'prune'}],
  ['lean-extract-notice', 'E E', {model: lean, flag: null, prompts: again, action: 'topic'}],
  ['lean-dream-notice', 'D -', {model: lean, extractOn: false, prompts: again, action: 'topic'}],
  ['extract-over', 'E', {flag: null, action: 'over'}],
  ['dream-near', 'D', {extractOn: false, action: 'near'}],
  ['lean-extract-near', 'E', {model: lean, flag: null, action: 'near'}],
  ['lean-dream-over', 'D', {model: lean, extractOn: false, action: 'over'}],
  ['cache-off', '-', {cache: false}],
  ['flags-off', '-', {flagsOff: true}],
  ['legacy-cache', 'ED', {legacy: true}],
  ['cache-no-stamp', 'ED', {omitTimestamp: true}],
  ['truthy-object', 'E', {extractOn: {enabled: true}, flag: null}],
  ['truthy-string', 'E', {extractOn: 'false', flag: null}],
  ['falsy-number', '-', {extractOn: 0, flag: null}],
  ['zero-threshold', '-', {extractOn: false, sessions: 1, flag: {enabled: true, minSessions: 0}}],
  ['fractional', '-', {extractOn: false, sessions: 1, flag: {enabled: true, minSessions: 1.5}}],
  ['fractional-pass', 'D', {extractOn: false, sessions: 2, flag: {enabled: true, minSessions: 1.5}}],
  ['extract-api-error', 'E E', {flag: null, prompts: again, action: 'api-error'}],
  ['dream-api-error', 'D -', {extractOn: false, hours: 36, prompts: again, action: 'api-error'}],
];

const requestFor = (name, input) => ({tool: {name, input}});
function response(kind, ordinal, action, cwd, store) {
  if (kind === 'other') return {text: 'Editor theme'};
  if (kind === 'main') {
    if (ordinal === 0 && action === 'main-write')
      return requestFor('Write', {file_path: join(store, 'choice.md'), content: 'theme'});
    if (ordinal === 0 && action === 'main-read')
      return requestFor('Read', {file_path: join(cwd, 'input.txt')});
    return {text: 'Preference recorded.'};
  }
  if (action === 'cap') return requestFor('Read', {file_path: join(store, 'file.md')});
  if (ordinal === 0) {
    if (workerRead) return requestFor('Read', {
      file_path: action === 'outside' ? join(cwd, 'input.txt') : join(store, 'blocked.md'),
    });
    if (action === 'deny') return requestFor('Write', {file_path: join(cwd, 'outside.md'), content: 'fixture'});
    if (action === 'shell-deny') return requestFor('Bash', {command: 'echo fixture > probe.txt'});
    if (action === 'background-deny') return requestFor('Bash', {command: 'pwd', run_in_background: true});
    if (action === 'prune') return requestFor('Bash', {command: 'rm "' + join(store, 'file.md') + '"'});
    if (['index', 'mixed', 'near', 'over'].includes(action)) {
      const content = action === 'near' ? 'x\n'.repeat(160) : action === 'over' ? 'x\n'.repeat(201) : 'note';
      return requestFor('Write', {file_path: join(store, 'MEMORY.md'), content});
    }
  }
  if ((action === 'topic' && ordinal === 0) || (action === 'mixed' && ordinal === 1))
    return requestFor('Write', {file_path: join(store, 'a<1>&b.md'), content: 'topic'});
  return {text: 'Done.'};
}
async function capture([name, schedule, options = {}]) {
  const {extractOn = true, flag = {enabled: true}, setting = null, enabled = true,
    disabled = false, every = 1, model = standard, sdk = false, sdkEntry = false,
    custom = false, rule, prompts = [first], files = [], mass = 0, hours, live = false,
    sessions = 5, stale = false, action, cache = true, flagsOff = false,
    legacy = false, omitTimestamp = false} = options;
  const out = mkdir(join(root, name));
  const home = mkdir(join(out, 'home'));
  const cfg = mkdir(join(home, '.claude'));
  const cwd = mkdir(join(out, 'work'));
  const store = mkdir(join(cwd, 'notes'));
  const project = mkdir(join(cfg, 'projects', cwd.replace(/[^A-Za-z0-9]/g, '-')));
  const lock = join(store, '.consolidate-lock');
  const now = Date.now();
  if (hours) save(lock, live ? String(process.pid) : '0', now - hours * 3600000);
  for (let i = 0; i < sessions; i++) {
    const mtime = stale && i === sessions - 1 ? now - 48 * 3600000 : now - 15000 - i * 2000;
    save(join(project, id(i) + '.jsonl'), JSON.stringify({type: 'user', sessionId: id(i),
      message: {role: 'user', content: 'Fixture preference'}}) + '\n', mtime);
  }
  save(join(project, 'not-a-session.jsonl'), '{}\n', now);
  if (action === 'main-read' || action === 'outside') save(join(cwd, 'input.txt'), 'Fixture');
  if (workerRead) {
    save(join(store, 'blocked.md'), '---\ndescription: BLOCKED\n---\nprivate', epoch);
    save(join(store, 'open.md'), '---\ndescription: OPEN\n---\npublic', epoch + 1000);
  }
  if (action === 'cap' || action === 'prune') files.push(['file.md', 'Read me']);
  for (let i = 0; i < mass; i++) save(join(store, i + '.md'), 'body', epoch + i * 1000);
  files.forEach(([file, body], i) => save(join(store, file), body, epoch + i * 1000));
  const features = {};
  if (selector) features.tengu_moth_copse = true;
  if (extractOn !== false) features.tengu_passport_quail = extractOn;
  if (every !== 1) features.tengu_bramble_lintel = every;
  if (flag !== null) features.tengu_onyx_plover = flag;
  save(join(cfg, '.claude.json'), JSON.stringify({
    hasCompletedOnboarding: true, lastOnboardingVersion: version, numStartups: 23,
    hasAcknowledgedCostThreshold: true, customApiKeyResponses: {approved: [dummyApiKey.slice(-20)]},
    projects: {[cwd]: {hasTrustDialogAccepted: true, hasCompletedProjectOnboarding: true}},
    [legacy ? 'cachedGrowthBookFeatures' : 'cachedFeatureFlags']: features,
    ...(!omitTimestamp ? {cachedFeatureFlagsAt: now} : {}),
  }));
  const settings = {autoMemoryDirectory: store, autoMemoryEnabled: enabled};
  if (setting !== null) settings.autoDreamEnabled = setting;
  if (rule) settings.permissions = {[rule[0]]: [rule[1]]};
  const args = ['--model', model, '--strict-mcp-config', '--setting-sources', '',
    '--permission-mode', 'default', '--debug-file', join(out, 'debug.log'),
    '--settings', JSON.stringify(settings)];
  if (custom) args.push('--system-prompt', 'Test role.');
  if (options.tools) args.push('--tools', options.tools);
  if (action === 'main-write') args.push('--allowedTools', 'Write');
  if (action === 'main-read') args.push('--allowedTools', 'Read');
  const observed = [], counts = {main: 0, extract: 0, dream: 0, other: 0, selector: 0};
  const ready = options.picks?.map(() => Promise.withResolvers());
  const turns = schedule.split(' ');
  let parent = -1, completed = 0, current = '', settled = new Set();
  const caps = {extract: 5, dream: 50};
  const server = createServer(async (req, res) => {
    if (req.method !== 'POST' || !req.url.startsWith('/v1/messages')) {
      res.writeHead(404).end();
      return;
    }
    const chunks = [];
    for await (const chunk of req) chunks.push(chunk);
    const raw = Buffer.concat(chunks);
    const body = JSON.parse(raw);
    const messages = body.messages;
    const blocks = messages.flatMap(text);
    const kind = selector && body.system?.some(b => b.text.startsWith('You are selecting memories')) ? 'selector' :
      blocks.some(t => t.startsWith(extract)) ? 'extract' :
      blocks.some(t => t.startsWith(dream)) ? 'dream' : body.tools?.length ? 'main' : 'other';
    const n = counts[kind]++;
    const answer = kind === 'selector'
      ? {text: JSON.stringify({selected_memories: options.picks[n]})}
      : response(kind, n, action, cwd, store);
    if (selector && kind === 'main' && n !== 1 && ready[parent + 1]) {
      // A completed selector is collected only after a tool. Keep the first
      // main response pending until the side request has received its reply.
      await Promise.race([ready[parent + 1].promise, new Promise(resolve => setTimeout(resolve, 3000))]);
    }
    if (kind === 'main' && !answer.tool) {
      parent++;
      current = '';
      settled.clear();
    }
    if (kind === 'extract' || kind === 'dream') {
      const retry = action === 'api-error' && settled.has(kind);
      if (!retry && text(messages.at(-1)).some(t => t.startsWith(kind === 'extract' ? extract : dream)))
        current += kind === 'extract' ? 'E' : 'D';
      if (!answer.tool || (action === 'cap' && n + 1 === caps[kind])) settled.add(kind);
      if (action === 'api-error') {
        if (!retry) observed.push({kind, n, parent, raw, body});
        res.writeHead(400, {'content-type': 'application/json'});
        res.end(JSON.stringify({type: 'error', error: {type: 'invalid_request_error', message: 'Fixture error'}}));
        if (!retry) {
          save(join(out, 'done-' + parent), current);
          completed++;
        }
        return;
      }
      // A new topic is part of the next directive. Freeze its mtime before
      // the worker finishes so that every subsequent byte is reproducible.
      if (parent === 0 && !answer.tool && ['topic', 'mixed'].includes(action)) {
        utimesSync(join(store, 'a<1>&b.md'), epoch / 1000, epoch / 1000);
      }
    }
    observed.push({kind, n, parent, raw, body});
    const result = providerBody(body, answer, observed.length);
    res.writeHead(200, {'content-type': result.contentType, 'content-length': result.bytes.length});
    res.end(result.bytes);
    if (kind === 'selector' && ready[n]) setTimeout(ready[n].resolve, 80);
    if (parent >= 0 && completed === parent) {
      const wanted = turns[parent];
      if (wanted === '-' || (settled.size === wanted.length && current.length === wanted.length)) {
        save(join(out, 'done-' + parent), current || '-');
        completed++;
      }
    }
  });
  await new Promise(done => server.listen(0, '127.0.0.1', done));
  try {
    const command = sdk ? binary : '/usr/bin/python3';
    const params = sdk ? ['-p', first, '--output-format', 'json', ...args] :
      [driver, out, JSON.stringify(prompts), binary, ...args];
    const run = promisify(execFile)(command, params, {cwd, timeout: 40000 + prompts.length * 60000, env: {
      HOME: home, TMPDIR: out + '/', CLAUDE_CONFIG_DIR: cfg,
      SHELL: '/bin/zsh', TERM: 'xterm-256color', LANG: 'en_US.UTF-8', PATH: '/usr/bin:/bin',
      ANTHROPIC_API_KEY: dummyApiKey, ANTHROPIC_BASE_URL: 'http://127.0.0.1:' + server.address().port,
      CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC: '1', CLAUDE_CODE_GB_DISK_CACHE_WHEN_TELEMETRY_OFF: cache ? '1' : '0',
      ...(flagsOff ? {CLAUDE_CODE_DISABLE_FEATURE_FLAGS: '1'} : {}),
      DISABLE_AUTOUPDATER: '1', ENABLE_TOOL_SEARCH: 'false',
      ...(action === 'api-error' ? {CLAUDE_CODE_MAX_RETRIES: '0'} : {}),
      CLAUDE_CODE_MODEL_CAPABILITIES: '-total_tokens_reminder',
      ...(disabled ? {CLAUDE_CODE_DISABLE_AUTO_MEMORY: '1'} : {}),
      ...(sdkEntry ? {CLAUDE_CODE_ENTRYPOINT: 'sdk-cli'} : {}),
    }});
    run.child.stdin.end();
    await run;
    assert.equal(parent + 1, prompts.length, name);
    assert.equal(completed, turns.length, name);
    const portable = s => s.replaceAll(project, transcripts).replaceAll(store, directory);
    if (workerRead) {
      const results = ['extract', 'dream'].map(kind => {
        const requests = observed.filter(event => event.kind === kind);
        assert.equal(requests.length, 2, name + ' ' + kind);
        const {body, raw} = requests[1];
        const call = body.messages.at(-2).content.find(block => block.type === 'tool_use');
        const result = tools(body.messages.at(-1))[0];
        assert.equal(call.name, 'Read');
        assert.equal(result.tool_use_id, call.id);
        assert.equal(result.is_error, true);
        assert(raw.includes(JSON.stringify(result.content)));
        const normalize = s => portable(s).replaceAll(cwd, '/fixture/work');
        return {tool: call.name, advertised: body.tools.some(t => t.name === 'Read'),
          isError: result.is_error, content: normalize(result.content)};
      });
      assert.deepEqual(results[0], results[1], name);
      return {name, rule, tools: options.tools, ...results[0]};
    }
    if (selector) {
      const requests = observed.filter(event => event.kind === 'selector').map(({body, raw}) => {
        const system = body.system.at(-1);
        assert(raw.includes(JSON.stringify(system)));
        assert(raw.includes(JSON.stringify(body.messages)));
        assert(raw.includes(JSON.stringify(body.output_config.format)));
        assert.equal(system.cache_control.type, 'ephemeral');
        assert.equal(body.messages[0].content[0].cache_control.type, 'ephemeral');
        assert.equal(body.messages.at(-1).content[0].cache_control.type, 'ephemeral');
        assert(!body.temperature && !body.tools?.length);
        return {system: system.text, maxTokens: body.max_tokens, format: body.output_config.format,
          messages: body.messages.map(m => {
            assert.equal(text(m).length, 1);
            return {role: m.role, text: text(m)[0]};
          })};
      });
      assert.equal(requests.length, options.picks.length, name);
      const postTool = observed.find(event => event.kind === 'main' && event.n === 1);
      const rows = postTool.body.messages;
      const result = rows.flatMap(tools).at(-1);
      const system = rows.filter(m => m.role === 'system').flatMap(text)
        .find(t => t.startsWith('Retrieved for possible relevance'));
      assert(result && !result.is_error && postTool.raw.includes(JSON.stringify(result.content)));
      const marker = result.content.indexOf('\n\n<system-reminder>');
      let reminder;
      if (requests.length) {
        assert((marker >= 0) !== Boolean(system), name);
        if (system) assert(postTool.raw.includes(JSON.stringify(system)));
        reminder = {role: system ? 'system' : 'user', text: portable(system ?? result.content.slice(marker))};
      } else assert(marker === -1 && !system);
      return {name, model, prompts, files, picks: options.picks, requests, reminder};
    }
    const record = {name, model, features, cache, flagsOff, legacy, setting, enabled, disabled, sdk, sdkEntry, rule, hours,
      live, sessions, stale, prompts, files, mass, action, extraction: [], dreams: [], reminders: []};
    const events = prompts.map(() => []);
    let main;
    for (const {kind, parent: i, raw, body} of observed) {
      if (kind === 'other') continue;
      if (kind === 'main') {
        main = body;
        const reminders = body.messages.flatMap(m => text(m)
          .filter(t => t.includes('updated your memory directory:'))
          .map(t => ({role: m.role, text: portable(t)})));
        if (reminders.length) record.reminders.push(...reminders);
        continue;
      }
      const prefix = kind === 'extract' ? extract : dream;
      const last = body.messages.at(-1);
      const directive = text(last).find(t => t.startsWith(prefix));
      if (directive) {
        assert(raw.includes(JSON.stringify(directive)), name);
        for (const key of ['model', 'system', 'tools']) {
          assert.deepEqual(body[key], main[key], name + ' fork changed ' + key);
          assert(raw.includes(JSON.stringify(body[key])), name + ' serialized ' + key);
        }
        assert.equal(last.role, 'user');
        assert.equal(body.messages.at(-2).role, 'assistant');
        assert.equal(body.messages.flatMap(text).filter(t => t.startsWith(prefix)).length, 1);
        const value = portable(directive);
        if (kind === 'extract') {
          events[i].push('E');
          const count = Number(value.match(/most recent ~(\d+) messages/)[1]);
          record.extraction.push({turn: i, count, prompt: digest(value)});
        } else {
          events[i].push('D');
          const ids = value.split('Sessions since last consolidation (').at(-1)
            .split('\n').slice(1).map(s => s.slice(2));
          assert.deepEqual([...ids].sort(), Array.from({length: sessions}, (_, j) => id(j)));
          record.dreams.push({turn: i, ids, native: digest(value),
            host: digest(value.replaceAll('CLAUDE.md', 'LINGXI.md'))});
        }
      }
      const result = body.messages.flatMap(tools).at(-1);
      if (!directive && result && action?.endsWith('deny')) {
        assert(result.is_error && raw.includes(JSON.stringify(result.content)));
        record.denial = portable(result.content);
      }
      if (!directive && result && ['near', 'over'].includes(action)) {
        assert(!result.is_error);
        const marker = result.content.indexOf('\n\n<system-reminder>');
        const system = body.messages.filter(m => m.role === 'system').flatMap(text)
          .find(t => t.startsWith('PostToolUse:Write hook additional context: '));
        assert((marker >= 0) !== Boolean(system));
        record.indexNotice = {role: system ? 'system' : 'user', text: system ?? result.content.slice(marker)};
      }
    }
    assert.deepEqual(events.map(e => e.sort().join('') || '-'),
      turns.map(t => t.split('').sort().join('')), name);
    if (action === 'cap') {
      record.requests = counts.extract || counts.dream;
      assert.equal(record.requests, counts.extract ? caps.extract : caps.dream);
    }
    if (action === 'api-error') {
      const debug = readFileSync(join(out, 'debug.log'), 'utf8');
      const source = counts.extract ? 'extract_memories' : 'auto_dream';
      const completed = 'Forked agent [' + source + '] finished: 1 messages, types=[assistant]';
      record.apiErrorTurns = debug.split(completed).length - 1;
      assert.equal(record.apiErrorTurns, record.extraction.length + record.dreams.length);
      if (counts.dream) assert(debug.includes('[autoDream] completed'));
    }
    if (record.dreams.length) {
      assert.equal(readFileSync(lock, 'utf8'), readFileSync(join(out, 'pid'), 'utf8'));
    } else if (hours) {
      assert.equal(readFileSync(lock, 'utf8'), live ? String(process.pid) : '0');
      assert(Math.abs(statSync(lock).mtimeMs - (now - hours * 3600000)) < 2);
    } else assert(!existsSync(lock));
    if (name === 'throttle') assert(readFileSync(join(out, 'debug.log'), 'utf8').includes('scan throttle'));
    if (action?.endsWith('deny')) {
      assert(record.denial && !existsSync(join(cwd, 'outside.md')) && !existsSync(join(cwd, 'probe.txt')));
    }
    if (['near', 'over'].includes(action)) assert(record.indexNotice);
    if (['topic', 'index', 'mixed', 'prune'].includes(action)) assert.equal(record.reminders.length, 1, name);
    if (action === 'prune') assert(!existsSync(join(store, 'file.md')));
    return record;
  } catch (error) {
    throw new Error(name + ' ' + JSON.stringify(counts) + ' ' + (error.stderr || error.message).slice(-420));
  } finally {
    server.closeAllConnections();
    server.close();
  }
}

try {
  const records = [];
  const concurrency = workerRead ? 1 : 2;
  for (let i = 0; i < cases.length; i += concurrency) {
    const jobs = await Promise.allSettled(cases.slice(i, i + concurrency).map(capture));
    for (const job of jobs) {
      if (job.status === 'rejected') throw job.reason;
      records.push(job.value);
    }
  }
  const bytes = JSON.stringify({version, binarySha256, directory, transcripts, epoch, records}, null, 2) + '\n';
  assert(!bytes.includes(root));
  if (mode === '--refresh') writeFileSync(fixture, bytes);
  else assert.equal(hash(bytes), hash(readFileSync(fixture)));
  console.log('Claude Code', version, fixtureName.replaceAll('_', ' '),
    records.length, 'cases, SHA-256', hash(bytes));
} finally {
  rmSync(root, {recursive: true, force: true});
}
