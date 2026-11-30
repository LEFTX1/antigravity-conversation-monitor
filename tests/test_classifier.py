"""Unit tests for badge formatting, interruption classification, and tail transcript inspection."""

from __future__ import annotations

import json
import os
import shutil
import sys
import tempfile
import unittest

SCRIPTS_DIR = os.path.join(os.path.dirname(os.path.dirname(os.path.abspath(__file__))), "scripts")
if SCRIPTS_DIR not in sys.path:
    sys.path.insert(0, SCRIPTS_DIR)

from monitor.classifier import (  # noqa: E402
    classify_interruption,
    compose_title,
    inspect_tail_interruption,
    read_persisted_input_drafts,
    strip_status_badges,
)
from monitor.config import DEFAULT_CONFIG  # noqa: E402
from monitor.rpc import extract_queued_user_messages  # noqa: E402


class TestClassifier(unittest.TestCase):
    def test_quota_classification(self) -> None:
        samples = [
            "RESOURCE_EXHAUSTED: quota exceeded",
            "HTTP 429 Too Many Requests",
            "UNAVAILABLE (code 503): No capacity available for model gemini-4-neon-high",
            "达到额度限制",
        ]
        for msg in samples:
            reason, detail = classify_interruption(msg)
            self.assertEqual(reason, "quota", msg)
            self.assertTrue(detail)

        reason, _ = classify_interruption("", "MAX_TOKEN_BUDGET_EXCEEDED")
        self.assertEqual(reason, "quota")

    def test_network_classification(self) -> None:
        samples = [
            "stream reading error: unexpected EOF",
            "The stream was interrupted. Please continue the task you were working on.",
            "net/http: TLS handshake timeout",
            "wsarecv: An existing connection was forcibly closed",
            "INTERNAL (code 500): Internal error encountered.",
            "request failed (code 502): Bad Gateway",
            "stream idle timeout (5m0s): context deadline exceeded",
        ]
        for msg in samples:
            reason, detail = classify_interruption(msg)
            self.assertEqual(reason, "network", msg)
            self.assertTrue(detail)

    def test_non_interruptions_ignored(self) -> None:
        cases = [
            ("", "USER_CANCELED"),
            ("", "NO_TOOL_CALL"),
            ("Your previous response was blocked by content safety filters", "ERROR"),
            ("Malformed function call: Failed to parse function call", "ERROR"),
            ("tool call denied by pre-tool hook", "ERROR"),
        ]
        for msg, term in cases:
            reason, detail = classify_interruption(msg, term)
            self.assertIsNone(reason, f"Unexpected {reason} for ({msg}, {term})")
            self.assertEqual(detail, "")

    def test_generic_error_termination_falls_back(self) -> None:
        reason, detail = classify_interruption("未知后端中断", "ERROR")
        self.assertEqual(reason, "quota_or_network")
        self.assertEqual(detail, "未知后端中断")

    def test_strip_and_compose_badges(self) -> None:
        cfg_left = dict(DEFAULT_CONFIG, interrupted_badge_pos="left")
        cfg_right = dict(DEFAULT_CONFIG, interrupted_badge_pos="right")

        self.assertEqual(strip_status_badges("🟢 任务一"), "任务一")
        self.assertEqual(strip_status_badges("🔵 任务一"), "任务一")
        self.assertEqual(strip_status_badges("🟢🔵 任务一"), "任务一")
        self.assertEqual(strip_status_badges("🟡🔵 任务一"), "任务一")
        self.assertEqual(strip_status_badges("🔵 任务一 🟡"), "任务一")
        self.assertEqual(strip_status_badges("🟡 任务一"), "任务一")
        self.assertEqual(strip_status_badges("任务一 🟡"), "任务一")
        self.assertEqual(strip_status_badges("🟠400k 任务一 [🔴500k]"), "任务一")

        self.assertEqual(compose_title("任务一", "RUN_STATE_RUNNING", False, cfg_left), "🟢 任务一")
        self.assertEqual(compose_title("任务一", "RUN_STATE_RUNNING", False, cfg_left, has_bg_task=True), "🟢🔵 任务一")
        self.assertEqual(compose_title("任务一", "RUN_STATE_CANCELLING", True, cfg_left), "任务一")
        self.assertEqual(compose_title("任务一", "RUN_STATE_CANCELLING", False, cfg_left, has_bg_task=True), "🔵 任务一")
        self.assertEqual(compose_title("任务一", "RUN_STATE_IDLE", True, cfg_left), "🟡 任务一")
        self.assertEqual(compose_title("任务一", "RUN_STATE_IDLE", True, cfg_left, has_bg_task=True), "🟡🔵 任务一")
        self.assertEqual(compose_title("任务一", "RUN_STATE_IDLE", True, cfg_right), "任务一 🟡")
        self.assertEqual(compose_title("任务一", "RUN_STATE_IDLE", True, cfg_right, has_bg_task=True), "🔵 任务一 🟡")
        self.assertEqual(compose_title("任务一", "RUN_STATE_IDLE", False, cfg_left, has_bg_task=True), "🔵 任务一")
        self.assertEqual(compose_title("任务一", "RUN_STATE_IDLE", False, cfg_left), "任务一")

    def test_inspect_tail_interruption_variants(self) -> None:
        tmp_dir = tempfile.mkdtemp(prefix="cm_tail_")
        try:
            cid = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee"
            logs_dir = os.path.join(tmp_dir, "brain", cid, ".system_generated", "logs")
            os.makedirs(logs_dir, exist_ok=True)
            t_path = os.path.join(logs_dir, "transcript.jsonl")

            def write_steps(steps: list[dict]) -> None:
                with open(t_path, "w", encoding="utf-8") as fp:
                    for item in steps:
                        fp.write(json.dumps(item) + "\n")

            # Explicit error message at tail
            write_steps([
                {"step_index": 1, "type": "ERROR_MESSAGE", "status": "DONE", "error": "HTTP 429 rate limit", "created_at": "2026-11-29T09:00:00Z"},
                {"step_index": 2, "type": "SYSTEM_MESSAGE", "status": "DONE", "content": "ignored"},
            ])
            res = inspect_tail_interruption(cid, app_data_roots=[tmp_dir])
            self.assertIsNotNone(res)
            self.assertEqual(res["kind"], "explicit")
            self.assertEqual(res["reason"], "quota")

            # Incomplete tail after non-terminal tool call
            write_steps([
                {"step_index": 3, "type": "PLANNER_RESPONSE", "status": "DONE", "tool_calls": [{"name": "run_command"}], "created_at": "2026-11-29T09:01:00Z"},
                {"step_index": 4, "type": "GENERIC", "status": "DONE", "created_at": "2026-11-29T09:01:05Z"},
            ])
            res = inspect_tail_interruption(cid, app_data_roots=[tmp_dir])
            self.assertIsNotNone(res)
            self.assertEqual(res["kind"], "incomplete")

            # Terminal/interactive tool call is NOT incomplete
            write_steps([
                {"step_index": 5, "type": "PLANNER_RESPONSE", "status": "DONE", "tool_calls": [{"name": "ask_question"}], "created_at": "2026-11-29T09:02:00Z"},
                {"step_index": 6, "type": "GENERIC", "status": "DONE", "created_at": "2026-11-29T09:02:05Z"},
            ])
            self.assertIsNone(inspect_tail_interruption(cid, app_data_roots=[tmp_dir]))

            # Normal final PLANNER_RESPONSE without tool calls
            write_steps([
                {"step_index": 7, "type": "PLANNER_RESPONSE", "status": "DONE", "content": "All done", "created_at": "2026-11-29T09:03:00Z"},
            ])
            self.assertIsNone(inspect_tail_interruption(cid, app_data_roots=[tmp_dir]))
        finally:
            shutil.rmtree(tmp_dir, ignore_errors=True)

    def test_read_persisted_input_drafts(self) -> None:
        tmp_dir = tempfile.mkdtemp(prefix="cm_draft_")
        try:
            storage_path = os.path.join(tmp_dir, "app_storage.json")
            payload = {
                "cid-text": {
                    "editorStateJson": {
                        "root": {
                            "type": "root",
                            "children": [
                                {"type": "paragraph", "children": [{"type": "text", "text": "继续修复这个问题"}]}
                            ],
                        }
                    },
                    "media": [],
                },
                "cid-media": {
                    "editorStateJson": {"root": {"type": "root", "children": [{"type": "paragraph", "children": []}]}},
                    "media": [{"mediaId": "m1"}],
                },
                "cid-empty": {
                    "editorStateJson": {
                        "root": {
                            "type": "root",
                            "children": [{"type": "paragraph", "children": [{"type": "text", "text": "   "}]}],
                        }
                    },
                    "media": [],
                },
                "__home__": {
                    "editorStateJson": {
                        "root": {
                            "type": "root",
                            "children": [{"type": "paragraph", "children": [{"type": "text", "text": "ignored"}]}],
                        }
                    },
                    "media": [],
                },
            }
            with open(storage_path, "w", encoding="utf-8") as fp:
                json.dump({"conversation-input-drafts": json.dumps(payload)}, fp)

            drafts = read_persisted_input_drafts([storage_path])
            self.assertIn("cid-text", drafts)
            self.assertIn("继续修复这个问题", drafts["cid-text"])
            self.assertEqual(drafts["cid-media"], "输入框中有未发送内容")
            self.assertNotIn("cid-empty", drafts)
            self.assertNotIn("__home__", drafts)
        finally:
            shutil.rmtree(tmp_dir, ignore_errors=True)

    def test_extract_queued_user_messages(self) -> None:
        upd = {
            "pendingAgentMessagesUpdate": {
                "pendingAgentMessages": [
                    {"id": "sys-1", "sender": "cid/task-1", "hideFromUser": True, "content": "canceled"},
                    {"id": "usr-1", "sender": "user", "stepPayload": "abc", "deliveryStrategy": "MESSAGE_DELIVERY_STRATEGY_WHEN_IDLE"},
                ]
            }
        }
        msgs = extract_queued_user_messages(upd)
        self.assertEqual(len(msgs), 1)
        self.assertEqual(msgs[0]["id"], "usr-1")


if __name__ == "__main__":
    unittest.main()
