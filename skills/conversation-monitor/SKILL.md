---
name: conversation-monitor
description: 控制与打开「对话状态监控」插件。当用户希望同步或还原运行中置顶与标题 🟢 状态标、后台任务 🔵 标识、配置或清除额度/网络中断 🟡 标记位置，或打开对话状态监控面板时使用。
---

# 对话状态监控

本插件专注三项核心状态能力：
1. **运行中自动置顶与 `🟢` 状态标**：对话运行中自动置顶到左侧栏顶部并添加 `🟢 ` 前缀；运行结束后自动还原（不改动用户手动置顶，不识别或修改子代理对话）。
2. **后台任务 `🔵` 标识**：对话当前存在运行中的后台任务（`ListBackgroundTasks`，含常驻进程与异步命令任务）时，自动添加蓝色圆点 `🔵`（仅做标记、不自动置顶，可与 `🟢`/`🟡` 共存），任务全部完成后自动消失。
3. **异常中断与待发状态 `🟡` 标记**：任务因额度耗尽、限流、网络/流异常中断，或空闲对话存在队列待发消息（`Queued Messages`）/已持久化草稿时，在对话标题左侧（`🟡 标题`，默认）或右侧（`标题 🟡`）添加黄色圆点；当该对话重新开始运行或队列/草稿清空时，`🟡` 会立即自动消失并切换为 `🟢`。

## 可用工具

- **打开监控面板**：调用 `open_conversation_monitor`
- **立即同步**：调用 `sync_now`
- **调整配置**：调用 `set_monitor_config(auto_pin=..., title_badge=..., interrupted_badge=..., interrupted_badge_pos=..., task_badge=...)`（`interrupted_badge_pos` 支持 `"left"` 或 `"right"`）
- **清除中断标记**：调用 `clear_interrupted(conversation_id=...)`（省略 `conversation_id` 时清除全部中断 `🟡` 标记）
- **全部还原**：调用 `restore_all`
