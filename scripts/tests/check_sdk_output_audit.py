#!/usr/bin/env python3
"""Check CLI permission decisions and tool results across default and opt-in SDK captures."""
import argparse
import json
import re
from hashlib import sha256
from pathlib import Path

from output_format_358 import DECODER, field, frames, read_process, require
from prompt_session_319_fixture import BRANDING

EXPLICIT = ('max-turns', 'probe-client-markers-max-turns', 'probe-client-markers-success')
REJECTED = ('permission-deny-none', 'print-json-verbose-tools')
CASES = ((EXPLICIT[0], *REJECTED), (*EXPLICIT[1:], *(case + '-read-only' for case in EXPLICIT)),
         ('permission-deny-none',))
MODE = dict(BRANDING)['Claude Code'].upper() + '_SDK_OUTPUT_COMPATIBILITY'
TOOL_ID = 'tool_headless_1'


def persisted_result(folder, obs, rejected):
    session = obs['sessionId']
    entry, = [s for s in obs['sessions'] if s['path'].endswith('/' + session + '.jsonl')]
    root = (folder / 'sessions').resolve()
    path = (root / entry['path']).resolve()
    path.relative_to(root)
    raw = path.read_bytes()
    require(len(raw) == entry['bytes'] and sha256(raw).hexdigest() == entry['sha256'],
            'session bytes differ from receipt')
    records = [(line, DECODER.decode(line)) for line in raw.decode().splitlines()]
    (line, saved), = [(line, r) for line, r in records if 'permissionDecision' in r]
    expected = (b'{"decision":"reject","source":"config","reasonType":"asyncAgent"}' if rejected else
                b'{"decision":"accept","source":"config","reasonType":"subcommandResults"}')
    require(saved['sessionId'] == session and saved['type'] == 'user'
            and field(line, 'permissionDecision') == expected, 'persisted permission decision changed')
    source, = [r for _, r in records if r.get('uuid') == saved['sourceToolAssistantUUID']]
    call, = source['message']['content']
    result, = saved['message']['content']
    command = 'printf HEADLESS_TOOL' + (' > permission-marker.txt' if rejected else '')
    require(call['type'] == 'tool_use' and call['name'] == 'Bash' and call['input']['command'] == command
            and call['id'] == result['tool_use_id'] == TOOL_ID and result['type'] == 'tool_result'
            and result['is_error'] is rejected, 'unexpected persisted tool call or result')
    if rejected:
        require(saved['toolDenialKind'] == 'permission-rule', 'missing persisted denial')
    else:
        require('toolDenialKind' not in saved and result['content'] == 'HEADLESS_TOOL',
                'read-only command did not complete')
    return result, call['input'], field(line, 'permissionDecision')


def check_invocation(obs, control, case, deny_with_bash):
    # The standalone denied-write control adds exactly one CLI argument.
    # An extra mode override or explicit deny could otherwise mask a grant.
    flag = '--allowedTools=Bash'
    argv = obs['argv'].copy()
    require(argv.count(flag) == int(deny_with_bash or case in EXPLICIT), 'unexpected CLI rule')
    if deny_with_bash:
        argv.remove(flag)
    require(argv == control['argv'] and obs['sessionId'] == control['sessionId']
            and obs['channels']['stdin'] == control['channels']['stdin'],
            'invocation differs from native control')
    require(obs['timedOut'] is False and obs['exit']['signal'] is None
            and obs['exit'] == control['exit'], 'unexpected process exit')


