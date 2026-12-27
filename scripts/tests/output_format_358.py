#!/usr/bin/env python3
"""Compare 2.1.358 stdout from headless_native_differential.mjs, including framing."""
import argparse
import json
import re
from datetime import datetime
from hashlib import sha256
from pathlib import Path
from uuid import UUID

from output_format_322_shared import RESULT_CLOCKS, field

CLOCKS = RESULT_CLOCKS | {'request_sent_wall_ms'}
GENERATED = CLOCKS | {'uuid', 'timestamp', 'written_at'}
DEFAULT = (
    'print-text', 'stdin-text', 'print-json', 'print-json-verbose', 'print-stream-json', 'partial-stream',
    'unicode-json', 'sdk-initialize', 'sdk-replay', 'sdk-multi-turn', 'sdk-resume', 'schema-success',
    'schema-retry-exhausted', 'max-turns', 'budget-limit', 'permission-deny-none',
    'print-json-verbose-tools', 'no-persistence',
)
PINS = {
    '82c0947e258f28cc8531d6d37fb367f06f2731c9bc06368a54038250c34b8d89',
    '3d2258f595959d3fc8034b80c91dde095774637dbaddc791b21f5013c35e1763',
}
# The host reports its own inventories and configuration. These keys are still
# required in their original positions and compared exactly between controls.
INIT_VALUES = {
    'tools', 'mcp_servers', 'slash_commands', 'terminal_slash_commands', 'apiKeySource',
    'output_style', 'agents', 'skills', 'plugins', 'capabilities',
    'analytics_disabled', 'product_feedback_disabled', 'served_by_anthropic',
    'sandbox_enabled', 'per_turn_effort_active', 'ultrathink_available',
    'ultrathink_typed_raises', 'view_mode',
}


def require(condition, error):
    if not condition:
        raise ValueError(error)


def unique_object(pairs):
    obj = dict(pairs)
    require(len(obj) == len(pairs), 'duplicate JSON property')
    return obj


def invalid_number(token):
    raise ValueError(f'invalid JSON number {token}')


DECODER = json.JSONDecoder(object_pairs_hook=unique_object, parse_constant=invalid_number)


def wire_fields(raw, row):
    """Require literal key spelling and separators without rewriting any value."""
    values = {key: field(raw, key) for key in row}
    rebuilt = b','.join(json.dumps(k).encode() + b':' + v for k, v in values.items())
    require(raw.encode() == b'{' + rebuilt + b'}', 'noncanonical frame keys')
    return values


def frames(data, mode, session, *, process_pid=None):
    """Keep original value bytes, even for non-ASCII strings and decimal amounts."""
    require(data.endswith(b'\n') and b'\r' not in data, 'expected LF termination')
    wire = data[:-1].decode('utf-8')
    if mode == 'array':
        require(wire.startswith('[') and wire.endswith(']'), 'expected verbose JSON array')
        wire = wire[1:-1]
    result, seen = [], set()
    at = 0
    while True:
        row, end = DECODER.raw_decode(wire, at)
        require(isinstance(row, dict), 'expected frame object')
        raw = wire[at:end]
        outside = re.sub(r'"(?:[^"\\]|\\.)*"', '', raw)
        require(not re.search(r'\s', outside), 'noncompact JSON')
        values = wire_fields(raw, row)
        if row['type'] == 'control_response':
            reply = row['response']
            payload = field(values['response'].decode(), 'response')
            require(values['response'] == (
                b'{"subtype":"success","request_id":"fixture-initialize","response":'
                + payload + b',"pending_permission_requests":[],"pending_user_dialog_requests":[]}'),
                    'unexpected control response')
            pid = reply['response']['pid']
            require(type(pid) is int and pid > 0 and (process_pid is None or pid == process_pid),
                    'invalid initialization pid')
        else:
            require(row['session_id'] == session == str(UUID(session)), 'wrong session_id')
            uid = row['uuid']
            require(str(UUID(uid)) == uid and uid not in seen, 'invalid or duplicate frame UUID')
            seen.add(uid)
        for key in ('timestamp', 'written_at'):
            if key in row:
                require(re.fullmatch(r'\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d\.\d{3}Z', row[key]), key)
                datetime.strptime(row[key], '%Y-%m-%dT%H:%M:%S.%fZ')
        for key in CLOCKS.intersection(row):
            require(type(row[key]) is int and 0 <= row[key] < 2**53, f'invalid {key}')
        for key in GENERATED.intersection(row):
            require(values[key] == json.dumps(row[key]).encode(), f'noncanonical {key}')
        result.append((row, values))
        if end == len(wire):
            break
        require(mode != 'json' and wire[end] == (',' if mode == 'array' else '\n'),
                'incorrect frame separator')
        at = end + 1
    terminal = result[-1][0]
    if terminal['type'] == 'command_lifecycle' and terminal.get('state') == 'completed':
        require(len(result) > 1, 'missing completed command result')
        terminal = result[-2][0]
    require(terminal['type'] == 'result', 'missing terminal result')
    return result


