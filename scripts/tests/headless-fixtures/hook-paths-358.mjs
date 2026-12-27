// All model replies are local. Even a mistakenly allowed tool can only
// print a constant or return an unsuccessful exit status.
const command = 'printf HOOK_TOOL_OK';
const done = {text: 'DONE_358'};
function probe(path, event) {
  const permission = event === 'PermissionRequest';
  const hasTool = event !== 'UserPromptSubmit';
  const input = {command: path === 'tool-failure' ? 'false' : command};
  return {
    id: 'hook-358-' + path, path, event, bare: false, format: 'stream-json', tools: 'Bash',
    turns: ['Test the isolated hook.'], permission: permission ? 'manual' : 'dontAsk',
    flags: hasTool && !permission ? ['--allowedTools=Bash'] : [],
    env: {CLAUDE_CODE_DISABLE_FEATURE_FLAGS: '1', CLAUDE_CODE_DISABLE_AUTO_MEMORY: '1', LINGXI_DISABLE_AUTO_MEMORY: '1'},
    responses: hasTool ? [{tool: {name: 'Bash', input}}, done] : [done],
  };
}
// Keep the whole-tool CLI flag independently observable. LingXi filters
// shell grants in that channel. Do not substitute a settings grant there.
export const hookGrant358 = [probe('tool-failure', 'PostToolUseFailure')];
const failures = [
  ['default', undefined],
  ['exact', 'Bash(false)'],
  ['whole', 'Bash'],
].map(([kind, rule]) => ({
  ...probe('tool-failure', 'PostToolUseFailure'),
  id: 'hook-358-tool-failure-' + kind, flags: [], rule,
}));

export const hookPaths358 = [
  probe('failure', 'UserPromptSubmit'),
  probe('timeout', 'UserPromptSubmit'),
  probe('blocked', 'PreToolUse'),
  ...failures,
  probe('allow', 'PermissionRequest'),
  probe('deny', 'PermissionRequest'),
];

// Keep the two permission transports independent: here a PreToolUse
// command continues, then the stdio host makes the decision.
export const hookHost358 = ['allow', 'deny'].map(approval => ({
  ...probe('host-' + approval, 'PreToolUse'), input: 'stream-json',
  permission: 'manual', prompts: 'host', approval,
  flags: ['--permission-prompt-tool', 'stdio'],
}));
