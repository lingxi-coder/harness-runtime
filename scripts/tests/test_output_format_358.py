"""Fail-closed checks for the focused CLI stdout comparison."""
import json
import tempfile
import unittest
from hashlib import sha256
from pathlib import Path
from unittest.mock import patch

import output_format_358 as check
import output_format_358_suite as suite

SESSION = '00000000-0000-4000-8000-000000000001'
ROW = (b'{"session_id":"' + SESSION.encode() +
       b'","type":"result","duration_ms":1,"uuid":"00000000-0000-4000-8000-000000000002",'
       b'"result":"\\ud800","usage":{"input_tokens":1,"output_tokens":2},'
       b'"total_cost_usd":0.000022,"written_at":"2026-12-27T05:42:38.259Z"}\n')
CONTROL = (b'{"type":"control_response","response":{"subtype":"success","request_id":"fixture-initialize",'
           b'"response":{"pid":18,"commands":[]},"pending_permission_requests":[],'
           b'"pending_user_dialog_requests":[]}}\n')


class OutputBytes(unittest.TestCase):
    def compare(self, data):
        reference = check.frames(ROW, 'stream-json', SESSION)
        candidate = check.frames(data, 'stream-json', SESSION)
        return check.compare(reference, candidate, True)

    def test_accepts_generated_clock_and_retains_product_fields(self):
        self.assertEqual(self.compare(ROW.replace(b'38.259Z', b'39.000Z')), set())
        extension = b'"provider_account_routing":[{"provider":"local"}],'
        self.assertEqual(self.compare(ROW.replace(b'"written_at"', extension + b'"written_at"')),
                         {'provider_account_routing'})

    def test_direct_wire_mutations_are_rejected(self):
        for candidate in (
            ROW[:-1], ROW + b'\n', ROW.replace(b'\n', b'\r\n'),
            ROW.replace(b'"duration_ms":1', b'"duration_ms":-0'),
            ROW.replace(b'"duration_ms":1', b'"duration_ms":1,"duration_ms":1'),
            ROW.replace(b'38.259Z', b'60.259Z'), ROW.replace(b'\\ud800', b'\\uD800'),
            ROW.replace(b'0.000022', b'2.2e-5'),
            ROW.replace(b'"input_tokens":1,"output_tokens":2', b'"output_tokens":2,"input_tokens":1'),
            ROW.replace(b'"usage":', b'"usage": '), ROW.replace(b'"usage":', b'"extra":1,"usage":'),
            ROW.replace(b'"type":"result","duration_ms":1', b'"duration_ms":1,"type":"result"'),
        ):
            with self.subTest(candidate=candidate), self.assertRaises(ValueError):
                self.compare(candidate)

    def test_initialize_matches_process_and_uses_literal_wire_keys(self):
        reference = check.frames(CONTROL + ROW, 'stream-json', SESSION, process_pid=18)
        candidate = check.frames(CONTROL.replace(b':18', b':19') + ROW, 'stream-json', SESSION, process_pid=19)
        self.assertEqual(check.compare(reference, candidate, True), set())
        for mutation in (
            CONTROL.replace(b':18', b':19'),
            CONTROL.replace(b'"pid"', b'"\\u0070id"'),
            CONTROL.replace(b'"commands"', b'"\\u0063ommands"'),
            CONTROL.replace(b'"request_id"', b'"\\u0072equest_id"'),
            CONTROL.replace(b'"success"', b'"\\u0073uccess"'),
        ):
            with self.subTest(mutation=mutation), self.assertRaises(ValueError):
                rows = check.frames(mutation + ROW, 'stream-json', SESSION, process_pid=18)
                check.compare(reference, rows, True)


