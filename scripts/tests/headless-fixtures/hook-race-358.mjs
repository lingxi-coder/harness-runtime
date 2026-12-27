// Keep strict native stream comparison independent of this second assertion.
// A policy expectation is built only from verified native captures.
import assert from 'node:assert/strict';
import {sessionIdFor} from './capture.mjs';

function bytes(run) {
  return {
    frames: run.frames.map(frame => frame.contract),
    command: run.command.map(input => input.stable),
    receipt: run.receipt,
    providerResult: run.providerResult,
    hostReply: run.hostReply,
  };
}

function expected(fixture, native, denied) {
  const result = bytes(native);
  if (fixture.race === 'hook') return result;

  // The host replied first. LingXi always waits for the pending veto.
  const frames = result.frames;
  assert.equal(native.frames[4].kind, 'user/parent');
  assert.equal(native.frames[5].kind, 'system/hook_response');
  [frames[4], frames[5]] = [frames[5], frames[4]];
  if (fixture.approval === 'deny') return result;

  // A host approval cannot override a hook denial. Independently verify
  // the two native cases have the same hook and tool before using the
  // hook-first refusal as the expected receipt. Only rebind session_id.
  const session = sessionIdFor(fixture.id);
  const from = sessionIdFor('hook-358-race-hook-deny');
  const rebind = value => {
    const row = JSON.parse(value);
    assert.equal(row.session_id, from);
    row.session_id = session;
    return JSON.stringify(row);
  };
  assert.equal(denied.hostRequest, native.hostRequest, 'different tool prompt');
  assert.equal(denied.command.length, 1);
  assert.equal(rebind(denied.command[0].stable) + '\n', result.command[0], 'different hook input');
  assert.deepEqual(denied.sdk.map(frame => rebind(frame.contract)), frames.slice(3, 5), 'different hook pair');
  const refused = denied.frames.find(frame => frame.kind === 'user/parent');
  assert.equal(JSON.parse(refused.contract).tool_result_meta[0].refused_by, 'hook');
  frames[5] = rebind(refused.contract);
  const denialResult = rebind(denied.frames.at(-1).contract);
  const commonResult = text => Object.entries(JSON.parse(text))
    .filter(([key]) => key !== 'permission_denials' && key !== 'tool_calls');
  assert.deepEqual(commonResult(denialResult), commonResult(frames.at(-1)), 'unrelated result fields changed');
  frames[frames.length - 1] = denialResult;
  result.receipt = denied.receipt;
  result.providerResult = denied.providerResult;
  return result;
}

// Both reference runs must predict the same bytes independently. The
// strict comparison still reports the original differences and byte offsets.
export function permissionRaceReport(fixture, runs, denials) {
  const native = runs.slice(0, 2);
  const [first, second] = native.map((run, i) => expected(fixture, run, denials?.[i]));
  assert.deepEqual(first, second, 'native policy predictions disagree');
  if (runs.length === 2) return {id: fixture.id, referenceFrames: first.frames.length};
  const observed = bytes(runs[2]);
  const strict = bytes(native[0]);
  const changes = (a, b) => a.flatMap((value, i) => value === b[i] ? [] : [i]);
  assert.equal(observed.frames.length, first.frames.length);
  const policyDiff = changes(first.frames, observed.frames);
  const channels = ['command', 'receipt', 'providerResult', 'hostReply']
    .filter(key => JSON.stringify(first[key]) !== JSON.stringify(observed[key]));
  return {
    id: fixture.id,
    frames: first.frames.length,
    nativeDiff: changes(strict.frames, observed.frames),
    policyDiff,
    channelDifferences: channels,
    conforms: policyDiff.length === 0 && channels.length === 0,
  };
}
