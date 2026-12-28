// Read-only comparison. Never use differences from the candidate to derive
// normalization rules or silently discard frames from either reference.
import assert from 'node:assert/strict';
import {readFile, readdir} from 'node:fs/promises';
import {join, resolve} from 'node:path';
import {sessionIdFor, sha256} from './headless-fixtures/capture.mjs';
import {suite358, native358Sha256} from './headless-fixtures/agent-358-scenarios.mjs';
import {agentScheduling358, checkCloudOff358, localScheduling358, childRows358, frames358} from './headless-fixtures/agent-sdk-358.mjs';
import {compareSdk} from './headless-fixtures/agent-sdk-348.mjs';

import {hookFrames358} from './headless-fixtures/hooks-358.mjs';
import {hookPathFrames358} from './headless-fixtures/hook-sdk-358.mjs';
import {permissionRaceReport} from './headless-fixtures/hook-race-358.mjs';

const [root, ...args] = process.argv.slice(2);
assert.ok(root, 'Expected capture directory');
const {hooks, paths, scenarios, referenceOnly, label: candidateLabel, candidates, cloudOff, legacy} = suite358(args, 'compare');
const read = async file => JSON.parse(await readFile(file, 'utf8'));
if (!cloudOff) assert.equal((await readFile(join(root, 'native.sha256'), 'utf8')).trim(), native358Sha256);
const labels = cloudOff ? [] : ['native-a', 'native-b'];
const candidate = referenceOnly ? null : (await readFile(join(root, candidateLabel + '.sha256'), 'utf8')).trim();
if (!referenceOnly) {
  assert.match(candidate, /^[a-f0-9]{64}$/);
  assert.notEqual(candidate, native358Sha256);
  labels.push(...candidates);
}
async function messageBodies(dir, routes) {
  const path = join(dir, 'provider');
  const messages = [];
  for (const file of (await readdir(path)).filter(f => /^\d+\.meta\.json$/.test(f)).sort()) {
    const meta = await read(join(path, file));
    if (meta.method === 'HEAD' && meta.url === '/api/hello') continue;
    assert.equal(meta.method, 'POST');
    assert.equal(meta.fixtureResponse, routes[messages.length], 'request route');
    assert.ok(meta.responseWriteAttempted, 'provider response was never sent');
    messages.push(await readFile(join(path, file.replace('.meta.json', '.request-body.bin'))));
  }
  assert.equal(messages.length, routes.length);
  return messages;
}
async function load(fixture, label) {
  const dir = join(root, fixture.id, label);
  const observation = await read(join(dir, 'observation.json'));
  assert.equal(observation.exit.code, fixture.rejectAtStartup ? 1 : 0, label + ' exit');
  assert.equal(observation.timedOut, false);
  assert.equal(observation.resultCount, fixture.expectedResultCount ?? 1);
  const provider = await read(join(dir, 'provider.json'));
  assert.deepEqual(provider.unexpected, []);
  assert.equal(provider.messageCount, fixture.responses.length);
  assert.deepEqual(fixture.responseRoutes ? provider.routes.toSorted() : provider.routes,
    fixture.responses.map((_, i) => i), 'response routes');
  const stdout = await readFile(join(dir, 'stdout.bin'));
  assert.equal(sha256(stdout), observation.channels.stdout.sha256, 'stdout digest');
  const child = [];
  for (const entry of observation.sessions) {
    if (!entry.path.includes('/subagents/')) continue;
    assert.ok(!cloudOff, 'unexpected child transcript file');
    assert.ok(!entry.path.split('/').includes('..'));
    const bytes = await readFile(join(dir, 'sessions', entry.path));
    assert.equal(sha256(bytes), entry.sha256, 'child transcript digest');
    child.push(...childRows358(bytes, entry.path, fixture, label !== candidateLabel));
  }
  const bodies = await messageBodies(dir, provider.routes);
  let saved, transcript;
  if (paths || (cloudOff && !fixture.rejectAtStartup)) {
    const sid = sessionIdFor(fixture.id);
    const parent = observation.sessions.filter(e => e.path.endsWith('/' + sid + '.jsonl'));
    assert.equal(parent.length, 1, 'one durable parent transcript');
    const [entry] = parent;
    assert.ok(!entry.path.split('/').includes('..'));
    saved = await readFile(join(dir, 'sessions', entry.path));
    assert.equal(sha256(saved), entry.sha256, 'parent transcript digest');
    transcript = resolve(dir, 'state', entry.path);
  }
  if (cloudOff) {
    assert.equal(observation.permissionRequests, 0, 'unexpected permission request');
    const stderr = await readFile(join(dir, 'stderr.bin'));
    assert.equal(sha256(stderr), observation.channels.stderr.sha256, 'stderr digest');
    return checkCloudOff358(stdout, bodies, fixture, child, stderr, observation.argv, saved);
  }
  if (paths) {
    const stdin = await readFile(join(dir, 'stdin.bin'));
    assert.equal(sha256(stdin), observation.channels.stdin.sha256, 'stdin digest');
    return hookPathFrames358({
      stdin, saved,
      events: fixture.race ? await readFile(join(dir, 'events.jsonl')) : undefined,
      candidate: label === candidateLabel,
      stdout, records: await readFile(join(dir, 'hooks.jsonl')), bodies, fixture,
      transcript, argv: observation.argv, dir: resolve(dir),
    });
  }
  const scheduling = agentScheduling358(bodies[0], fixture, !legacy && label === candidateLabel);
  const hookRun = hooks
    ? hookFrames358(await readFile(join(dir, 'hooks.jsonl')), stdout, bodies, fixture) : {};
  return {scheduling, ...hookRun, frames: frames358(stdout, fixture, child, hookRun.sdk)};
}