def sample(root, report, case, enabled, deny_with_bash):
    name = case + '/harness'
    receipt = report['captures'][name]
    require(receipt['validation'] is True and receipt['fixture'] == case and receipt['label'] == 'harness'
            and receipt == DECODER.decode((root / name / 'receipt.json').read_text()), 'invalid receipt')
    obs, = receipt['observations']
    folder = root / name / 'processes/0'
    stdout = read_process(folder, obs, report['harnessBinary']['path'])
    invocation = DECODER.decode((folder / 'invocation.json').read_text())
    require(invocation['environment'].get(MODE) == ('claude-code' if enabled else None),
            f'expected {MODE} to be {"claude-code" if enabled else "unset"}')
    native = report['captures'][case + '/native-a']
    require(native['validation'] is True and native['fixtureSha256'] == receipt['fixtureSha256'],
            'invalid native control')
    control, = native['observations']
    check_invocation(obs, control, case, deny_with_bash)
    rejected = case in REJECTED
    saved, tool_input, decision_bytes = persisted_result(folder, obs, rejected)
    mode = 'array' if case == 'print-json-verbose-tools' else 'stream-json'
    rows = frames(stdout, mode, obs['sessionId'], process_pid=obs['pid'])
    (user, values), = [pair for pair in rows if 'tool_result_meta' in pair[0]]
    terminal, = [pair for pair in rows if pair[0]['type'] == 'result']
    meta, = user['tool_result_meta']
    require(user['type'] == 'user' and meta['id'] == TOOL_ID and user['message']['content'] == [saved],
            'reported tool result differs from session')
    denials = terminal[0]['permission_denials']
    if rejected:
        require(receipt['workspaceFiles'] == {'permission-marker.txt': None}
                and meta['non_execution_kind'] == 'permission-rule'
                and meta['permission_decision'] == {'decision': 'reject', 'source': 'config',
                                                    'reason_type': 'asyncAgent'}
                and len(denials) == 1 and denials[0]['tool_use_id'] == TOOL_ID
                and denials[0]['tool_name'] == 'Bash' and denials[0]['tool_input'] == tool_input,
                'denial changed')
        # The error text can include the run's workspace path. The refusal
        # metadata, permission ledger and lack of a file write must be identical.
        outcome = values['tool_result_meta']
    else:
        reason = b'rule' if enabled and case in EXPLICIT else b'subcommandResults'
        expected = (b'[{"id":"tool_headless_1","permission_decision":{"decision":"accept",'
                    b'"source":"config","reason_type":"' + reason + b'"}}]')
        require(values['tool_result_meta'] == expected and denials == [], 'unexpected SDK decision')
        outcome = values['message'], values['tool_use_result']
    inputs = receipt['fixtureSha256'], obs['argv'], obs['channels']['stdin'], obs['exit']
    return inputs, (decision_bytes, outcome, terminal[1]['permission_denials'])


def audit(default, opt_in):
    require(len(default) == len(opt_in) == len(CASES), 'expected output, lifecycle and extra denial captures')
    binary = None
    for index, (roots, cases) in enumerate(zip(zip(default, opt_in), CASES)):
        deny_with_bash = index == 2
        reports = [DECODER.decode((root / 'report.json').read_text()) for root in roots]
        for report in reports:
            candidate = report['harnessBinary']
            identity = candidate['sha256'], candidate['bytes']
            require(re.fullmatch('[0-9a-f]{64}', identity[0]) and identity[1] > 0, 'invalid binary receipt')
            binary = binary or identity
            require(identity == binary, 'capture binaries differ')
        for case in cases:
            try:
                a, left = sample(roots[0], reports[0], case, False, deny_with_bash)
                b, right = sample(roots[1], reports[1], case, True, deny_with_bash)
                require(a == b, 'fixture, arguments, stdin or exit changed')
                require(left == right, 'persisted permission, tool outcome or denial ledger changed')
            except (ValueError, KeyError, TypeError) as error:
                raise ValueError(f'{case}: {error}') from error
    return {'cli_sha256': binary[0], 'sdk_rule_labels': len(EXPLICIT),
            'read_only_controls': len(EXPLICIT), 'denials': len(REJECTED) + 1}


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    for flag in ('--default', '--opt-in'):
        parser.add_argument(flag, required=True, type=Path, nargs=3, metavar=('OUTPUT', 'LIFECYCLE', 'BASH_DENIAL'))
    args = parser.parse_args()
    try:
        print(json.dumps(audit(args.default, args.opt_in), indent=2))
    except (OSError, ValueError, KeyError, TypeError, IndexError) as error:
        parser.error(str(error))
