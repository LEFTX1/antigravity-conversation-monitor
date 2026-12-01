"""Unit tests for monitor.updater (semver comparison, caching, zip self-update)."""

from __future__ import annotations

import json
import os
import sys
import tempfile
import unittest
import zipfile

SCRIPTS_DIR = os.path.join(os.path.dirname(os.path.dirname(os.path.abspath(__file__))), "scripts")
if SCRIPTS_DIR not in sys.path:
    sys.path.insert(0, SCRIPTS_DIR)

from monitor import updater  # noqa: E402


class TestMonitorUpdater(unittest.TestCase):
    """Verify update checking, caching, changelog extraction, and safe zip install."""

    def setUp(self) -> None:
        self.tmp_dir = tempfile.mkdtemp(prefix="cm_upd_")
        self.data_dir = os.path.join(self.tmp_dir, "data")
        self.plugin_dir = os.path.join(self.tmp_dir, "plugin")
        os.makedirs(self.data_dir, exist_ok=True)
        os.makedirs(os.path.join(self.plugin_dir, "scripts"), exist_ok=True)
        os.makedirs(os.path.join(self.plugin_dir, "ui"), exist_ok=True)
        with open(os.path.join(self.plugin_dir, "plugin.json"), "w", encoding="utf-8") as fp:
            json.dump(
                {
                    "name": "conversation-monitor",
                    "version": "2.1.0",
                    "repository": "https://github.com/LEFTX1/antigravity-conversation-monitor",
                },
                fp,
            )

    def tearDown(self) -> None:
        import shutil

        shutil.rmtree(self.tmp_dir, ignore_errors=True)

    def test_check_update_and_cache(self) -> None:
        hits = []

        def fake_fetch(url: str, _timeout: float) -> str:
            hits.append(url)
            if "plugin.json" in url:
                return json.dumps({"name": "conversation-monitor", "version": "2.2.0"})
            if "CHANGELOG.md" in url:
                return "## [2.2.0]\n- Faster polling\n"
            raise FileNotFoundError(url)

        r1 = updater.check_plugin_update(self.data_dir, plugin_root=self.plugin_dir, fetch_text=fake_fetch)
        self.assertTrue(r1["ok"])
        self.assertTrue(r1["has_update"])
        self.assertEqual(r1["latest_version"], "2.2.0")
        self.assertIn("Faster polling", r1["release_notes"])
        self.assertEqual(len(hits), 2)

        r2 = updater.check_plugin_update(self.data_dir, plugin_root=self.plugin_dir, fetch_text=fake_fetch)
        self.assertTrue(r2["from_cache"])
        self.assertEqual(len(hits), 2)

    def test_apply_zip_update_preserves_data(self) -> None:
        plugin_data = os.path.join(self.plugin_dir, "data")
        os.makedirs(plugin_data, exist_ok=True)
        with open(os.path.join(plugin_data, "state.json"), "w", encoding="utf-8") as fp:
            fp.write('{"pinned":["abc"]}')

        def fake_download(_url: str, dest_zip: str, _timeout: float) -> None:
            with zipfile.ZipFile(dest_zip, "w") as zf:
                zf.writestr("repo-main/plugin.json", '{"name":"conversation-monitor","version":"2.2.0"}')
                zf.writestr("repo-main/scripts/mcp_server.py", "# updated\n")
                zf.writestr("repo-main/ui/app.html", "<html>updated</html>")

        res = updater.apply_plugin_update(
            self.data_dir,
            plugin_root=self.plugin_dir,
            download_file=fake_download,
            refresh_fn=lambda name, _d: name == updater.MCP_SERVER_NAME,
        )
        self.assertTrue(res["ok"])
        self.assertTrue(res["auto_reloaded"])
        self.assertEqual(res["updated_version"], "2.2.0")
        with open(os.path.join(plugin_data, "state.json"), encoding="utf-8") as fp:
            self.assertEqual(fp.read(), '{"pinned":["abc"]}')

        after = updater.check_plugin_update(self.data_dir, plugin_root=self.plugin_dir)
        self.assertFalse(after["has_update"])
        self.assertTrue(after["restart_required"])

        # Simulate a restarted MCP server process (different PID) reading the same cache
        cache_path = os.path.join(self.data_dir, updater.UPDATE_CACHE_FILENAME)
        with open(cache_path, encoding="utf-8") as fp:
            cached = json.load(fp)
        cached["applied_by_pid"] = os.getpid() + 99999
        with open(cache_path, "w", encoding="utf-8") as fp:
            json.dump(cached, fp)

        restarted = updater.check_plugin_update(self.data_dir, plugin_root=self.plugin_dir)
        self.assertFalse(restarted["restart_required"])

        # External on-disk update while server boot version is older must flag restart_required
        stale = updater.check_plugin_update(
            self.data_dir,
            plugin_root=self.plugin_dir,
            boot_version="2.1.0",
        )
        self.assertTrue(stale["restart_required"])
        self.assertEqual(stale["current_version"], "2.1.0")
        self.assertEqual(stale["pending_restart_version"], "2.2.0")

    def test_extract_changelog_and_ui_markdown_renderer(self) -> None:
        long_changelog = "\n".join(
            [
                "## [2.1.1] - 2026-12-01",
                "",
                "### Fixed",
                "- **更新后自动热重载**：" + ("说明" * 160),
                "- **完整末尾条目**：保留 `RefreshMcpServers` 说明。",
            ]
        )
        notes = updater.extract_changelog_section(long_changelog, "2.1.1")
        self.assertIn("### Fixed", notes)
        self.assertTrue(notes.endswith("说明。"))

        ui_path = os.path.join(
            os.path.dirname(os.path.dirname(os.path.abspath(__file__))), "ui", "app.html"
        )
        with open(ui_path, encoding="utf-8") as fp:
            html = fp.read()
        self.assertNotIn('<pre class="cm-upd-notes">', html)
        self.assertIn('<div class="cm-upd-notes">', html)
        self.assertIn("renderReleaseNotesHtml", html)


if __name__ == "__main__":
    unittest.main()
