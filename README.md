# AionUi JKY 社区版

我们在 [iOfficeAI/AionUi v2.2.2](https://github.com/iOfficeAI/AionUi/tree/v2.2.2) 原版上继续开发，配套内核基于 [iOfficeAI/AionCore v0.2.2](https://github.com/iOfficeAI/AionCore/tree/v0.2.2)。这是独立维护的非官方衍生项目。感谢原作者和社区贡献者。

| 目录 | 原版基线 | 许可 |
| --- | --- | --- |
| [AionUi](AionUi/) | v2.2.2 · 6744099b | [Apache 2.0](AionUi/LICENSE) |
| [AionCore](AionCore/) | v0.2.2 · 47e66d0d | [Apache 2.0](AionCore/LICENSE) |

本仓库用两个源码快照作为起点。所有定制更新通过 [Pull Requests](https://github.com/Blink1119922/AionUi-JKY/pulls) 提交。原版文档中的下载链接指向上游发行版。

## 社区版累计更新

本次源码来自 AionUi 42193edd 和 AionCore fde9217e，包含截至 041–042 联合候选版的累计改动。可通过 [全部差异](https://github.com/Blink1119922/AionUi-JKY/compare/main...community/041-042) 查看相对原版的变化。

- 团队协作支持副队长调度、工位切换、任务交接和闲置上下文清理。
- 会话支持崩溃恢复、单聊重置和步骤计时。后台任务可查看运行详情与执行状态。
- 定时任务支持模型选择、微信推送状态和当天一次补发。实际发送需要自行配置并授权。
- 在微信中回复或引用历史定时推送，可切回原窗口继续对话。发送 `/new` 等斜杠命令可新开窗口并保留历史。
- 跨队通知新增「协作交棒」（`handoff`）标签。接入 `handled` 回执后，已处理的通知会自动标为已读，收件箱在秒级刷新。

## 运行前请先检查

公开源码将部分 Windows 路径替换为 ExampleWorkspace、ExampleProject 和 ExampleCodex。使用技能管理、后台任务预设和本地 AGY 工具前，请按自己的目录调整路径。后台任务预设引用的外部脚本 bg_status.py 不随仓库提供。

请分别参考两个子目录中的构建说明。仅安装上游客户端无法获得这里的定制功能，需配套构建本仓库的内核和客户端。公开快照尚未独立复编或验证真实微信发送。
