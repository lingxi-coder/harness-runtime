// The fixture invokes this command once per hook. Preserve stdin exactly,
// including its line ending, independently of stdout event serialization.
import {appendFileSync, readFileSync} from 'node:fs';
const input = readFileSync(0);
const {hook_event_name: event} = JSON.parse(input);
const scenario = process.argv[3];
const response = event === 'PermissionRequest'
  ? {hookSpecificOutput: {hookEventName: event, decision: scenario === 'allow'
    ? {behavior: 'allow'} : {behavior: 'deny', message: 'Denied Ω 🌿', interrupt: false}}}
  : event === 'UserPromptSubmit'
  ? {hookSpecificOutput: {hookEventName: event, additionalContext: 'Hook Ω 🌿\nsecond line'}}
  : {continue: true};
const stdout = ['timeout', 'failure', 'blocked'].includes(scenario) ? '' : JSON.stringify(response) + '\n';
appendFileSync(process.argv[2], JSON.stringify({event, stdin: input.toString('base64'), stdout}) + '\n');
if (scenario === 'timeout') {
  // Longer than the per-hook deadline, shorter than the fixture watchdog.
  setTimeout(() => { process.exitCode = 9; }, 5000);
} else if (scenario === 'blocked' || scenario === 'failure') {
  process.stderr.write('Hook failed Ω 🌿\nsecond line\n');
  process.exitCode = scenario === 'blocked' ? 2 : 1;
} else process.stdout.write(stdout);
