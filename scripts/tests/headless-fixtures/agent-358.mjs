// Match the established Agent probes, changing only isolation on the second
// pass. The fake account cannot launch cloud jobs. Keep workspaces outside Git
// so an unavailable remote cannot create a fallback worktree.
import {agentProbes} from './agent-347.mjs';

export const native358Sha256 = '3d2258f595959d3fc8034b80c91dde095774637dbaddc791b21f5013c35e1763';

export const agent358Probes = ['foreground', 'background', 'default-background', 'role-denied']
  .flatMap(name => [false, true].map(remote => {
    const probe = structuredClone(agentProbes.find(p => p.id === 'probe-agent-347-' + name));
    probe.id = 'agent-358-' + (remote ? 'remote-' : '') + name;
    if (remote) probe.responses[0].tool.input.isolation = 'remote';
    probe.env = {CLAUDE_CODE_DISABLE_FEATURE_FLAGS: '1', CLAUDE_CODE_DISABLE_AUTO_MEMORY: '1'};
    return probe;
  }));
