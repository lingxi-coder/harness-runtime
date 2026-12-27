// Match the established Agent probes, changing only isolation on the second
// pass. The fake account cannot launch cloud jobs. Keep workspaces outside Git
// so an unavailable remote cannot create a fallback worktree.
import assert from 'node:assert/strict';
import {parseArgs} from 'node:util';
import {agentProbes} from './agent-347.mjs';
import {hookPaths358, hookHost358, hookGrant358} from './hook-paths-358.mjs';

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

// Allow another build to use the same two references and workspace without
// overwriting an earlier candidate or mixing suites in the same capture.
export function suite358(args, mode) {
  const {values} = parseArgs({args, options: {
    hooks: {type: 'boolean'},
    'hook-paths': {type: 'boolean'},
    'hook-host': {type: 'boolean'},
    'hook-grant': {type: 'boolean'},
    'no-background': {type: 'boolean'},
    ...mode === 'compare' ? {'reference-only': {type: 'boolean'}} : {},
    ...mode !== 'native' ? {candidate: {type: 'string'}} : {},
  }});
  const hooks = !!values.hooks, disabled = !!values['no-background'];
  const suites = {'hook-paths': hookPaths358, 'hook-host': hookHost358, 'hook-grant': hookGrant358};
  const selected = Object.keys(suites).filter(key => values[key]);
  assert.ok(Number(hooks) + Number(disabled) + selected.length <= 1, 'Choose one suite');
  const referenceOnly = !!values['reference-only'];
  assert.ok(!referenceOnly || values.candidate === undefined, 'Reference-only has no candidate');
  const label = values.candidate ?? 'harness';
  assert.match(label, /^harness(?:-[a-z0-9]+)?$/);
  const scenarios = suites[selected[0]] ?? agent358Probes.filter(p => hooks ? p.id === 'agent-358-remote-foreground'
    : p.id.endsWith('-no-background') === disabled);
  return {hooks, paths: selected.length > 0, scenarios, label, referenceOnly};
}
