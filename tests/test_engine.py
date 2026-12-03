"""Lifecycle and state-reconciliation tests for monitor.engine."""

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

import monitor.classifier as classifier_mod  # noqa: E402
import monitor.config as config_mod  # noqa: E402
import monitor.engine as engine_mod  # noqa: E402


class TestEngineLifecycle(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp_dir = tempfile.mkdtemp(prefix="cm_engine_")
        self.app_root = os.path.join(self.tmp_dir, "app")
        self.data_dir = os.path.join(self.tmp_dir, "data")
        os.makedirs(self.data_dir, exist_ok=True)

        self.cid = "11111111-2222-3333-4444-555555555555"
        self.child_cid = "99999999-2222-3333-4444-555555555555"
        self.untitled_cid = "22222222-2222-3333-4444-555555555555"

        logs_dir = os.path.join(self.app_root, "brain", self.cid, ".system_generated", "logs")
        os.makedirs(logs_dir, exist_ok=True)
        self.transcript_path = os.path.join(logs_dir, "transcript.jsonl")

        self.conv_db = {
            self.cid: {
                "id": self.cid,
                "metadata": {"createTime": "2026-11-29T09:00:00Z", "rootConversationId": self.cid},
                "annotations": {"title": "测试任务", "pinned": False},
                "state": {"runState": "RUN_STATE_IDLE", "summary": "测试任务", "updateTime": "2026-11-29T09:00:00Z"},
            },
            self.untitled_cid: {
                "id": self.untitled_cid,
                "metadata": {"createTime": "2026-11-29T09:00:00Z", "rootConversationId": self.untitled_cid},
                "annotations": {"title": "", "pinned": False},
                "state": {"runState": "RUN_STATE_IDLE", "summary": "自动摘要标题", "updateTime": "2026-11-29T09:00:00Z"},
            },
            self.child_cid: {
                "id": self.child_cid,
                "metadata": {
                    "createTime": "2026-11-29T09:00:00Z",
                    "parentConversationId": self.cid,
                    "rootConversationId": self.cid,
                },
                "annotations": {"title": "子代理任务", "pinned": False},
                "state": {"runState": "RUN_STATE_RUNNING", "summary": "子代理", "updateTime": "2026-11-29T09:00:00Z"},
            },
        }

        self.app_storage_path = os.path.join(self.tmp_dir, "app_storage.json")
        self.queued_by_cid: dict[str, list[dict]] = {}
        self.bg_tasks_by_cid: dict[str, list[dict]] = {}
        self.traj_db: dict[str, dict] = {}

        self._orig_find = engine_mod.find_language_server_info
        self._orig_rpc = engine_mod.rpc_conversation
        self._orig_list = engine_mod.list_all_conversations
        self._orig_stream = engine_mod.stream_agent_state_snapshot
        self._orig_bg_tasks = engine_mod.list_background_tasks
        self._orig_trajs = engine_mod.list_cascade_trajectories
        self._orig_roots = classifier_mod.APP_DATA_ROOTS
        self._orig_storage = classifier_mod.APP_STORAGE_PATHS

        def fake_find(force_refresh: bool = False, data_dir: str | None = None) -> tuple[str, str]:
            return "127.0.0.1:9999", "fake-csrf"

        def fake_rpc(method: str, payload: dict, addr: str | None = None, csrf: str | None = None) -> dict:
            if method == "GetConversation":
                return self.conv_db[payload["conversationId"]]
            if method == "UpdateConversation":
                conv = self.conv_db[payload["conversationId"]]
                conv["annotations"].update(payload.get("annotations") or {})
                return conv
            return {}

        def fake_list(addr: str, csrf: str, page_size: int = 50, max_pages: int = 1) -> list[dict]:
            return list(self.conv_db.values())

        def fake_stream(cid: str, addr: str | None = None, csrf: str | None = None, timeout: float = 2.0) -> dict:
            return {"pendingAgentMessagesUpdate": {"pendingAgentMessages": list(self.queued_by_cid.get(cid) or [])}}

        def fake_bg_tasks(addr: str | None = None, csrf: str | None = None, timeout: float = 3.0) -> dict[str, list[dict]]:
            return {k: list(v) for k, v in self.bg_tasks_by_cid.items() if v}

        def fake_trajectories(addr: str | None = None, csrf: str | None = None, timeout: float = 3.0) -> dict[str, dict]:
            res: dict[str, dict] = {}
            for cid, conv in self.conv_db.items():
                extra = self.traj_db.get(cid) or {}
                ann = dict(conv.get("annotations") or {})
                ann.update(extra.get("annotations") or {})
                res[cid] = {
                    "trajectoryMetadata": dict(conv.get("metadata") or {}),
                    "annotations": ann,
                    "lastUserInputTime": extra.get("lastUserInputTime", "2026-11-29T09:00:00Z"),
                    "lastUserInputStepIndex": extra.get("lastUserInputStepIndex", 1),
                    "lastModifiedTime": (conv.get("state") or {}).get("updateTime") or "2026-11-29T09:00:00Z",
                }
            return res

        engine_mod.find_language_server_info = fake_find
        engine_mod.rpc_conversation = fake_rpc
        engine_mod.list_all_conversations = fake_list
        engine_mod.stream_agent_state_snapshot = fake_stream
        engine_mod.list_background_tasks = fake_bg_tasks
        engine_mod.list_cascade_trajectories = fake_trajectories
        classifier_mod.APP_DATA_ROOTS = (self.app_root,)
        classifier_mod.APP_STORAGE_PATHS = (self.app_storage_path,)

    def tearDown(self) -> None:
        engine_mod.find_language_server_info = self._orig_find
        engine_mod.rpc_conversation = self._orig_rpc
        engine_mod.list_all_conversations = self._orig_list
        engine_mod.stream_agent_state_snapshot = self._orig_stream
        engine_mod.list_background_tasks = self._orig_bg_tasks
        engine_mod.list_cascade_trajectories = self._orig_trajs
        classifier_mod.APP_DATA_ROOTS = self._orig_roots
        classifier_mod.APP_STORAGE_PATHS = self._orig_storage
        shutil.rmtree(self.tmp_dir, ignore_errors=True)

    def _write_transcript(self, entry: dict) -> None:
        with open(self.transcript_path, "w", encoding="utf-8") as fp:
            fp.write(json.dumps(entry) + "\n")

    def test_running_interrupted_resume_and_clear_lifecycle(self) -> None:
        # 1. Start running -> pinned + 🟢; child conversation remains untouched
        self.conv_db[self.cid]["state"]["runState"] = "RUN_STATE_RUNNING"
        engine_mod.sync_all(self.data_dir, hint_cid=self.cid, hint_mode="running", fast_only=True)
        self.assertTrue(self.conv_db[self.cid]["annotations"]["pinned"])
        self.assertEqual(self.conv_db[self.cid]["annotations"]["title"], "🟢 测试任务")
        engine_mod.sync_all(self.data_dir)
        self.assertFalse(self.conv_db[self.child_cid]["annotations"]["pinned"])
        self.assertEqual(self.conv_db[self.child_cid]["annotations"]["title"], "子代理任务")

        # 2. Stop due to quota -> stays pinned awaiting user click; marks 🟡 on left
        self.conv_db[self.cid]["state"]["runState"] = "RUN_STATE_IDLE"
        self._write_transcript({
            "step_index": 10,
            "type": "ERROR_MESSAGE",
            "status": "DONE",
            "error": "RESOURCE_EXHAUSTED: quota exceeded",
            "created_at": "2026-11-29T09:01:00Z",
        })
        engine_mod.sync_all(
            self.data_dir,
            hint_cid=self.cid,
            hint_mode="stopping",
            fast_only=True,
            stop_info={"termination_reason": "ERROR", "error": "RESOURCE_EXHAUSTED: quota exceeded"},
        )
        self.assertTrue(self.conv_db[self.cid]["annotations"]["pinned"])
        self.assertEqual(self.conv_db[self.cid]["annotations"]["title"], "🟡 测试任务")

        # 3. Switch 🟡 position to right -> updates title immediately
        engine_mod.update_config(self.data_dir, interrupted_badge_pos="right")
        self.assertEqual(self.conv_db[self.cid]["annotations"]["title"], "测试任务 🟡")

        # 4. Resume running -> 🟡 disappears immediately, becomes 🟢 + pinned
        self.conv_db[self.cid]["state"]["runState"] = "RUN_STATE_RUNNING"
        engine_mod.sync_all(self.data_dir, hint_cid=self.cid, hint_mode="running", fast_only=True)
        self.assertTrue(self.conv_db[self.cid]["annotations"]["pinned"])
        self.assertEqual(self.conv_db[self.cid]["annotations"]["title"], "🟢 测试任务")

        # 5. Normal stop -> clean title, stays pinned until clicked and switched away
        self.conv_db[self.cid]["state"]["runState"] = "RUN_STATE_IDLE"
        self._write_transcript({
            "step_index": 11,
            "type": "PLANNER_RESPONSE",
            "status": "DONE",
            "content": "done",
            "created_at": "2026-11-29T09:02:00Z",
        })
        engine_mod.sync_all(
            self.data_dir,
            hint_cid=self.cid,
            hint_mode="stopping",
            fast_only=True,
            stop_info={"termination_reason": "NO_TOOL_CALL", "error": ""},
        )
        self.assertTrue(self.conv_db[self.cid]["annotations"]["pinned"])
        self.assertEqual(self.conv_db[self.cid]["annotations"]["title"], "测试任务")

        self.traj_db[self.cid] = {"annotations": {"lastUserViewTime": "2026-11-29T09:02:30Z"}}
        engine_mod.sync_all(self.data_dir)
        self.assertTrue(self.conv_db[self.cid]["annotations"]["pinned"])
        self.traj_db[self.untitled_cid] = {"annotations": {"lastUserViewTime": "2026-11-29T09:02:45Z"}}
        engine_mod.sync_all(self.data_dir)
        self.assertFalse(self.conv_db[self.cid]["annotations"]["pinned"])

        # 6. Network interruption -> clear_interrupted prevents re-marking the same step
        self._write_transcript({
            "step_index": 12,
            "type": "ERROR_MESSAGE",
            "status": "DONE",
            "error": "stream reading error: unexpected EOF",
            "created_at": "2026-11-29T09:03:00Z",
        })
        engine_mod.sync_all(
            self.data_dir,
            hint_cid=self.cid,
            hint_mode="stopping",
            fast_only=True,
            stop_info={"termination_reason": "ERROR", "error": "stream reading error: unexpected EOF"},
        )
        self.assertEqual(self.conv_db[self.cid]["annotations"]["title"], "测试任务 🟡")
        engine_mod.clear_interrupted(self.data_dir, self.cid)
        self.assertEqual(self.conv_db[self.cid]["annotations"]["title"], "测试任务")
        engine_mod.sync_all(self.data_dir)
        self.assertEqual(self.conv_db[self.cid]["annotations"]["title"], "测试任务")

    def test_cancelling_never_pins_or_marks_yellow(self) -> None:
        self.conv_db[self.cid]["state"]["runState"] = "RUN_STATE_CANCELLING"
        engine_mod.sync_all(self.data_dir)
        self.assertFalse(self.conv_db[self.cid]["annotations"]["pinned"])
        self.assertEqual(self.conv_db[self.cid]["annotations"]["title"], "测试任务")

        self.conv_db[self.cid]["state"]["runState"] = "RUN_STATE_IDLE"
        engine_mod.sync_all(
            self.data_dir,
            hint_cid=self.cid,
            hint_mode="stopping",
            fast_only=True,
            stop_info={"termination_reason": "USER_CANCELED", "error": ""},
        )
        self.assertEqual(self.conv_db[self.cid]["annotations"]["title"], "测试任务")

    def test_untitled_conversation_preserves_clean_title_never_wipes_to_empty(self) -> None:
        self.conv_db[self.untitled_cid]["state"]["runState"] = "RUN_STATE_RUNNING"
        engine_mod.sync_all(self.data_dir)
        self.assertEqual(self.conv_db[self.untitled_cid]["annotations"]["title"], "🟢 自动摘要标题")

        # Simulate summary disappearing (e.g. /compact or restart) before stopping
        self.conv_db[self.untitled_cid]["state"]["summary"] = ""
        self.conv_db[self.untitled_cid]["state"]["runState"] = "RUN_STATE_IDLE"
        engine_mod.sync_all(
            self.data_dir,
            hint_cid=self.untitled_cid,
            hint_mode="stopping",
            fast_only=True,
            stop_info={"termination_reason": "ERROR", "error": "HTTP 429 quota"},
        )
        self.assertEqual(self.conv_db[self.untitled_cid]["annotations"]["title"], "🟡 自动摘要标题")

        engine_mod.restore_all_managed(self.data_dir)
        self.assertEqual(self.conv_db[self.untitled_cid]["annotations"]["title"], "自动摘要标题")

    def test_auto_translate_strips_badges_and_preserves_state(self) -> None:
        en_cid = "33333333-2222-3333-4444-555555555555"
        self.conv_db[en_cid] = {
            "id": en_cid,
            "metadata": {"createTime": "2026-11-29T09:00:00Z", "rootConversationId": en_cid},
            "annotations": {"title": "Fix Login Bug", "pinned": False},
            "state": {"runState": "RUN_STATE_RUNNING", "summary": "Fix Login Bug", "updateTime": "2026-11-29T09:00:00Z"},
        }

        orig_tr = engine_mod.translate_clean_titles
        try:
            def fake_tr(titles, data_dir, allow_network=True, timeout=5.0, max_batch=10, translate_fn=None):
                mapping = {"Fix Login Bug": "修复登录 Bug", "Add Dark Mode": "添加深色模式"}
                return {t: mapping[t] for t in titles if t in mapping}

            engine_mod.translate_clean_titles = fake_tr

            # 1. Running English title -> translated & badged with 🟢
            engine_mod.sync_all(self.data_dir)
            self.assertEqual(self.conv_db[en_cid]["annotations"]["title"], "🟢 修复登录 Bug")
            self.assertTrue(self.conv_db[en_cid]["annotations"]["pinned"])

            # 2. Stopping -> retains clean Chinese title (never wiped)
            self.conv_db[en_cid]["state"]["runState"] = "RUN_STATE_IDLE"
            self.conv_db[en_cid]["state"]["summary"] = ""
            engine_mod.sync_all(self.data_dir)
            self.assertEqual(self.conv_db[en_cid]["annotations"]["title"], "修复登录 Bug")

            # 3. Disabling auto_translate leaves new English titles untouched
            en_cid2 = "44444444-2222-3333-4444-555555555555"
            self.conv_db[en_cid2] = {
                "id": en_cid2,
                "metadata": {"createTime": "2026-11-29T09:05:00Z", "rootConversationId": en_cid2},
                "annotations": {"title": "Add Dark Mode", "pinned": True},
                "state": {"runState": "RUN_STATE_IDLE", "summary": "Add Dark Mode", "updateTime": "2026-11-29T09:05:00Z"},
            }
            engine_mod.update_config(self.data_dir, auto_translate=False)
            self.assertEqual(self.conv_db[en_cid2]["annotations"]["title"], "Add Dark Mode")

            # 4. Manual translate_all_titles translates English chats & preserves 🔵/pinned
            self.bg_tasks_by_cid[en_cid2] = [{"taskId": "t1", "toolName": "run_command", "summary": "build", "isDaemon": False}]
            res = engine_mod.translate_all_titles(self.data_dir)
            self.assertTrue(res["ok"])
            self.assertEqual(res["translated"], 1)
            self.assertEqual(self.conv_db[en_cid2]["annotations"]["title"], "🔵 添加深色模式")
            self.assertTrue(self.conv_db[en_cid2]["annotations"]["pinned"])
        finally:
            engine_mod.translate_clean_titles = orig_tr

    def test_legacy_config_migration_drops_removed_keys(self) -> None:
        legacy_state = {
            "config": {
                "auto_pin": False,
                "notify_on_complete": True,
                "context_warn_tokens": 400000,
                "budget_5h_tokens": 5000000,
            }
        }
        with open(os.path.join(self.data_dir, "state.json"), "w", encoding="utf-8") as fp:
            json.dump(legacy_state, fp)

        loaded = config_mod.load_state(self.data_dir)
        self.assertEqual(set(loaded["config"].keys()), set(config_mod.DEFAULT_CONFIG.keys()))
        self.assertFalse(loaded["config"]["auto_pin"])

    def test_queued_messages_and_persisted_draft_badges_auto_clear(self) -> None:
        # 1. Idle chat with queued user message -> marked 🟡
        self.queued_by_cid[self.cid] = [
            {"id": "q1", "sender": "user", "stepPayload": "x", "deliveryStrategy": "MESSAGE_DELIVERY_STRATEGY_WHEN_IDLE"}
        ]
        engine_mod.sync_all(self.data_dir)
        self.assertEqual(self.conv_db[self.cid]["annotations"]["title"], "🟡 测试任务")
        snap = engine_mod.get_snapshot(self.data_dir)
        row = [r for r in snap["conversations"] if r["id"] == self.cid][0]
        self.assertEqual(row["interruptedReason"], "queued")

        # 2. Manual dismiss hides q1, then new q2 re-marks 🟡
        engine_mod.clear_interrupted(self.data_dir, self.cid)
        self.assertEqual(self.conv_db[self.cid]["annotations"]["title"], "测试任务")
        self.queued_by_cid[self.cid].append({"id": "q2", "sender": "user", "stepPayload": "y"})
        engine_mod.sync_all(self.data_dir)
        self.assertEqual(self.conv_db[self.cid]["annotations"]["title"], "🟡 测试任务")

        # 3. Queue drains -> 🟡 disappears automatically
        self.queued_by_cid[self.cid] = []
        engine_mod.sync_all(self.data_dir)
        self.assertEqual(self.conv_db[self.cid]["annotations"]["title"], "测试任务")

        # 4. Persisted input draft in app_storage.json -> marked 🟡, auto-clears when removed
        drafts = {
            self.cid: {
                "editorStateJson": {
                    "root": {
                        "type": "root",
                        "children": [{"type": "paragraph", "children": [{"type": "text", "text": "未发送草稿"}]}],
                    }
                },
                "media": [],
            }
        }
        with open(self.app_storage_path, "w", encoding="utf-8") as fp:
            json.dump({"conversation-input-drafts": json.dumps(drafts)}, fp)
        engine_mod.sync_all(self.data_dir)
        self.assertEqual(self.conv_db[self.cid]["annotations"]["title"], "🟡 测试任务")

        with open(self.app_storage_path, "w", encoding="utf-8") as fp:
            json.dump({"conversation-input-drafts": "{}"}, fp)
        engine_mod.sync_all(self.data_dir)
        self.assertEqual(self.conv_db[self.cid]["annotations"]["title"], "测试任务")

    def test_background_task_blue_dot_lifecycle(self) -> None:
        # 1. Idle conversation with running background task -> 🔵 added, NOT auto-pinned
        self.bg_tasks_by_cid[self.cid] = [
            {
                "taskId": "bg-1",
                "toolName": "run_command",
                "summary": "Dev server",
                "isDaemon": True,
                "startTime": "2026-11-30T09:00:00Z",
            }
        ]
        engine_mod.sync_all(self.data_dir)
        self.assertFalse(self.conv_db[self.cid]["annotations"]["pinned"])
        self.assertEqual(self.conv_db[self.cid]["annotations"]["title"], "🔵 测试任务")

        snap = engine_mod.get_snapshot(self.data_dir)
        self.assertEqual(snap["counts"]["tasks"], 1)
        row = [r for r in snap["conversations"] if r["id"] == self.cid][0]
        self.assertTrue(row["hasBackgroundTask"])
        self.assertEqual(row["backgroundTasks"][0]["summary"], "Dev server")

        # 2. Running conversation + background task -> 🟢🔵 and auto-pinned
        self.conv_db[self.cid]["state"]["runState"] = "RUN_STATE_RUNNING"
        engine_mod.sync_all(self.data_dir, hint_cid=self.cid, hint_mode="running", fast_only=True)
        self.assertTrue(self.conv_db[self.cid]["annotations"]["pinned"])
        self.assertEqual(self.conv_db[self.cid]["annotations"]["title"], "🟢🔵 测试任务")

        # 3. Interrupted with quota error while task still alive -> stays pinned awaiting click, shows 🟡🔵
        self.conv_db[self.cid]["state"]["runState"] = "RUN_STATE_IDLE"
        engine_mod.sync_all(
            self.data_dir,
            hint_cid=self.cid,
            hint_mode="stopping",
            fast_only=True,
            stop_info={"termination_reason": "ERROR", "error": "HTTP 429 quota"},
        )
        self.assertTrue(self.conv_db[self.cid]["annotations"]["pinned"])
        self.assertEqual(self.conv_db[self.cid]["annotations"]["title"], "🟡🔵 测试任务")

        # Once user clicks this chat and switches to another chat without follow-up -> unpins cleanly while keeping 🔵
        self.traj_db[self.cid] = {"annotations": {"lastUserViewTime": "2026-11-30T09:01:00Z"}}
        engine_mod.sync_all(self.data_dir)
        self.assertTrue(self.conv_db[self.cid]["annotations"]["pinned"])
        self.traj_db[self.untitled_cid] = {"annotations": {"lastUserViewTime": "2026-11-30T09:02:00Z"}}
        engine_mod.sync_all(self.data_dir)
        self.assertFalse(self.conv_db[self.cid]["annotations"]["pinned"])

        engine_mod.update_config(self.data_dir, interrupted_badge_pos="right")
        self.assertEqual(self.conv_db[self.cid]["annotations"]["title"], "🔵 测试任务 🟡")

        # 4. Toggling task_badge hides/shows 🔵
        engine_mod.update_config(self.data_dir, task_badge=False)
        self.assertEqual(self.conv_db[self.cid]["annotations"]["title"], "测试任务 🟡")
        engine_mod.update_config(self.data_dir, task_badge=True)
        self.assertEqual(self.conv_db[self.cid]["annotations"]["title"], "🔵 测试任务 🟡")

        # 5. Background task finishes & interruption cleared -> clean title restored
        self.bg_tasks_by_cid.clear()
        engine_mod.clear_interrupted(self.data_dir, self.cid)
        engine_mod.sync_all(self.data_dir)
        self.assertEqual(self.conv_db[self.cid]["annotations"]["title"], "测试任务")
        snap_after = engine_mod.get_snapshot(self.data_dir)
        self.assertEqual(snap_after["counts"]["tasks"], 0)
        row_after = [r for r in snap_after["conversations"] if r["id"] == self.cid][0]
        self.assertFalse(row_after["hasBackgroundTask"])

    def test_unpin_only_after_click_switch_and_no_followup(self) -> None:
        # 1. User started cid (view 09:00), switched to untitled_cid (view 09:01), then cid finished
        self.traj_db[self.cid] = {
            "annotations": {"lastUserViewTime": "2026-11-30T09:00:00Z"},
            "lastUserInputTime": "2026-11-30T09:00:00Z",
            "lastUserInputStepIndex": 1,
        }
        self.traj_db[self.untitled_cid] = {"annotations": {"lastUserViewTime": "2026-11-30T09:01:00Z"}}

        self.conv_db[self.cid]["state"]["runState"] = "RUN_STATE_RUNNING"
        engine_mod.sync_all(self.data_dir, hint_cid=self.cid, hint_mode="running", fast_only=True)
        self.assertTrue(self.conv_db[self.cid]["annotations"]["pinned"])

        self.conv_db[self.cid]["state"]["runState"] = "RUN_STATE_IDLE"
        engine_mod.sync_all(
            self.data_dir,
            hint_cid=self.cid,
            hint_mode="stopping",
            fast_only=True,
            stop_info={"termination_reason": "NO_TOOL_CALL", "error": ""},
        )
        self.assertTrue(self.conv_db[self.cid]["annotations"]["pinned"])

        # Switching untitled_cid even later without clicking cid MUST keep cid pinned
        self.traj_db[self.untitled_cid]["annotations"]["lastUserViewTime"] = "2026-11-30T09:01:30Z"
        engine_mod.sync_all(self.data_dir)
        self.assertTrue(self.conv_db[self.cid]["annotations"]["pinned"])
        snap1 = engine_mod.get_snapshot(self.data_dir)
        row1 = [r for r in snap1["conversations"] if r["id"] == self.cid][0]
        self.assertEqual(row1["pinHoldPhase"], "awaiting_click")

        # 2. User clicks cid (09:02:00Z) -> still stays pinned while viewing cid
        self.traj_db[self.cid]["annotations"]["lastUserViewTime"] = "2026-11-30T09:02:00Z"
        engine_mod.sync_all(self.data_dir)
        self.assertTrue(self.conv_db[self.cid]["annotations"]["pinned"])
        snap2 = engine_mod.get_snapshot(self.data_dir)
        row2 = [r for r in snap2["conversations"] if r["id"] == self.cid][0]
        self.assertEqual(row2["pinHoldPhase"], "viewing")

        # 3a. User sends a queued follow-up prompt and switches to untitled_cid -> stays pinned!
        self.queued_by_cid[self.cid] = [
            {"id": "q-followup", "sender": "user", "stepPayload": "continue"}
        ]
        self.traj_db[self.untitled_cid]["annotations"]["lastUserViewTime"] = "2026-11-30T09:03:00Z"
        engine_mod.sync_all(self.data_dir)
        self.assertTrue(self.conv_db[self.cid]["annotations"]["pinned"])

        # 3b. Queued prompt drains & finishes quickly (input timestamp/step bumped) -> still stays pinned awaiting click
        self.queued_by_cid[self.cid] = []
        self.traj_db[self.cid]["lastUserInputTime"] = "2026-11-30T09:03:15Z"
        self.traj_db[self.cid]["lastUserInputStepIndex"] = 5
        engine_mod.sync_all(self.data_dir)
        self.assertTrue(self.conv_db[self.cid]["annotations"]["pinned"])

        # 4. User clicks cid after the follow-up reply (09:04:00Z), sends NO follow-up, then switches away (09:05:00Z) -> UNPIN!
        self.traj_db[self.cid]["annotations"]["lastUserViewTime"] = "2026-11-30T09:04:00Z"
        engine_mod.sync_all(self.data_dir)
        self.assertTrue(self.conv_db[self.cid]["annotations"]["pinned"])

        self.traj_db[self.untitled_cid]["annotations"]["lastUserViewTime"] = "2026-11-30T09:05:00Z"
        engine_mod.sync_all(self.data_dir)
        self.assertFalse(self.conv_db[self.cid]["annotations"]["pinned"])

        # 5. Sole-active case: user is already viewing cid while it runs & finishes, then switches away without follow-up -> UNPIN!
        self.traj_db[self.cid]["annotations"]["lastUserViewTime"] = "2026-11-30T09:06:00Z"
        self.traj_db[self.cid]["lastUserInputTime"] = "2026-11-30T09:06:05Z"
        self.traj_db[self.cid]["lastUserInputStepIndex"] = 7
        self.conv_db[self.cid]["state"]["runState"] = "RUN_STATE_RUNNING"
        engine_mod.sync_all(self.data_dir, hint_cid=self.cid, hint_mode="running", fast_only=True)
        self.assertTrue(self.conv_db[self.cid]["annotations"]["pinned"])

        self.conv_db[self.cid]["state"]["runState"] = "RUN_STATE_IDLE"
        engine_mod.sync_all(self.data_dir)
        self.assertTrue(self.conv_db[self.cid]["annotations"]["pinned"])

        self.traj_db[self.untitled_cid]["annotations"]["lastUserViewTime"] = "2026-11-30T09:07:00Z"
        engine_mod.sync_all(self.data_dir)
        self.assertFalse(self.conv_db[self.cid]["annotations"]["pinned"])


if __name__ == "__main__":
    unittest.main()
