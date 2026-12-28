// Match the established Agent probes, changing only isolation on the second
// pass. The fake account cannot launch cloud jobs. Keep workspaces outside Git
// so an unavailable remote cannot create a fallback worktree.
import assert from 'node:assert/strict';
import {parseArgs} from 'node:util';
import {agentProbes} from './agent-347.mjs';
import {hookPaths358, hookHost358, hookGrant358, hookRace358} from './hook-paths-358.mjs';

export const native358Sha256 = '3d2258f595959d3fc8034b80c91dde095774637dbaddc791b21f5013c35e1763';

export const agent358Probes = ['foreground', 'background', 'default-background', 'role-denied', 'no-background']
  .flatMap(name => [false, true].map(remote => {
    const probe = structuredClone(agentProbes.find(p => p.id === 'probe-agent-347-' + name));
    probe.id = 'agent-358-' + (remote ? 'remote-' : '') + name;
    if (remote) probe.responses[0].tool.input.isolation = 'remote';
    probe.env = {...probe.env, CLAUDE_CODE_DISABLE_FEATURE_FLAGS: '1',
      CLAUDE_CODE_DISABLE_AUTO_MEMORY: '1', LINGXI_DISABLE_AUTO_MEMORY: '1'};
    return probe;
  }));

// Negative tests for LingXi only. Do not run these requests against Claude's
// cloud service. A rejected tool has just the parent and its continuation.
// A rejected main role must stop before the very first model request.
const cloudOffProbes = ['foreground', 'background', 'definition', 'alias', 'main'].map(name => {
  const base = structuredClone(agent358Probes.find(p => p.id === 'agent-358-foreground'));
  base.id = 'agent-358-cloud-off-' + name;
  base.responses.splice(1, 1);
  base.outcome = 'error';
  const input = base.responses[0].tool.input;
  if (['definition', 'alias', 'main'].includes(name)) {
    input.subagent_type = 'offline-cloud-role';
    base.flags.push('--agents', JSON.stringify({
      [input.subagent_type]: {description: 'Unavailable role', prompt: 'No execution.', isolation: 'remote'},
      ...(name === 'alias' ? {offline_cloud_role: {description: 'Local alias', prompt: 'Local only.'}} : {}),
    }));
    if (name === 'main') {
      base.flags.push('--agent', input.subagent_type);
      base.responses = [];
      base.expectedResultCount = 0;
      base.rejectAtStartup = true;
    }
  } else {
    input.isolation = 'remote';
    input.run_in_background = name === 'background';
    if (name === 'background') base.tools = 'default';
  }
  return base;
});

// Allow another build to use the same two references and workspace without
// overwriting an earlier candidate or mixing suites in the same capture.
export function suite358(args, mode) {
  const {values} = parseArgs({args, options: {
    hooks: {type: 'boolean'},
    'hook-paths': {type: 'boolean'},
    'hook-host': {type: 'boolean'},
    'hook-race': {type: 'boolean'},
    'hook-grant': {type: 'boolean'},
    'no-background': {type: 'boolean'},
    'cloud-off': {type: 'boolean'},
    repeat: {type: 'boolean'},
    'legacy-remote': {type: 'boolean'},
    ...mode === 'compare' ? {'reference-only': {type: 'boolean'}} : {},
    ...mode !== 'native' ? {candidate: {type: 'string'}} : {},
  }});
  const hooks = !!values.hooks, disabled = !!values['no-background'];
  const suites = {'hook-paths': hookPaths358, 'hook-host': hookHost358, 'hook-grant': hookGrant358, 'hook-race': hookRace358};
  const selected = Object.keys(suites).filter(key => values[key]);
  const cloudOff = !!values['cloud-off'], legacy = !!values['legacy-remote'];
  assert.ok(!values.repeat || cloudOff, 'Repeat requires the cloud-off suite');
  assert.ok(Number(hooks) + Number(disabled) + selected.length + Number(cloudOff) <= 1, 'Choose one suite');
  assert.ok(!legacy || (!cloudOff && !selected.length), 'Legacy option is for archived Agent captures');
  const referenceOnly = !!values['reference-only'];
  assert.ok(!cloudOff || (mode !== 'native' && !referenceOnly), 'Cloud-off checks require the local candidate');
  assert.ok(!referenceOnly || values.candidate === undefined, 'Reference-only has no candidate');
  const label = values.candidate ?? 'harness';
  assert.match(label, /^harness(?:-[a-z0-9]+)?$/);
  const foreground = legacy ? 'agent-358-remote-foreground' : 'agent-358-foreground';
  const scenarios = cloudOff ? cloudOffProbes : suites[selected[0]] ?? agent358Probes.filter(p =>
    hooks ? p.id === foreground : (legacy || !p.responses[0].tool.input.isolation)
      && p.id.endsWith('-no-background') === disabled);
  const candidates = values.repeat ? [label, label + '-repeat'] : [label];
  return {hooks, paths: selected.length > 0, scenarios, label, candidates, referenceOnly, cloudOff, legacy};
}