def compare_initialize(expected, actual, harness):
    # Only the fixture-initialize success response reaches this point.
    product = set()
    left, right = (field(raw.decode(), 'response').decode() for raw in (expected, actual))
    a, b = json.loads(left), json.loads(right)
    expected_fields, actual_fields = wire_fields(left, a), wire_fields(right, b)
    require(list(a) == list(b), f'initialize keys: expected {list(a)}, got {list(b)}')
    for key in a:
        if key == 'pid' or expected_fields[key] == actual_fields[key]:
            continue
        if harness and key in INIT_VALUES | {
            'commands', 'available_output_styles', 'models', 'account', 'hooks_applied',
            'hook_on_failure_supported', 'other_hook_ask_outranks_host', 'feedback_mode',
            'remote_control_auto_enable', 'remote_control_auto_connect_default',
            'remote_control_available', 'remote_control_auto_on_by_default', 'ide_rc_auto_enable_gate',
        }:
            require(type(a[key]) is type(b[key]), f'initialize {key} changed type')
            product.add('initialize.' + key)
            continue
        raise ValueError(f'initialize {key} bytes differ')
    return product


def compare(reference, actual, harness):
    require(len(actual) == len(reference), f'expected {len(reference)} frames, got {len(actual)}')
    product = set()
    for i, ((want, expected), (row, values)) in enumerate(zip(reference, actual)):
        kind = want['type']
        if harness and kind == 'result' and 'provider_account_routing' in row:
            require(isinstance(row['provider_account_routing'], list), 'invalid account routing')
            values = {k: v for k, v in values.items() if k != 'provider_account_routing'}
            product.add('provider_account_routing')
        require(list(values) == list(expected),
                f'frame {i} ({kind}) key order: expected {list(expected)}, got {list(values)}')
        for key, raw in expected.items():
            if kind == 'control_response' and key == 'response':
                product.update(compare_initialize(raw, values[key], harness))
                continue
            if values[key] == raw or key in GENERATED:
                continue
            if harness and kind == 'system' and want.get('subtype') == 'init' and key in INIT_VALUES:
                require(type(row[key]) is type(want[key]), f'init {key} changed type')
                product.add(key)
                continue
            raise ValueError(f'frame {i} ({kind}) {key} bytes differ')
    return product


def read_process(folder, obs, harness_path):
    """Bind the compared bytes to the recorded process and its invocation."""
    require(obs == DECODER.decode((folder / 'observation.json').read_text())
            and obs['exit'] == DECODER.decode((folder / 'exit.json').read_text()),
            'process observation differs from capture receipt')
    invocation = (folder / 'invocation.json').read_bytes()
    command = DECODER.decode(invocation.decode())
    require(sha256(invocation).hexdigest() == obs['invocationSha256']
            and command['argv'] == obs['argv'] and command['inheritedEnvironment'] is False
            and (harness_path is None or command['command'] == harness_path),
            'invocation differs from capture receipt')

    def read_channel(channel):
        data = (folder / (channel + '.bin')).read_bytes()
        require(obs['channels'][channel] == {'bytes': len(data), 'sha256': sha256(data).hexdigest()},
                f'{channel} differs from capture receipt')
        return data

    read_channel('stdin')
    return read_channel('stdout')