const counts = {}, errors = [], races = [];
if (cloudOff) counts.cloudOff = {passed: 0, total: scenarios.length};
function compare(name, id, values, required = true) {
  const count = counts[name] ??= {matched: 0, total: 0};
  const equal = values.every(value => value === values[0]);
  count.total++;
  if (equal) count.matched++;
  else if (required) {
    const other = values.findIndex(v => v !== values[0]);
    const left = Buffer.from(values[0]), right = Buffer.from(values[other]);
    let byte = 0;
    while (byte < left.length && left[byte] === right[byte]) byte++;
    errors.push({name, id, label: labels[other], byte});
  }
  return equal;
}

for (const fixture of scenarios) {
  const runs = [];
  for (const label of labels) {
    try { runs.push(await load(fixture, label)); }
    catch (error) {
      errors.push({id: fixture.id, label, error: error.message.slice(0, 300)});
    }
  }
  if (runs.length !== labels.length) continue;
  if (cloudOff) {
    const before = errors.length;
    if (runs.length > 1) {
      for (const key of Object.keys(runs[0])) {
        compare('cloudOff.' + key, fixture.id, runs.map(run => run[key]));
      }
    }
    if (errors.length === before) counts.cloudOff.passed++;
    continue;
  }
  if (!paths) {
    compare('agentSchedulingBytes', fixture.id, runs.map(r => r.scheduling), legacy || referenceOnly);
    if (!legacy && !referenceOnly) compare('agentSchedulingLocalBytes', fixture.id,
      runs.map((r, i) => labels[i] === candidateLabel ? r.scheduling : localScheduling358(r.scheduling)));
  }
  if (runs[0].providerResult) compare('providerToolResult', fixture.id, runs.map(r => r.providerResult));
  if (runs[0].hostRequest) compare('hostRequest', fixture.id, runs.map(r => r.hostRequest));
  if (runs[0].hostCancel) compare('hostCancel', fixture.id, runs.map(r => r.hostCancel));
  if (runs[0].hostReply) compare('hostReply', fixture.id, runs.map(r => r.hostReply));
  if (runs[0].receipt) compare('sessionReceipt', fixture.id, runs.map(r => r.receipt));
  compareSdk(runs, fixture.id, compare);
  if (fixture.race) {
    races.push({fixture, runs});
    // compareSdk stops pairing by event when order diverges. Also report
    // every original position so a shifted tool receipt stays in the count.
    for (const [index] of runs[0].frames.entries()) {
      compare('raceRawFrameAtIndex', fixture.id, runs.map(r => r.frames[index].raw), false);
      compare('raceFrameAtIndexExceptGeneratedAndHostInit', fixture.id,
        runs.map(r => r.frames[index].contract), false);
    }
  }
  if (hooks || paths) for (const channel of ['command', 'sdk']) {
    for (const [i, frame] of runs[0][channel].entries()) {
      const values = runs.map(run => run[channel][i]);
      compare(channel + 'Raw', frame.kind, values.map(v => v.raw), false);
      compare(channel + 'ExceptGenerated', frame.kind, values.map(v => v.stable));
    }
  }
}
const denials = races.find(({fixture: f}) => f.race === 'hook' && f.path === 'deny')?.runs;
const policy = races.map(({fixture, runs}) => {
  try {
    const report = permissionRaceReport(fixture, runs, denials);
    if (report.conforms === false) errors.push({id: fixture.id, name: 'permissionPolicy'});
    return report;
  } catch (error) {
    errors.push({id: fixture.id, name: 'permissionPolicy', error: error.message.slice(0, 300)});
    return {id: fixture.id, conforms: false};
  }
});
console.log(JSON.stringify({native358Sha256: cloudOff ? null : native358Sha256,
  candidate, labels, counts, errors, ...(policy.length ? {policy} : {})}, null, 2));
if (errors.length) process.exitCode = 1;
