#!/usr/bin/env python3
"""Record or recheck both groups of the focused 2.1.358 stdout contract."""
import argparse
import json
import re
import subprocess
import sys
from pathlib import Path

import output_format_358 as stdout
from session_bytes_348 import ROLES, encoded


HERE = Path(__file__).resolve().parent
BASELINE = HERE.parents[1] / 'docs/parity/headless-native-baseline-2.1.358.json'
MARKERS = (
    'max-turns-read-only', 'probe-client-markers-max-turns-read-only',
    'probe-client-markers-success-read-only', 'probe-client-markers-max-turns',
    'probe-client-markers-success',
)
GROUPS = {'shared': (stdout.DEFAULT, 0), 'markers': (MARKERS, 1500)}


def capture(folder, name, native, config):
    cases, delay = GROUPS[name]
    command = ['node', HERE / 'headless_native_differential.mjs',
               '--baseline', BASELINE, '--execute', native, '--harness-config', config,
               '--only', ','.join(cases), '--output', folder]
    if name == 'markers':
        command += ['--lifecycle-probes', '--startup-settle-ms', str(delay)]
    # Preserve recorder diagnostics separately from the focused JSON verdict.
    return subprocess.run(command, stdout=sys.stderr, check=False).returncode


TWO_REQUESTS = {
    'print-json-verbose-tools', 'sdk-multi-turn', 'sdk-resume', 'schema-retry-exhausted',
    'permission-deny-none', 'probe-client-markers-success', 'probe-client-markers-success-read-only',
}


def provider_request(folder, index):
    prefix = f'{index:03d}.request'
    headers = (folder / (prefix + '-headers.bin')).read_bytes()
    body = (folder / (prefix + '-body.bin')).read_bytes()
    stdout.require((folder / (prefix + '.bin')).read_bytes() == headers + body,
                   'HTTP capture differs from its header and body files')
    length = f'Content-Length: {len(body)}'.encode()
    stdout.require(headers.split(b'\r\n').count(length) == 1, 'incorrect HTTP content length')
    row = stdout.DECODER.decode(body.decode())
    identity = stdout.DECODER.decode(row['metadata']['user_id'])['device_id']
    stdout.require(re.fullmatch('[0-9a-f]{64}', identity) and body.count(identity.encode()) == 1,
                   'missing or ambiguous generated device identity')
    return headers, body, identity.encode()


def verify_provider(folder, report, case):
    """Predict only declared host differences from native-a. Compare complete request bytes."""
    count = 2 if case in TWO_REQUESTS else 1
    reference = []
    for label in ('native-a', 'native-b', 'harness'):
        prefix = f'{case}/{label}'
        directory = folder / prefix / 'provider'
        provider = report['captures'][prefix]['provider']
        stdout.require(provider['requestCount'] == provider['messageCount'] == count
                       and not provider['unexpected'] and not provider['socketErrors']
                       and len(list(directory.glob('*.request.bin'))) == count,
                       f'{prefix} unexpected provider activity')
        for i in range(count):
            headers, body, device = provider_request(directory, i)
            if label == 'native-a':
                reference.append((headers, body, device))
                continue
            expected_headers, expected, generated = reference[i]
            expected = expected.replace(generated, device, 1)
            if label == 'harness':
                source, target = ROLES['print']
                stdout.require(stdout.DECODER.decode(expected.decode())['system'][1]['text'] == source
                               and expected.count(encoded(source)) == 1, 'ambiguous SDK role')
                before = len(expected)
                expected = expected.replace(encoded(source), encoded(target), 1)
                expected_headers = expected_headers.replace(
                    f'Content-Length: {before}\r\n'.encode(),
                    f'Content-Length: {len(expected)}\r\n'.encode(), 1)
            stdout.require(body == expected, f'{prefix} request {i} body differs')
            stdout.require(headers == expected_headers, f'{prefix} request {i} headers differ')
    return count


