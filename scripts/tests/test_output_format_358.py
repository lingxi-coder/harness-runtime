"""Fail-closed checks for the focused CLI stdout comparison."""
import json
import tempfile
import unittest
from hashlib import sha256
from pathlib import Path

import output_format_358 as check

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


if __name__ == '__main__':
    unittest.main()
