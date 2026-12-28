import assert from 'node:assert/strict';
import {spawnSync} from 'node:child_process';
import {mkdir, mkdtemp, rm, writeFile} from 'node:fs/promises';
import {tmpdir} from 'node:os';
import path from 'node:path';
import test from 'node:test';
import {fixtures} from './headless-fixtures/matrix.mjs';
import {sha256} from './headless-fixtures/capture.mjs';
import baseline from '../../docs/parity/headless-native-baseline-2.1.358.json' with {type: 'json'};

async function setup(t, candidate = 'native', scenario = 'print-text') {
  const root = await mkdtemp(path.join(tmpdir(), 'replay-'));
  t.after(() => rm(root, {recursive: true, force: true}));
  const fixture = {...fixtures.find(f => f.id === scenario), providerDelayMs: 0, startupSettleMs: 0};
  const id = fixture.id;
  const row = {fixture: id, entries: []};
  const report = {
    baseline, fixtureIds: [id], nativeNativeCompletedBeforeHarness: true,
    protocolContext: {nativeRepetitions: 2, startupSettleMs: 0, providerDelayMs: 0},
    captures: {}, nativeNative: [row], nativeHarness: [row], verdict: {harnessInvoked: true},
  };
  const digest = data => ({bytes: Buffer.byteLength(data), sha256: sha256(data)});
  const exit = {code: 0, signal: null};
  for (const label of ['native-a', 'native-b', 'harness']) {
    const key = id + '/' + label;
    const folder = path.join(root, key, 'processes/0');
    await mkdir(folder, {recursive: true});
    const channels = {};
    for (const [channel, data] of Object.entries({stdin: '', stdout: fixture.format === 'stream-json' ? '{}\n' : label === 'harness' ? candidate : 'native', stderr: ''})) {
      channels[channel] = digest(data);
      await writeFile(path.join(folder, channel + '.bin'), data);
    }
    await writeFile(path.join(folder, 'exit.json'), JSON.stringify(exit));
    const receipt = {fixture: id, fixtureSha256: sha256(JSON.stringify(fixture)), label, validation: true,
      workspaceFiles: {'permission-marker.txt': null}, observations: [{exit, channels, sessions: []}]};
    report.captures[key] = receipt;
    await writeFile(path.join(root, key, 'receipt.json'), JSON.stringify(receipt));
  }
  await writeFile(path.join(root, 'report.json'), JSON.stringify(report));
  const run = () => spawnSync(process.execPath, [path.join(import.meta.dirname, 'headless_native_differential.mjs'),
    '--baseline', path.resolve(import.meta.dirname, '../../docs/parity/headless-native-baseline-2.1.358.json'),
    '--compare-existing', root], {encoding: 'utf8'});
  return {run, stdout: path.join(root, id, 'harness/processes/0/stdout.bin')};
}

test('stable native controls cannot mask a candidate mismatch', async t => {
  const {run} = await setup(t, 'different');
  const result = run();
  assert.equal(result.status, 1);
  const report = JSON.parse(result.stdout);
  assert.equal(report.verdict.nativeStable, true);
  assert.equal(report.nativeHarness[0].equal, false);
  assert.equal(report.verdict.parityEstablished, false);
});

test('matching partial matrix is still incomplete', async t => {
  const {run} = await setup(t);
  const result = run();
  assert.equal(result.status, 1);
  const report = JSON.parse(result.stdout);
  assert.equal(report.nativeHarness[0].equal, true);
  assert.equal(report.verdict.fullMatrixSelected, false);
  assert.equal(report.verdict.parityEstablished, false);
});

test('changed or missing candidate bytes invalidate the receipt', async t => {
  const {run, stdout} = await setup(t, 'before');
  await writeFile(stdout, 'native');
  assert.match(run().stderr, /Missing or changed capture/);
  await rm(stdout);
  assert.match(run().stderr, /Missing or changed capture/);
});

test('a write after a recorded refusal fails replay even if both hosts were changed', async t => {
  const {run, stdout} = await setup(t, 'native', 'permission-deny-none');
  assert.equal(JSON.parse(run().stdout).nativeHarness[0].equal, true);
  for (const label of ['native-a', 'native-b', 'harness']) {
    const folder = path.resolve(stdout, '../../../../', label, 'workspace');
    await mkdir(folder);
    await writeFile(path.join(folder, 'permission-marker.txt.bin'), 'changed');
  }
  assert.match(run().stderr, /Unexpected workspace write/);
});