def verify(root, selected):
    report = DECODER.decode((root / 'report.json').read_text())
    baseline = report['baseline']
    require(baseline['version'] == '2.1.358' and baseline['platform'] == 'darwin-arm64'
            and baseline['binary']['sha256'] in PINS,
            'expected a pinned Claude Code 2.1.358 capture')
    require(report['schemaVersion'] == 1 and report['comparisonOnly'] is False
            and report['inheritedEnvironment'] is False and report['credentialMode'] == 'fixed dummy only'
            and report['protocolContext']['nativeRepetitions'] == 2
            and report['nativeNativeCompletedBeforeHarness'] is True,
            'expected two isolated native controls before the harness')
    binary = report['harnessBinary']
    require(binary['bytes'] > 0 and Path(binary['path']).is_absolute()
            and re.fullmatch('[0-9a-f]{64}', binary['sha256'])
            and re.fullmatch('[0-9a-f]{64}', report['harnessConfigSha256']),
            'missing harness binary or configuration provenance')
    summary = {}
    for case in selected:
        require(re.fullmatch(r'[a-z0-9-]+', case) and case not in summary
                and report['fixtureIds'].count(case) == 1, 'invalid fixture list')
        reference, product = [], set()
        control = report['captures'][f'{case}/native-a']
        for label in ('native-a', 'native-b', 'harness'):
            name = f'{case}/{label}'
            receipt = report['captures'][name]
            require(receipt['validation'] is True and receipt['label'] == label
                    and receipt['fixture'] == case and receipt['fixtureSha256'] == control['fixtureSha256']
                    and re.fullmatch('[0-9a-f]{64}', receipt['fixtureSha256'])
                    and receipt == DECODER.decode((root / name / 'receipt.json').read_text()),
                    f'{name} incomplete or invalid capture')
            observations = receipt['observations']
            folder = root / name / 'processes'
            require(observations and len(list(folder.glob('*/stdout.bin'))) == len(observations),
                    f'{name} missing or extra processes')
            if label != 'native-a':
                require(len(observations) == len(reference), f'{name} process count')
            for i, obs in enumerate(observations):
                require(obs['timedOut'] is False and obs['exit']['signal'] is None
                        and type(obs['exit']['code']) is int and type(obs['pid']) is int and obs['pid'] > 0,
                        f'{name} failed')
                args = obs['argv']
                original = control['observations'][i]
                require(args == original['argv'] and obs['sessionId'] == original['sessionId']
                        and obs['channels']['stdin'] == original['channels']['stdin'],
                        f'{name} input differs from native control')
                mode = args[args.index('--output-format') + 1]
                require(mode in ('json', 'stream-json', 'text'), f'{name} unknown format')
                if mode == 'json' and '--verbose' in args:
                    mode = 'array'
                try:
                    data = read_process(folder / str(i), obs, binary['path'] if label == 'harness' else None)
                    rows = data if mode == 'text' else frames(data, mode, obs['sessionId'], process_pid=obs['pid'])
                    if mode != 'text':
                        require(sum(row['type'] == 'result' for row, _ in rows) == obs['resultCount'],
                                'result count disagrees with process observation')
                    if label == 'native-a':
                        require(rows, 'empty stdout')
                        reference.append((mode, obs['exit'], rows))
                        continue
                    fmt, status, expected = reference[i]
                    require((fmt, status) == (mode, obs['exit']), 'format or exit differs')
                    if mode == 'text':
                        require(rows == expected, 'text stdout bytes differ')
                    else:
                        product.update(compare(expected, rows, label == 'harness'))
                except (KeyError, ValueError, TypeError, AttributeError) as error:
                    raise ValueError(f'{name} process {i}: {error}') from error
        summary[case] = {
            'processes': len(reference),
            'frames': sum(len(rows) for mode, _, rows in reference if mode != 'text'),
            'product_fields': sorted(product),
        }
    require(summary, 'empty fixture list')
    return summary


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('root', type=Path)
    parser.add_argument('--only', default=','.join(DEFAULT), help='comma-separated fixture IDs')
    args = parser.parse_args()
    try:
        print(json.dumps(verify(args.root, args.only.split(',')), indent=2))
    except (OSError, KeyError, ValueError, IndexError, TypeError, AttributeError) as error:
        parser.error(str(error))


if __name__ == '__main__':
    main()
