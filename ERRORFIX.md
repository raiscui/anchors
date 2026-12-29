# ERRORFIX
## 2025-12-03
- 本次修改未遇到错误, 记录基线以便未来对照.

## 2026-02-07
- 本轮 continuous-learning 未遇到错误.
- 仅确认 anchors 历史版本文件为空,无需执行归档动作.

## 2026-12-29
- 问题: benches/pending_queue_feature_overhead.rs 将开关和子值的 PendingInvalidToken 都降为 Pending, 会等待已失效的依赖.
- 修复: 无输出时向上传播失效, 有输出时冻结旧值且不再标脏. 真正的 Pending 保持可重试.
- 验证: 用主仓的 pending_invalid_token_downgrade_to_pending 规则扫描基准文件, 违规由 2 处降至 0.