def check_group(folder, name, recorder_exit=None):
    cases, delay = GROUPS[name]
    report = stdout.DECODER.decode((folder / 'report.json').read_text())
    context = report['protocolContext']
    raw = report['verdict']
    stdout.require(raw['nativeCapturesComplete'] is True and raw['harnessInvoked'] is True,
                   f'{name} capture incomplete')
    # The recorder exits 1 for a completed partial matrix. A missing report,
    # a crash or an exit inconsistent with that report must still fail.
    if recorder_exit is not None:
        stdout.require(recorder_exit == (0 if raw['parityEstablished'] else 1),
                       f'{name} unexpected recorder exit {recorder_exit}')
    stdout.require(sorted(report['fixtureIds']) == sorted(cases)
                   and context['lifecycleResearch'] is (name == 'markers')
                   and context['schemaResearch'] is False, f'{name} wrong fixture matrix')
    errors = {}
    request_errors = {}
    requests = 0
    if context['startupSettleMs'] != delay:
        errors['schedule'] = f'expected startupSettleMs={delay}'
    for case in cases:
        try:
            stdout.verify(folder, [case])
        except (ValueError, KeyError, TypeError, AttributeError, IndexError, OSError) as exc:
            detail = str(exc)
            # verify checks native-b against native-a before comparing the CLI.
            # Never treat a missing receipt or corrupted file as a scheduling race.
            if detail.startswith(f'{case}/native-b process ') and ': frame ' in detail:
                detail = 'Native controls disagree on stdout before CLI comparison. ' + detail
            errors[case] = detail
        try:
            requests += verify_provider(folder, report, case)
        except (ValueError, KeyError, TypeError, AttributeError, IndexError, OSError) as exc:
            request_errors[case] = str(exc)
    return {
        'verifiedRequests': requests, 'requestErrors': request_errors,
        'stdoutCases': len(cases), 'errors': errors, 'startupSettleMs': context['startupSettleMs'],
        'nativeSha256': report['baseline']['binary']['sha256'],
        'cliSha256': report['harnessBinary']['sha256'], 'configSha256': report['harnessConfigSha256'],
        'recorderExit': recorder_exit, 'rawVerdict': raw,
    }


def check_pair(shared, markers, exits=None):
    checks = {name: check_group(folder, name, (exits or {}).get(name))
              for name, folder in [('shared', shared), ('markers', markers)]}
    for key in ('nativeSha256', 'cliSha256', 'configSha256'):
        stdout.require(checks['shared'][key] == checks['markers'][key], f'{key} differs between groups')
    return {'stdoutPassed': all(not group['errors'] for group in checks.values()),
            'requestsPassed': all(not group['requestErrors'] for group in checks.values()), **checks}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument('--check', type=Path, nargs=2, metavar=('SHARED', 'MARKERS'))
    mode.add_argument('--output', type=Path, help='new directory for both groups')
    parser.add_argument('--execute', type=Path, help='pinned native executable')
    parser.add_argument('--harness-config', type=Path)
    args = parser.parse_args()
    try:
        if args.check:
            if args.execute or args.harness_config:
                parser.error('--check only reads saved evidence')
            result = check_pair(*args.check)
        else:
            if not args.execute or not args.harness_config:
                parser.error('--output requires --execute and --harness-config')
            args.output.mkdir(mode=0o700)
            exits = {name: capture(args.output / name, name, args.execute, args.harness_config)
                     for name in GROUPS}
            result = check_pair(args.output / 'shared', args.output / 'markers', exits)
            with (args.output / 'stdout-suite.json').open('x') as summary:
                print(json.dumps(result, indent=2), file=summary)
        print(json.dumps(result, indent=2))
        return 0 if result['stdoutPassed'] and result['requestsPassed'] else 1
    except (ValueError, KeyError, TypeError, AttributeError, IndexError, OSError) as exc:
        parser.error(str(exc))


if __name__ == '__main__':
    sys.exit(main())
