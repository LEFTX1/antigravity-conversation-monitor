"""Unit tests for monitor.translator (detection, terminology post-processing, caching, and migration)."""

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

from monitor import translator  # noqa: E402


class TestTranslator(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp_dir = tempfile.mkdtemp(prefix="cm_tr_")
        self.data_dir = os.path.join(self.tmp_dir, "data")
        os.makedirs(self.data_dir, exist_ok=True)
        translator._FAILED_BACKOFF.clear()

    def tearDown(self) -> None:
        translator._FAILED_BACKOFF.clear()
        shutil.rmtree(self.tmp_dir, ignore_errors=True)

    def test_has_cjk_and_needs_translation(self) -> None:
        self.assertTrue(translator.has_cjk("修复登录 Bug"))
        self.assertFalse(translator.has_cjk("Fix Login Bug"))

        self.assertTrue(translator.needs_translation("Fix Login Bug"))
        self.assertTrue(translator.needs_translation("🟢 Fix Login Bug"))
        self.assertFalse(translator.needs_translation("修复登录 Bug"))
        self.assertFalse(translator.needs_translation(""))
        self.assertFalse(translator.needs_translation("https://github.com/LEFTX1/repo"))
        self.assertFalse(translator.needs_translation("C:\\Users\\Administrator\\project"))
        self.assertFalse(translator.needs_translation("141b3040-729a-45e4-b956-35b44c5fa094"))
        self.assertFalse(translator.needs_translation("12345"))

    def test_post_process_terminology_and_prefix(self) -> None:
        self.assertEqual(
            translator.post_process_translation('  "反重力 驱动器 E 令牌 优化"  '),
            "Antigravity E 盘 Token 优化",
        )
        self.assertEqual(
            translator.post_process_translation("🟢🔵 代理：GitHub 发布 v2.0.0", original="AGENTS: GitHub Release v2.0.0"),
            "AGENTS：GitHub 发布 v2.0.0",
        )

    def test_cache_hit_offline_and_mismatch_fallback(self) -> None:
        calls: list[list[str]] = []

        def fake_translate(lines: list[str], _timeout: float) -> list[str]:
            calls.append(list(lines))
            if len(lines) > 1:
                # Simulate line count mismatch on multi-line batch
                return ["only one line"]
            mapping = {
                "Fix Login Bug": "修复登录 Bug",
                "Add Dark Mode": "添加深色模式",
            }
            return [mapping.get(lines[0], lines[0])]

        res1 = translator.translate_clean_titles(
            ["🟢 Fix Login Bug", "Add Dark Mode", "修复完成"],
            self.data_dir,
            allow_network=True,
            translate_fn=fake_translate,
        )
        self.assertEqual(res1, {"Fix Login Bug": "修复登录 Bug", "Add Dark Mode": "添加深色模式"})
        # Initial batch call + 2 per-item fallback calls due to mismatch
        self.assertEqual(len(calls), 3)

        # Second call (even offline) hits cache without calling translate_fn
        res2 = translator.translate_clean_titles(
            ["Fix Login Bug", "Add Dark Mode"],
            self.data_dir,
            allow_network=False,
            translate_fn=fake_translate,
        )
        self.assertEqual(res2, {"Fix Login Bug": "修复登录 Bug", "Add Dark Mode": "添加深色模式"})
        self.assertEqual(len(calls), 3)

    def test_network_failure_backoff(self) -> None:
        attempts = 0

        def failing_translate(_lines: list[str], _timeout: float) -> list[str]:
            nonlocal attempts
            attempts += 1
            raise OSError("network down")

        r1 = translator.translate_clean_titles(
            ["Transient Failure Title"],
            self.data_dir,
            allow_network=True,
            translate_fn=failing_translate,
        )
        r2 = translator.translate_clean_titles(
            ["Transient Failure Title"],
            self.data_dir,
            allow_network=True,
            translate_fn=failing_translate,
        )
        self.assertEqual(r1, {})
        self.assertEqual(r2, {})
        self.assertEqual(attempts, 1)

    def test_legacy_cache_migration_strips_badges(self) -> None:
        legacy_path = os.path.join(self.tmp_dir, "legacy_cache.json")
        with open(legacy_path, "w", encoding="utf-8") as fp:
            json.dump(
                {
                    "🟢 Fix Connection Error": "🟢 修复连接错误",
                    "🟢🔵 AGENTS：GitHub Release v2.0.0": "🟢🔵 代理：GitHub 发布 v2.0.0",
                    "🟢 12345": "12345",
                    "🟢 添加预览图": "🟢 添加预览图",
                },
                fp,
                ensure_ascii=False,
            )

        migrated = translator.load_translation_cache(self.data_dir, legacy_path=legacy_path)
        self.assertEqual(migrated["Fix Connection Error"], "修复连接错误")
        self.assertEqual(migrated["AGENTS：GitHub Release v2.0.0"], "AGENTS：GitHub 发布 v2.0.0")
        self.assertNotIn("12345", migrated)
        self.assertNotIn("🟢 添加预览图", migrated)
        self.assertTrue(os.path.isfile(os.path.join(self.data_dir, translator.TRANSLATION_CACHE_FILENAME)))


if __name__ == "__main__":
    unittest.main()
