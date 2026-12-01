# Changelog

All notable changes to `antigravity-conversation-monitor` are documented in this file.

## [2.1.1] - 2026-12-01

### Fixed
- **更新后自动热重载 MCP Server**：`apply_plugin_update` 与 `install.ps1` / `install.sh` 在更新文件后自动向 Antigravity Language Server 触发 `RefreshMcpServers`，避免旧进程继续驻留导致 `tool "check_plugin_update" not found` 等报错。
- **进程级重载状态追踪**：通过 `applied_by_pid` 与启动版本 `BOOT_VERSION` / `server_version` 校验，重启后自动清除 `待重载` 缓存标记，并在后端未重载时给出清晰友好的中文提示。

## [2.1.0] - 2026-12-01

### Added
- **GitHub 版本检测与 `NEW` 新版徽标**：顶栏新增「检查更新」按钮；检测到 GitHub 新版本时自动展示清新翡翠渐变 `NEW` 徽标，点击弹窗可查看版本对比、更新日志、一键复制升级命令及插件内安全升级（保留 `data/` 配置与状态）。
- **完善插件仓库元信息**：在 `plugin.json` 中补充 `homepage`、`repository`、`author` 与 `license` 字段。
