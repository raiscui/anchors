# WORKLOG
## 2025-12-03
- 建立 `AGENTS.md` 贡献者指南并整理仓库结构、命令、流程.
- 记录 ast-grep 搜索 `mark_observed` 以佐证指导内容.
- 新建日志与错误档案骨架, 方便后续持续追踪.

## 2026-02-07
- 执行 anchors 子目录 continuous-learning 回读流程.
- 发现当前仅有 `WORKLOG.md/ERRORFIX.md`,缺少 `task_plan.md/notes.md`.
- 已补齐 `anchors/task_plan.md` 与 `anchors/notes.md`,建立四文件工作基线.
- 本轮未发现历史版本文件（`*_*.md`）可归档,记录“无需归档”结论.

## 2026-12-29
- 直方图与压力测试使用主仓 emg_debug_env::raw. 基准锚区分真正的等待与无效依赖.
- 主仓 5 项 ast-grep 规则在隔离工作区通过, 原锁定版本的 4 处告警可复现.
