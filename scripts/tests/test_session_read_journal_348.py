"""Self-contained checks for the two observed denied Read writer schedules."""
import hashlib
import json
from pathlib import Path
import tempfile
import unittest

from session_journal_348 import encoded, message_hashes, request_hash, verify_read_schedule


class ReadJournalTest(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.sid = "44444444-4444-4444-8444-444444444444"
        self.path = self.root / "config/projects/work" / (self.sid + ".jsonl")
        self.path.parent.mkdir(parents=True)
        self.receipt = self.root / "read-receipt.json"
        capture = self.root / "captures/read"
        capture.mkdir(parents=True)
        (capture / "invocation.json").write_bytes(encoded({
            "argv": ["--disallowedTools", "Read(./marker.txt)"], "cwd": "/work",
        }))
        error = "File is in a directory that is denied by your permission settings."
        user = {"role": "user", "content": "seed"}
        tool = {"role": "assistant", "content": [{
            "type": "tool_use", "id": "read", "name": "Read",
            "input": {"file_path": "/work/marker.txt"},
        }]}
        reply = {"role": "user", "content": [{
            "type": "tool_result", "content": f"<tool_use_error>{error}</tool_use_error>",
            "is_error": True, "tool_use_id": "read",
        }]}
        cached = {"role": "user", "content": [
            {**reply["content"][0], "cache_control": {"type": "ephemeral"}}
        ]}
        q1 = {"messages": [user], "system": []}
        q2 = {"messages": [user, tool, cached], "system": []}
        (capture / "request-001.json").write_bytes(encoded(q1))
        (capture / "request-002.json").write_bytes(encoded(q2))
        self.chain = message_hashes(q2)

        def request(identifier, body):
            return {
                "type": "api-request", "sessionId": self.sid, "shapeHash": "s",
                "id": identifier, "params": {"betas": []}, "keep": 0,
                "requestDigest": request_hash(body, []), "tail": message_hashes(body),
            }

        self.prefix = [{"type": "user", "message": user},
                       {"type": "api-request-shape", "shapeHash": "s"}, request("one", q1)]
        self.followup = request("two", q2)
        self.call = {"type": "assistant", "message": tool, "requestRef": "one", "uuid": "a"}
        self.denial = {
            "type": "user", "message": reply, "toolUseResult": "Error: " + error,
            "permissionDecision": {"decision": "reject", "source": "config", "reasonType": "rule",
                                   "ruleSource": "cliArg", "reasonCode": "rule:cliArg"},
            "sourceToolAssistantUUID": "a", "parentUuid": "a", "uuid": "r",
        }
        self.final = {"type": "assistant", "requestRef": "two", "parentUuid": "r"}
        self.blobs = [
            {"type": "api-request-blob", "sessionId": self.sid, "hash": digest, "message": msg}
            for digest, msg in zip(self.chain[1:], [tool, reply])
        ]

    def write(self, *, blobs=False):
        prefix = b"".join(encoded(row) + b"\n" for row in self.prefix)
        inventory = {"type": "tools-used", "tools": ["Read"], "sessionId": self.sid}
        if blobs:
            self.receipt.unlink(missing_ok=True)
            rows = self.blobs + [self.followup, inventory, self.call, self.denial]
        else:
            self.receipt.write_bytes(encoded({
                "observed": True, "request": "one", "prefix_bytes": len(prefix),
                "prefix_sha256": hashlib.sha256(prefix).hexdigest(),
            }))
            delta = {**self.followup, "keep": 1, "base": "one", "tail": self.chain[1:]}
            rows = [inventory, self.call, self.denial, delta]
        self.path.write_bytes(prefix + b"".join(encoded(row) + b"\n" for row in rows + [self.final]))

    def test_both_reference_orders_are_distinct(self):
        self.write()
        verified = verify_read_schedule(self.root, require_receipt=True)
        self.assertEqual(verified["schedule"], "committed-prefix")
        self.assertTrue(verified["receipt_verified"])
        self.write(blobs=True)
        verified = verify_read_schedule(self.root)
        self.assertEqual(verified["schedule"], "blobs-before-request")
        self.assertEqual(verified["blob_lines"], [4, 5])
        with self.assertRaises(AssertionError):
            verify_read_schedule(self.root, require_receipt=True)

    def test_discovery_can_precede_prompt_but_cannot_split_request_group(self):
        self.write(blobs=True)
        lines = self.path.read_bytes().splitlines(keepends=True)
        inventory = lines.pop(6)
        self.path.write_bytes(inventory + b"".join(lines))
        self.assertEqual(verify_read_schedule(self.root)["tools_line"], 1)
        lines.insert(3, inventory)
        self.path.write_bytes(b"".join(lines))
        with self.assertRaises(AssertionError):
            verify_read_schedule(self.root)

    def test_wrong_order_or_extra_blob_bytes_fail(self):
        self.blobs.reverse()
        self.write(blobs=True)
        with self.assertRaises(AssertionError):
            verify_read_schedule(self.root)
        self.blobs.reverse()
        self.blobs[0]["extra"] = None
        self.write(blobs=True)
        with self.assertRaises(AssertionError):
            verify_read_schedule(self.root)

    def test_rejects_incorrect_denial_reference_reason_or_body(self):
        for row, key, bad in [
            (self.denial, "sourceToolAssistantUUID", "foreign"),
            (self.denial["permissionDecision"], "reasonCode", "rule:project"),
            (self.followup, "requestDigest", "unrelated"),
            (self.final, "requestRef", "one"),
        ]:
            with self.subTest(key=key):
                original = row[key]
                row[key] = bad
                self.write()
                with self.assertRaises(AssertionError):
                    verify_read_schedule(self.root)
                row[key] = original

    def test_rejects_late_or_unobserved_receipt(self):
        for field, value in [("observed", False), ("request", "two"), ("prefix_sha256", "wrong")]:
            with self.subTest(field=field):
                self.write()
                receipt = json.loads(self.receipt.read_bytes())
                self.receipt.write_bytes(encoded({**receipt, field: value}))
                with self.assertRaises(AssertionError):
                    verify_read_schedule(self.root, require_receipt=True)

    def test_rejects_mixed_schedule_even_with_correct_history(self):
        self.write(blobs=True)
        lines = self.path.read_bytes().splitlines(keepends=True)
        # Preserve the entire journal chain but move Q2 after the denial.
        lines.insert(-1, lines.pop(5))
        self.path.write_bytes(b"".join(lines))
        with self.assertRaises(AssertionError):
            verify_read_schedule(self.root)


if __name__ == "__main__":
    unittest.main()
