import unittest

from check_sdk_output_audit import check_invocation


class SdkOutputAuditTest(unittest.TestCase):
    def setUp(self):
        self.control = {
            'argv': ['--bare', '--print', '--verbose', '--output-format', 'stream-json'],
            'sessionId': 'session',
            'channels': {'stdin': {'bytes': 0}},
            'timedOut': False,
            'exit': {'code': 0, 'signal': None},
        }
        self.probe = {**self.control, 'argv': ['--allowedTools=Bash', *self.control['argv']]}

    def test_standalone_denial_adds_only_the_bare_bash_request(self):
        check_invocation(self.probe, self.control, 'permission-deny-none', True)
        with self.assertRaises(ValueError):
            check_invocation(self.control, self.control, 'permission-deny-none', True)
        for flag in ('--sdk-output-compatibility=lingxi', '--disallowedTools=Bash', '--allowedTools=Bash'):
            with self.subTest(flag=flag), self.assertRaises(ValueError):
                check_invocation({**self.probe, 'argv': [*self.probe['argv'], flag]},
                                 self.control, 'permission-deny-none', True)

    def test_rejects_unrelated_sessions_stdin_or_exits(self):
        for change in ({'sessionId': 'another'}, {'channels': {'stdin': {'bytes': 1}}},
                       {'timedOut': True}, {'exit': {'code': 1, 'signal': None}}):
            with self.subTest(change=change), self.assertRaises(ValueError):
                check_invocation({**self.probe, **change}, self.control, 'permission-deny-none', True)


if __name__ == '__main__':
    unittest.main()
