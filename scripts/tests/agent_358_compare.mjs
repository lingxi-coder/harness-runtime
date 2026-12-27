// Read-only comparison. Never use differences from the candidate to derive
// normalization rules or silently discard frames from either reference.
import assert from 'node:assert/strict';
import {readFile} from 'node:fs/promises';
import {join} from 'node:path';
import {sha256} from './headless-fixtures/capture.mjs';
import {agent358Probes, native358Sha256} from './headless-fixtures/agent-358.mjs';
import {frames358} from './headless-fixtures/agent-sdk-358.mjs';
import {compareSdk} from './headless-fixtures/agent-sdk-348.mjs';

import {hookFrames358} from './headless-fixtures/hooks-358.mjs';

const [root, ...args] = process.argv.slice(2);
const hooks = args.includes('--hooks');
const flag = args.find(a => a !== '--hooks');
assert.ok(root && (!flag || flag === '--reference-only'), 'Expected capture directory [--reference-only]');
const read = async file => JSON.parse(await readFile(file, 'utf8'));
assert.equal((await readFile(join(root, 'native.sha256'), 'utf8')).trim(), native358Sha256);
const labels = ['native-a', 'native-b'];
const candidate = flag ? null : (await readFile(join(root, 'harness.sha256'), 'utf8')).trim();
if (!flag) {
  assert.match(candidate, /^[a-f0-9]{64}$/);
  assert.notEqual(candidate, native358Sha256);
  labels.push('harness');
}
async function load(fixture, label) {
  const dir = join(root, fixture.id, label);
  const observation = await read(join(dir, 'observation.json'));
  assert.equal(observation.exit.code, 0, label + ' exit');
  assert.equal(observation.timedOut, false);
  assert.equal(observation.resultCount, fixture.expectedResultCount ?? 1);
  const provider = await read(join(dir, 'provider.json'));
  assert.deepEqual(provider.unexpected, []);
  assert.equal(provider.messageCount, fixture.responses.length);
  assert.deepEqual(provider.routes.toSorted(), fixture.responses.map((_, i) => i), 'response routes');
  const stdout = await readFile(join(dir, 'stdout.bin'));
  assert.equal(sha256(stdout), observation.channels.stdout.sha256, 'stdout digest');
  if (hooks) {
    const records = await readFile(join(dir, 'hooks.jsonl'));
    const request = await readFile(join(dir, 'provider/000.request-body.bin'));
    return hookFrames358(records, stdout, request, fixture);
  }
  const child = [];
  for (const entry of observation.sessions) {
    if (!entry.path.includes('/subagents/')) continue;
    assert.ok(!entry.path.split('/').includes('..'));
    const bytes = await readFile(join(dir, 'sessions', entry.path));
    assert.equal(sha256(bytes), entry.sha256, 'child transcript digest');
    const lines = new TextDecoder('utf-8', {fatal: true}).decode(bytes).trimEnd().split('\n');
    for (const row of lines.map(JSON.parse)) {
      if (['user', 'assistant'].includes(row.type)) child.push(row);
    }
  }
  return {frames: frames358(stdout, fixture, child)};
}

const counts = {}, errors = [];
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

for (const fixture of agent358Probes) {
  if (hooks && fixture.id !== 'agent-358-remote-foreground') continue;
  const runs = [];
  for (const label of labels) {
    try { runs.push(await load(fixture, label)); }
    catch (error) {
      errors.push({id: fixture.id, label, error: error.message.slice(0, 300)});
    }
  }
  if (runs.length !== labels.length) continue;
  if (!hooks) compareSdk(runs, fixture.id, compare);
  else for (const channel of ['command', 'sdk']) {
    for (const [i, frame] of runs[0][channel].entries()) {
      const values = runs.map(run => run[channel][i]);
      compare(channel + 'Raw', frame.kind, values.map(v => v.raw), false);
      compare(channel + 'ExceptGenerated', frame.kind, values.map(v => v.stable));
    }
  }
}
console.log(JSON.stringify({native358Sha256, candidate, labels, counts, errors}, null, 2));
if (errors.length) process.exitCode = 1;
