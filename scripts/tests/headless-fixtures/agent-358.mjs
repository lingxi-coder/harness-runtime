import {agent348Probes} from './agent-348.mjs';

// Keep the original receipts reproducible. Exercise the child tool pool,
// not just the parent's definitions. The mock child never invokes the tools.
function child(name, base, overrides) {
  const fixture = agent348Probes.find(p => p.id === 'probe-agent-347-' + base);
  if (fixture?.outcome !== 'foreground') throw new Error('Invalid Agent fixture ' + base);
  return {...fixture, id: 'probe-agent-358-' + name, ...overrides};
}

const search = {tools: 'Agent,Bash,Read,Grep,Glob'};
export const child358Probes = [
  child('search-explore', 'explore', search),
  child('search-plan', 'plan', search),
  child('search-foreground', 'foreground', search),
  child('git-off', 'foreground', {...search, env: {CLAUDE_CODE_DISABLE_GIT_INSTRUCTIONS: '1'}}),
  child('tagged', 'foreground', {model: 'claude-opus-4-8'}),
  child('tagged-send', 'send', {model: 'claude-opus-4-8'}),
  child('standard', 'foreground', {model: 'claude-sonnet-4-6'}),
  child('standard-shell', 'foreground', {...search, model: 'claude-sonnet-4-6'}),
  child('custom-git', 'foreground', {...search, flags: ['--allowedTools=Agent', '--settings',
    JSON.stringify({attribution: {commit: 'Fixture Ω 😀', pr: ''}})]}),
];
export const agent358Probes = [...agent348Probes, ...child358Probes];
