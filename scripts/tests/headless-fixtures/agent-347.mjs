import {readFileSync} from 'node:fs';

// Pin the responses by caller for asynchronous cases. The two processes may
// open the child request and parent continuation in either order.
const prompt = 'AGENT_CHILD: return a short report.';
const parent = 'AGENT_PARENT: delegate and finish.';
const report = {text: 'CHILD Ω 😀 e\u0301\r\nSecond line.', usage: {input_tokens: 11, output_tokens: 7}};
const done = {text: 'PARENT_DONE'};
const input = {description: 'Summarize fixture data', prompt, run_in_background: false};
const config = {bare: false, format: 'stream-json', tools: 'Agent', turns: [parent], flags: ['--allowedTools=Agent']};
function probe(label, options, args, outcome = 'foreground') {
  const tool = {name: options.alias ?? 'Agent', input: args};
  const background = outcome === 'background';
  const responses = background ? [
    {match: {lastUserTextIncludes: 'AGENT_PARENT'}, tool},
    {match: {lastUserTextIncludes: 'AGENT_CHILD'}, ...report, delayMs: 500},
    {match: {lastUserHasToolResult: true}, ...done},
    {match: {lastUserTextIncludes: '<task-notification>'}, text: 'NOTIFICATION_RECEIVED'},
  ] : [{tool}, ...outcome === 'foreground' ? [report] : [], done];
  return {id: 'probe-agent-347-' + label, ...config, ...options, responses, outcome,
    ...background ? {responseRoutes: true, maxProviderRequests: 4, expectedResultCount: 2} : {}};
}
function catalog(label, options) {
  return {id: 'probe-agent-347-' + label, ...config, ...options, responses: [done], outcome: 'catalog'};
}
// Use the same host namespace as the account fixture. Never take a
// provider URL or configuration value from the developer's environment.
const configPath = new URL('./harness-config.example.json', import.meta.url);
const hostKeys = Object.keys(JSON.parse(readFileSync(configPath, 'utf8')).env);
const configDir = hostKeys.find(key => key.endsWith('_CONFIG_DIR'));
if (!configDir) throw new Error('Missing fixture configuration namespace');
const hostPrefix = configDir.slice(0, -'CONFIG_DIR'.length);
const env = (name, value) => ({['CLAUDE_CODE_' + name]: value, [hostPrefix + name]: value});
export const agentProbes = [
  probe('foreground', {}, input),
  probe('send', {tools: 'Agent,SendMessage'}, input),
  probe('send-cross-session', {tools: 'Agent,SendMessage', env: env('HARBOR_KITE', '1')}, input),
  probe('explore', {tools: 'Agent,Read'}, {...input, subagent_type: 'Explore'}),
  probe('plan', {tools: 'Agent,Read'}, {...input, subagent_type: 'Plan'}),
  probe('custom', {tools: 'Agent,Read', flags: [...config.flags, '--agents', JSON.stringify({
    fixture: {description: 'Review fixture data.', prompt: 'You inspect fixtures.', tools: ['Read']},
  })]}, {...input, subagent_type: 'fixture'}),
  probe('fork', {}, {...input, subagent_type: 'fork'}),
  probe('effort', {}, {...input, effort: 'high'}),
  probe('legacy-name', {alias: 'Task'}, input),
  probe('no-background', {env: env('DISABLE_BACKGROUND_TASKS', '1')}, {...input, run_in_background: true}),
  probe('default-background', {}, {description: input.description, prompt}, 'background'),
  probe('background', {}, {...input, run_in_background: true}, 'background'),
  probe('missing', {}, {}, 'error'),
  probe('reserved', {}, {...input, name: 'main'}, 'error'),
  probe('bad-model', {}, {...input, model: 'no such model'}, 'error'),
  probe('bad-effort', {}, {...input, effort: 'bad'}, 'error'),
  probe('bad-background', {}, {...input, run_in_background: 'yes'}, 'error'),
  probe('tools-unavailable', {}, {...input, subagent_type: 'statusline-setup'}, 'error'),
  probe('role-denied', {flags: [...config.flags, '--disallowedTools=Agent(Explore)']}, {...input, subagent_type: 'Explore'}, 'error'),
  probe('legacy-denied', {alias: 'Task', flags: [...config.flags, '--disallowedTools=Task(Explore)']}, {...input, subagent_type: 'Explore'}, 'error'),
  probe('bare', {bare: true}, input, 'error'),
  catalog('tool-denied', {flags: ['--disallowedTools=Agent']}),
  catalog('no-agent', {tools: 'Read'}),
  catalog('all-tools', {tools: 'default'}),
  catalog('model-forced', {env: env('SUBAGENT_MODEL_FORCE', '1')}),
  catalog('effort-forced', {env: env('EFFORT_LEVEL', 'high')}),
  catalog('no-fork', {env: env('FORK_SUBAGENT', '0')}),
  catalog('fork-forced', {env: env('FORK_SUBAGENT', '1')}),
  catalog('long', {model: 'claude-haiku-4-5'}),
  catalog('long-no-fork', {model: 'claude-sonnet-4-6', env: env('FORK_SUBAGENT', '0')}),
  catalog('long-send', {model: 'claude-sonnet-4-6', tools: 'Agent,SendMessage'}),
  catalog('no-cache', {env: {DISABLE_PROMPT_CACHING: '1'}}),
];
