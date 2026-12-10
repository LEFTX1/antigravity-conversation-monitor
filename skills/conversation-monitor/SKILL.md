---
name: conversation-monitor
description: 控制与打开「对话状态监控」插件。当用户希望同步或还原运行中置顶与标题 🟢 状态标、后台任务 🔵 标识、配置或清除额度/网络中断 🟡 标记位置、监控对话内 /btw 侧边对话状态、自动或手动汉化英文对话标题，或打开对话状态监控面板时使用。
---

# 对话状态监控

本插件专注四项核心能力（均原生覆盖对话内 `/btw` 侧边对话 `CORTEX_TRAJECTORY_TYPE_SIDE_QUESTION`，并将其状态向上聚合至所属父对话）：
1. **运行中自动置顶与 `🟢` 状态标**：对话（含其内部 `/btw` 侧边对话）运行中自动置顶到左侧栏顶部并添加 `🟢 ` 前缀；运行结束后默认保持置顶，只有在该对话被点击查看、随后切换到其他对话、且没有续发 prompt / 队列消息时才自动取消置顶，避免反复横跳（不改动用户手动置顶，不识别或修改子代理对话）。
2. **后台任务 `🔵` 标识**：对话（含其内部 `/btw` 侧边对话）当前存在运行中的后台任务（`ListBackgroundTasks`，含常驻进程与异步命令任务）时，自动添加蓝色圆点 `🔵`（仅做标记、不自动置顶，可与 `🟢`/`🟡` 共存），任务全部完成后自动消失。
3. **异常中断与待发状态 `🟡` 标记**：任务（含 `/btw` 侧边对话）因额度耗尽、限流、网络/流异常中断，或空闲对话存在队列待发消息（`Queued Messages`）/已持久化草稿（含 `sideQuestionView`）时，在对话标题左侧（`🟡 标题`，默认）或右侧（`标题 🟡`）添加黄色圆点；当该对话重新开始运行或队列/草稿清空时，`🟡` 会立即自动消失并切换为 `🟢`。
4. **英文标题自动汉化**：开启 `auto_translate`（默认开启）时，在状态同步过程中自动先剥离 `🟢`/`🔵`/`🟡` 前后缀再将纯英文标题译为自然简体中文（带本地缓存与专有名词规整），写回时保留对应状态圆点且绝不会将无自定义标题误清空为 `Untitled Conversation`。

## 可用工具

- **打开监控面板**：调用 `open_conversation_monitor`
- **立即同步**：调用 `sync_now`
- **立即汉化全部英文标题**：调用 `translate_titles`
- **调整配置**：调用 `set_monitor_config(auto_pin=..., unpin_after_view=..., title_badge=..., interrupted_badge=..., interrupted_badge_pos=..., task_badge=..., auto_translate=..., theme_mode=...)`（`interrupted_badge_pos` 支持 `"left"` 或 `"right"`；`theme_mode` 支持 `"auto"` / `"dark"` / `"light"` 面板外观主题）
- **清除中断标记**：调用 `clear_interrupted(conversation_id=...)`（省略 `conversation_id` 时清除全部中断 `🟡` 标记）
- **全部还原**：调用 `restore_all`
