"""Offline integrity checks for the captured 2.1.358 lifecycle fixtures."""

import json
import unittest
from pathlib import Path

from lifecycle_358 import (
    CALLS,
    check_handback,
    check_history,
    check_notification,
    check_request,
    encoded,
    respond,
    resumed_bytes,
)

FIXTURES = Path(__file__).with_name("fixtures")


class LifecycleTest(unittest.TestCase):
    def setUp(self):
        rows = (FIXTURES / "lifecycle_358.jsonl").read_bytes().splitlines()
        self.parent = list(map(json.loads, rows[:-2]))
        self.child = list(map(json.loads, rows[-2:]))
        (self.note,) = [r for r in self.parent if r.get("turnOrigin") == "task_notification"]
        self.notification = json.loads((FIXTURES / "notification_358.json").read_bytes())
        self.raw = (FIXTURES / "resumed_results_358.jsonl").read_bytes()
        self.blocks = list(map(json.loads, self.raw.splitlines()))
        self.foreground = json.loads((FIXTURES / "foreground_358.jsonl").read_bytes())

    def verify(self):
        results = check_history(self.parent, self.child, False)
        check_notification(
            self.note, results[-1], self.notification["wire"], self.notification["duration_ms"]
        )
        return resumed_bytes(results, self.blocks)

    def test_recorded_handoff_and_resumed_bytes(self):
        self.assertEqual(b"".join(line + b"\n" for line in self.verify()), self.raw)
        check_handback(self.foreground)

    def test_parent_sequence_depends_on_accepted_results(self):
        messages = [{"role": "user", "content": "ROOT_PROBE"}]
        for i, block in enumerate(self.blocks):
            reply = respond({"messages": messages}, CALLS)
            self.assertEqual(reply, respond({"messages": messages}, CALLS))
            call = reply[0][0]
            self.assertEqual((call["name"], call["input"]), CALLS[i])
            self.assertEqual(call["id"], block["tool_use_id"])
            messages.append({"role": "user", "content": [block]})
        self.assertEqual(respond({"messages": messages}, CALLS)[1], "end_turn")

    def test_agent_tool_input_does_not_trigger_child_response(self):
        child = {"role": "user", "content": [{"type": "text", "text": "CHILD_PROBE"}]}
        report = self.child[1]["message"]["content"]
        self.assertEqual(respond({"messages": [child]}, CALLS), (report, "end_turn"))
        parent = [r["message"] for r in self.parent[:25]]
        self.assertEqual(
            respond({"messages": parent}, CALLS), ([{"type": "text", "text": "DONE"}], "end_turn")
        )

    def test_raw_request_rejects_changed_escape_spelling(self):
        # The container is synthetic. Only the blocks and notification are captured.
        messages = [{"role": "user", "content": [b]} for b in self.blocks]
        messages.append({"role": "user", "content": self.notification["wire"]})
        messages.append({"role": "user", "content": [{"type": "text", "text": "RESUME_PROBE"}]})
        raw = encoded({"messages": messages})
        results = check_history(self.parent, self.child, False)
        blocks, notification = check_request(raw, results, self.note)
        self.assertEqual(blocks, self.raw.splitlines())
        self.assertEqual(notification, self.notification)
        escaped = raw.replace("🌿".encode(), rb"\ud83c\udf3f", 1)
        self.assertEqual(json.loads(escaped), json.loads(raw))
        with self.assertRaisesRegex(ValueError, "non-exact result"):
            check_request(escaped, results, self.note)

    def test_wrong_tool_result_owner(self):
        self.parent[4]["sourceToolAssistantUUID"] = self.parent[1]["uuid"]
        with self.assertRaisesRegex(ValueError, "unpaired TaskCreate"):
            self.verify()

    def test_swapped_result_id(self):
        self.parent[4]["message"]["content"][0]["tool_use_id"] = "toolu_probe_1"
        with self.assertRaisesRegex(ValueError, "unpaired TaskCreate"):
            self.verify()

    def test_foreign_session(self):
        self.child[0]["sessionId"] = self.foreground["sessionId"]
        with self.assertRaisesRegex(ValueError, "mixed sessions"):
            self.verify()

    def test_wrong_child_agent(self):
        self.child[0]["agentId"] = self.foreground["toolUseResult"]["agentId"]
        with self.assertRaisesRegex(ValueError, "child does not belong"):
            self.verify()

    def test_notification_cannot_replace_human_turn(self):
        self.note["turnPosition"]["turnIndex"] = 1
        with self.assertRaisesRegex(ValueError, "position for turn 2"):
            self.verify()

    def test_wrong_producer(self):
        self.note["origin"]["producer"] = "peer"
        with self.assertRaisesRegex(ValueError, "completion provenance"):
            self.verify()

    def test_mismatched_agent_in_both_xml_and_wire(self):
        original = self.child[0]["agentId"]
        for obj, key in [(self.note["message"], "content"), (self.notification, "wire")]:
            obj[key] = obj[key].replace(original, "other")
        with self.assertRaisesRegex(ValueError, "notification task-id"):
            self.verify()

    def test_missing_non_user_header(self):
        self.notification["wire"] = self.note["message"]["content"]
        with self.assertRaisesRegex(ValueError, "notification envelope"):
            self.verify()

    def test_result_key_order(self):
        self.blocks[0] = dict(reversed(list(self.blocks[0].items())))
        with self.assertRaisesRegex(ValueError, "changed resumed bytes"):
            self.verify()

    def test_agent_trailing_newline(self):
        block = self.blocks[-1]["content"][0]
        block["text"] = block["text"].rstrip("\n")
        with self.assertRaisesRegex(ValueError, "changed resumed bytes"):
            self.verify()

    def test_report_uses_utf16_lengths(self):
        parts = self.foreground["toolResultParts"]
        parts[2]["length"] -= 1
        parts[3]["length"] += 1
        with self.assertRaisesRegex(ValueError, "UTF-16 hand-back boundaries"):
            check_handback(self.foreground)


if __name__ == "__main__":
    unittest.main()
