# Changelog

All notable changes to `antigravity-conversation-monitor` are documented in this file.

## [2.2.0] - 2026-12-04

### Added
- **合并并内置英文标题自动汉化**：原生集成原 `auto-translate-conversations` 核心能力（`scripts/monitor/translator.py`），新增 `auto_translate` 开关（默认开启）与 `translate_titles` MCP 工具 / `sync_status.py --translate` CLI 入口，并在设置面板新增「标题汉化」开关与「立即汉化全部」按钮。
- **状态标剥离与术语规范化**：先剥离 `🟢`/`🔵`/`🟡` 状态标再执行检测与翻译，支持专有名词替换、`AGENTS：` 前缀保留、多行错位逐条兜底、120 秒失败退避，以及首次运行自动迁移旧版 `translations_cache.json` 缓存并清理带圆点的脏键。

### Fixed
- **彻底修复 `Untitled Conversation` 标题丢失问题**：修复 `_reconcile_title_patch`、子代理清理与 `restore_all_managed` 在对话结束或还原时将 `had_custom_title=False` 的标题写回 `""` 的缺陷，避免 `state.summary` 失效后（如 `/compact` 或重启）标题彻底消失。

### Changed
- **看板界面重设计与策略条升级**：全新极简仪表盘与默认收起的对话明细抽屉，新增亮/暗色自适应样式及顶栏策略条「自动汉化」状态胶囊。

## [2.1.2] - 2026-12-02

### Fixed
- **更新弹窗 Markdown 渲染与完整日志展示**：将 `.cm-upd-notes` 由 `<pre>` 升级为结构化 Markdown 渲染器（分区徽标、嵌套列表、加粗、`<code>` 软换行与安全外链），优化 `extract_changelog_section` 按行完整截断并在手动「检查更新」时刷新缓存，同时隐藏命令栏底部粗横向滚动条。

## [2.1.1] - 2026-12-01

### Fixed
- **更新后自动热重载 MCP Server**：`apply_plugin_update` 与 `install.ps1` / `install.sh` 在更新文件后自动向 Antigravity Language Server 触发 `RefreshMcpServers`，避免旧进程继续驻留导致 `tool "check_plugin_update" not found` 等报错。
- **进程级重载状态追踪**：通过 `applied_by_pid` 与启动版本 `BOOT_VERSION` / `server_version` 校验，重启后自动清除 `待重载` 缓存标记，并在后端未重载时给出清晰友好的中文提示。

## [2.1.0] - 2026-12-01

### Added
- **GitHub 版本检测与 `NEW` 新版徽标**：顶栏新增「检查更新」按钮；检测到 GitHub 新版本时自动展示清新翡翠渐变 `NEW` 徽标，点击弹窗可查看版本对比、更新日志、一键复制升级命令及插件内安全升级（保留 `data/` 配置与状态）。
- **完善插件仓库元信息**：在 `plugin.json` 中补充 `homepage`、`repository`、`author` 与 `license` 字段。
