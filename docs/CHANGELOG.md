# Changelog

All notable changes to `antigravity-conversation-monitor` are documented in this file.

## [2.4.1] - 2026-12-29

### Fixed
- **已删除 / 缺失文件与已归档对话自动清理 (`engine.rs`)**：适配 `agy v1.6.5` 缺失文件自动取消置顶行为——对 `GetConversation` 与 `UpdateConversation` 统一识别 HTTP `400`/`404` 及 Connect/gRPC `not_found` / `no such file` / `does not exist` 错误，立即清理 `managed_pins`、`managed_titles`、`active_runs` 与 `dismissed_interruptions`（不再错误回滚幽灵置顶）；当被追踪的空闲对话被归档时自动取消托管置顶一次并释放追踪，避免无谓的 10s 高频轮询。
- **蜂群与交互工具防误报中断 (`classifier.rs`)**：将 `swarm_wait` 与 `ask_user_question` 加入 `INTERACTIVE_OR_TERMINAL_TOOLS`，避免正常休眠候命的蜂群子代理或等待用户回答的对话被误标为 `🟡` 异常中断。
- **补齐 `antigravity-cli` Daemon 发现 (`rpc.rs`)**：在 `find_language_server_info()` 扫描目录中补全 `antigravity-cli/daemon`，与 `config.rs` 数据根目录保持一致。
- **未展开 `${PLUGIN_DATA}` 路径防护与代码质量 (`config.rs` / `main.rs` / `updater.rs`)**：新增 `is_unexpanded_data_dir()` 防护，忽略字面量 `${PLUGIN_DATA}` / `$PLUGIN_DATA` / `%PLUGIN_DATA%` 避免落盘到错误目录；修复文件锁显式 `.truncate(false)` 与更新器重复分支 Clippy 告警。

## [2.4.0] - 2026-12-10

### Added & Changed
- **侧边对话运行联动主对话自动置顶与 🟢 状态强化**：当主对话刚被客户端原生机制取消置顶而新 `/btw` 侧边对话紧接启动运行时，根据 `side_inputs` 新输入时间戳自动识别新轮次并立即为主对话恢复置顶与 `🟢` 绿标，同时继续尊重用户运行中手动取消置顶。
- **全新暗色/浅色主题与弹簧交互界面**：升级 `ui/app.html`（`theme_mode` 持久化、弹簧微交互、展开列表、排版优化与 0 硬编码色值）。

### Fixed & Refactored
- **插件 Logo 修复与规范对齐**：恢复根目录 `assets/logo.svg` 并更新 `plugin.json`（含 `suggestedPrompts` 精简至 3 项，满足 `agy plugin validate --strict` 零警告）。
- **清理私有热重载 RPC**：移除 `main.rs` / `updater.rs` / 安装脚本中的 `RefreshMcpServers` 私有 RPC 调用，实现 0 编译警告构建。

## [2.3.0] - 2026-12-09

### Added
- **支持对话内 `/btw` 侧边对话识别与状态聚合**：识别 `CORTEX_TRAJECTORY_TYPE_SIDE_QUESTION` 轨迹（关联父对话 `annotations.sideQuestionCascadeIds` / `sideQuestionTitles` 与 `StreamAgentStateUpdates.mainTrajectoryUpdate.parentReferences` 兜底，同时解析 `sideQuestionView` 持久化草稿与侧边对话 Hook 事件），将 `/btw` 的运行/取消 🟢、后台任务 🔵、中断/队列待发/草稿 🟡 自动向上聚合至父对话置顶与标题圆点。
- **看板与摘要明细升级**：看板 KPI 副标题新增 `/btw` 数量提示，展开列表中为存在 `/btw` 侧边对话的条目展示 `/btw 运行`/`/btw 中断`/`/btw 后台`/`/btw N` 胶囊、紧凑子行以及关键词检索，`format_summary_text` 同步汇报受 `/btw` 影响的对话。

### Fixed
- **侧边对话视图查看联动与安全还原**：补全侧边对话仅更新自身 `lastUserInputTime` 而不更新父对话 `lastUserViewTime` 时的自动置顶防误退逻辑；跳过对不可单独更新/查询的 `/btw` 轨迹执行 `UpdateConversation`/`GetConversation`（避免 404）。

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