class CaptureReceipts(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.report = {
            'schemaVersion': 1, 'comparisonOnly': False, 'inheritedEnvironment': False,
            'credentialMode': 'fixed dummy only', 'nativeNativeCompletedBeforeHarness': True,
            'protocolContext': {'nativeRepetitions': 2}, 'harnessConfigSha256': 'a' * 64,
            'harnessBinary': {'path': '/host', 'bytes': 100, 'sha256': 'b' * 64},
            'baseline': {'version': '2.1.358', 'platform': 'darwin-arm64',
                         'binary': {'sha256': next(iter(check.PINS))}},
            'fixtureIds': ['example'], 'captures': {},
        }
        for label in ('native-a', 'native-b', 'harness'):
            name = 'example/' + label
            folder = self.root / name / 'processes/0'
            folder.mkdir(parents=True)
            argv = ['--output-format', 'stream-json']
            invocation = json.dumps({'command': '/host' if label == 'harness' else '/native',
                                     'argv': argv, 'inheritedEnvironment': False}).encode()
            (folder / 'invocation.json').write_bytes(invocation)
            obs = {'argv': argv, 'sessionId': SESSION, 'pid': 18, 'resultCount': 1,
                   'invocationSha256': sha256(invocation).hexdigest(), 'timedOut': False,
                   'exit': {'code': 0, 'signal': None}, 'channels': {}}
            for channel, data in [('stdin', b''), ('stdout', CONTROL + ROW)]:
                (folder / (channel + '.bin')).write_bytes(data)
                obs['channels'][channel] = {'bytes': len(data), 'sha256': sha256(data).hexdigest()}
            receipt = {'fixture': 'example', 'label': label, 'validation': True,
                       'fixtureSha256': 'c' * 64, 'observations': [obs]}
            self.report['captures'][name] = receipt
            (folder / 'observation.json').write_text(json.dumps(obs))
            (folder / 'exit.json').write_text(json.dumps(obs['exit']))
            (self.root / name / 'receipt.json').write_text(json.dumps(receipt))

    def verify(self):
        (self.root / 'report.json').write_text(json.dumps(self.report))
        return check.verify(self.root, ['example'])

    def test_generated_time_change_still_requires_matching_receipt(self):
        self.assertEqual(self.verify()['example']['frames'], 2)
        path = self.root / 'example/harness/processes/0/stdout.bin'
        path.write_bytes(path.read_bytes().replace(b'38.259Z', b'39.000Z'))
        with self.assertRaisesRegex(ValueError, 'stdout differs'):
            self.verify()

    def test_requires_isolated_controls_and_identical_fixture(self):
        self.report['nativeNativeCompletedBeforeHarness'] = False
        with self.assertRaisesRegex(ValueError, 'isolated native'):
            self.verify()
        self.report['nativeNativeCompletedBeforeHarness'] = True
        receipt = self.report['captures']['example/native-b']
        receipt['fixtureSha256'] = 'd' * 64
        (self.root / 'example/native-b/receipt.json').write_text(json.dumps(receipt))
        with self.assertRaisesRegex(ValueError, 'invalid capture'):
            self.verify()

    def test_suite_distinguishes_reference_instability_from_cli_failure(self):
        self.report['protocolContext'].update(lifecycleResearch=True, schemaResearch=False, startupSettleMs=1500)
        self.report['verdict'] = {'nativeCapturesComplete': True, 'harnessInvoked': True,
                                  'nativeStable': False, 'parityEstablished': False}
        with patch.dict(suite.GROUPS, markers=(('example',), 1500)):
            self.verify()
            group = suite.check_group(self.root, 'markers', 1)
            self.assertEqual(group['errors'], {})
            self.assertFalse(group['rawVerdict']['parityEstablished'])
            with self.assertRaisesRegex(ValueError, 'unexpected recorder exit'):
                suite.check_group(self.root, 'markers', -9)
            for label in ('harness', 'native-b'):
                folder = self.root / 'example' / label
                data = CONTROL + ROW.replace(b'"result":"\\ud800"', b'"result":"changed"')
                receipt = self.report['captures']['example/' + label]
                obs = receipt['observations'][0]
                obs['channels']['stdout'] = {'bytes': len(data), 'sha256': sha256(data).hexdigest()}
                (folder / 'processes/0/stdout.bin').write_bytes(data)
                (folder / 'processes/0/observation.json').write_text(json.dumps(obs))
                (folder / 'receipt.json').write_text(json.dumps(receipt))
                (self.root / 'report.json').write_text(json.dumps(self.report))
                error = suite.check_group(self.root, 'markers')['errors']['example']
                self.assertIn(label, error)
                self.assertEqual('Native controls disagree' in error, label == 'native-b')

    def test_provider_rejects_schema_and_receipt_drift(self):
        def write(label, description='hint', forced=False):
            target = self.root / 'example' / label / 'provider'
            target.mkdir(exist_ok=True)
            role = suite.ROLES['print'][int(label == 'harness')]
            device = {'native-a': 'a', 'native-b': 'b', 'harness': 'c'}[label] * 64
            request = {'system': [{}, {'text': role}], 'tools': [{'description': description}],
                       'metadata': {'user_id': json.dumps({'device_id': device})}}
            if forced:
                request['tool_choice'] = {'type': 'tool', 'name': 'StructuredOutput'}
            body = suite.encoded(request)
            headers = f'POST / HTTP/1.1\r\nContent-Length: {len(body)}\r\n\r\n'.encode()
            for suffix, value in [('', headers + body), ('-body', body), ('-headers', headers)]:
                (target / f'000.request{suffix}.bin').write_bytes(value)
            self.report['captures']['example/' + label]['provider'] = {
                'requestCount': 1, 'messageCount': 1, 'unexpected': [], 'socketErrors': []}
            return target

        write('native-a')
        write('native-b')
        candidate = write('harness')
        self.assertEqual(suite.verify_provider(self.root, self.report, 'example'), 1)
        for changes in [{'forced': True}, {'description': 'changed'}]:
            write('harness', **changes)
            with self.assertRaisesRegex(ValueError, 'request 0 body differs'):
                suite.verify_provider(self.root, self.report, 'example')
        (candidate / '000.request.bin').write_bytes(b'inconsistent')
        with self.assertRaisesRegex(ValueError, 'HTTP capture differs'):
            suite.verify_provider(self.root, self.report, 'example')

    def test_suite_delays_only_the_five_lifecycle_probes(self):
        with patch.object(suite.subprocess, 'run') as run:
            suite.capture(self.root, 'shared', '/native', '/config')
            suite.capture(self.root, 'markers', '/native', '/config')
        shared, markers = (call.args[0] for call in run.call_args_list)
        self.assertNotIn('--startup-settle-ms', shared)
        self.assertNotIn('--lifecycle-probes', shared)
        self.assertEqual(shared[shared.index('--only') + 1].split(','), list(check.DEFAULT))
        self.assertIn('--lifecycle-probes', markers)
        self.assertEqual(markers[markers.index('--startup-settle-ms') + 1], '1500')
        self.assertEqual(len(set(markers[markers.index('--only') + 1].split(','))), 5)

    def test_suite_rejects_missing_candidate_or_immediate_submission(self):
        self.report['protocolContext'].update(lifecycleResearch=True, schemaResearch=False, startupSettleMs=0)
        self.report['verdict'] = {'nativeCapturesComplete': True, 'harnessInvoked': True,
                                  'nativeStable': False, 'parityEstablished': False}
        self.report['captures'].pop('example/harness')
        (self.root / 'report.json').write_text(json.dumps(self.report))
        with patch.dict(suite.GROUPS, markers=(('example',), 1500)):
            errors = suite.check_group(self.root, 'markers')['errors']
        self.assertEqual(set(errors), {'schedule', 'example'})
        self.assertIn('example/harness', errors['example'])

    def test_suite_rejects_mixed_builds_and_propagates_group_failures(self):
        shared = {'nativeSha256': 'a', 'cliSha256': 'b', 'configSha256': 'c', 'errors': {}, 'requestErrors': {}}
        markers = dict(shared, errors={'example': 'unexpected order'})
        with patch.object(suite, 'check_group', side_effect=[shared, markers]):
            self.assertFalse(suite.check_pair('shared', 'markers')['stdoutPassed'])
        for key in ('nativeSha256', 'cliSha256', 'configSha256'):
            with patch.object(suite, 'check_group', side_effect=[shared, {**shared, key: 'other'}]):
                with self.assertRaisesRegex(ValueError, key):
                    suite.check_pair('shared', 'markers')


if __name__ == '__main__':
    unittest.main()
