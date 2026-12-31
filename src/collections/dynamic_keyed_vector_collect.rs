//! DynamicKeyedVectorCollect：按 “key + order” 收集子 Anchor 输出到 `Vector<T>`。
//!
//! 设计目标（OpenSpec add-dynamic-collect）：
//! - **order 变化不拆树**：输入 order 更新时，不应切换输出 Anchor（避免子图被 unrequest/重建）。
//! - **keyed cache**：同一个 key 对应的子 Anchor 只创建一次，后续复用。
//! - **O(changes)**：尽量把代价收敛到增量变化，而不是每次全量重建。
//! - **invalid token 收敛**：
//!   - 子 Anchor request 返回 `PendingInvalidToken` 时，视为该元素已被移除；
//!   - 必须 `unrequest` 并从输出中剔除；
//!   - 同时记录 invalid key，避免后续重复 request 死 token 导致 stabilize 自旋。
//!
//! 典型用法：
//! - Graph 的 outgoing(Render) 变化时，按 EdgeIndex 保序收集 child scenes；
//! - event_matching 递归按 Render Tree 保序收集 child_descs / child callbacks。

use crate::im_rc::Vector;
use crate::im_rc::vector;

use crate::expert::{
    Anchor, AnchorHandle, AnchorInner, Engine, OutputContext, Poll, UpdateContext,
};
use emg_hasher::std::{HashMap, HashSet};
use smallvec::SmallVec;
use std::hash::Hash;
use std::panic::Location;
use std::rc::Rc;

type AnchorToken<E> = <<E as Engine>::AnchorHandle as AnchorHandle>::Token;

/// 按 “key + order” 做 keyed 复用的 Vector 收集器。
///
/// - 输入：`order`（一组 key，顺序即输出顺序）
/// - 产出：`Vector<V>`（与 order 对齐，且会过滤 invalid key）
pub struct DynamicKeyedVectorCollect<K, V, E: Engine> {
    /// key 的顺序来源（决定输出顺序）
    order: Anchor<Vector<K>, E>,
    /// key -> 子 Anchor 的构造器（只在首次见到 key 时调用）
    make_anchor: Rc<dyn Fn(&K) -> Anchor<V, E>>,

    location: &'static Location<'static>,
    /// `order` 输入或其重构/Pending 状态是否待处理
    order_dirty: bool,
    /// 自上次 poll 以来收到 `dirty(child)` 通知的子 Anchor token 集合
    dirty_tokens: HashSet<AnchorToken<E>>,
    /// token -> `order_anchors` 中的全部下标（支持多个 key 共享同一个子 Anchor token）
    token_to_indices: HashMap<AnchorToken<E>, SmallVec<[usize; 1]>>,
    /// 跨 `Poll::Pending` 尚未就绪的子下标
    pending_indices: HashSet<usize>,
    /// 跨 `Poll::Pending` 已返回 `Poll::Updated`、等待全部子节点就绪后统一提交的子下标
    pending_updated_indices: HashSet<usize>,
    /// 发生过中间剔除等无法增量对齐的场景，须在全部就绪后全量重建
    force_restructure: bool,

    /// 已确认 “token 无效” 的 key：后续即使出现在 order 中也会被跳过。
    ///
    /// 说明：
    /// - `PendingInvalidToken` 不会变 Ready；
    /// - 若不做该集合，会导致重复 request 死 token，稳定性与性能都会崩。
    invalid_keys: HashSet<K>,

    /// keyed cache：key -> 子 Anchor
    cache: HashMap<K, Anchor<V, E>>,

    /// 当前生效的顺序（已过滤 invalid_keys）
    order_keys: Vec<K>,
    /// 与当前 `vals` 严格对齐的已提交顺序（仅在 `vals` 实际落盘后同步，
    /// 避免 `Poll::Pending` 提前返回后下一轮误判为 `OrderDelta::Unchanged` 导致错位/旧值残留）。
    committed_keys: Vec<K>,
    /// 与 `order_keys` 对齐的子 Anchor 列表
    order_anchors: Vec<Anchor<V, E>>,

    /// 当前输出
    vals: Option<Vector<V>>,

    /// 复用的临时索引缓冲区：收集本轮待 `request` 的子下标
    request_indices_buf: Vec<usize>,
    /// 复用的 Vector pool：用于构造 `vals`
    vals_pool: vector::RRBPool<V>,
}

impl<K, V, E> DynamicKeyedVectorCollect<K, V, E>
where
    K: Clone + Eq + Hash + 'static,
    V: Clone + 'static,
    E: Engine,
{
    /// 使用默认 pool 创建收集器。
    ///
    /// 注意：
    /// - 若你处在高频重建链路（例如 `then(|outs| ...)`），建议改用
    ///   [`Self::new_to_anchor_with_vals_pool`] 注入外部共享的 `RRBPool`，减少短命分配。
    #[track_caller]
    pub fn new_to_anchor(
        order: Anchor<Vector<K>, E>,
        make_anchor: impl Fn(&K) -> Anchor<V, E> + 'static,
    ) -> Anchor<Vector<V>, E> {
        // 默认值：给一个中等的 pool，避免每次重建都从 0 开始分配 chunk。
        let vals_pool = vector::RRBPool::<V>::new(256);
        Self::new_to_anchor_with_vals_pool(order, vals_pool, make_anchor)
    }

    /// 创建收集器，并显式指定用于 `vals` 的 `RRBPool`。
    #[track_caller]
    pub fn new_to_anchor_with_vals_pool(
        order: Anchor<Vector<K>, E>,
        vals_pool: vector::RRBPool<V>,
        make_anchor: impl Fn(&K) -> Anchor<V, E> + 'static,
    ) -> Anchor<Vector<V>, E> {
        E::mount(Self {
            order,
            make_anchor: Rc::new(make_anchor),
            location: Location::caller(),
            order_dirty: true,
            dirty_tokens: HashSet::default(),
            token_to_indices: HashMap::default(),
            pending_indices: HashSet::default(),
            pending_updated_indices: HashSet::default(),
            force_restructure: false,
            invalid_keys: HashSet::default(),
            cache: HashMap::default(),
            order_keys: Vec::new(),
            committed_keys: Vec::new(),
            order_anchors: Vec::new(),
            vals: None,
            request_indices_buf: Vec::new(),
            vals_pool,
        })
    }

    fn rebuild_token_to_indices(&mut self) {
        self.token_to_indices.clear();
        for (idx, anchor) in self.order_anchors.iter().enumerate() {
            self.token_to_indices
                .entry(anchor.token())
                .or_default()
                .push(idx);
        }
    }

    fn collect_dirty_and_pending_indices(&mut self, max_len: usize) {
        self.request_indices_buf.clear();
        for token in self.dirty_tokens.drain() {
            if let Some(indices) = self.token_to_indices.get(&token) {
                for &idx in indices {
                    if idx < max_len {
                        self.request_indices_buf.push(idx);
                    }
                }
            }
        }
        for idx in self.pending_indices.drain() {
            if idx < max_len {
                self.request_indices_buf.push(idx);
            }
        }
    }

    fn remove_invalid_indices<G: UpdateContext<Engine = E>>(
        &mut self,
        ctx: &mut G,
        invalid_indices: Vec<usize>,
    ) {
        let mut removed_anchors: Vec<Anchor<V, E>> = Vec::with_capacity(invalid_indices.len());
        for idx in invalid_indices.into_iter().rev() {
            let key = self.order_keys.remove(idx);
            let anchor = self.order_anchors.remove(idx);

            self.invalid_keys.insert(key.clone());
            self.cache.remove(&key);
            removed_anchors.push(anchor);
        }
        self.rebuild_token_to_indices();
        let mut unrequested_tokens: HashSet<AnchorToken<E>> = HashSet::default();
        for anchor in removed_anchors {
            let tok = anchor.token();
            if !self.token_to_indices.contains_key(&tok) && unrequested_tokens.insert(tok) {
                ctx.unrequest(&anchor);
            }
        }
    }
}

impl<K, V, E> AnchorInner<E> for DynamicKeyedVectorCollect<K, V, E>
where
    K: Clone + Eq + Hash + 'static,
    V: Clone + 'static,
    E: Engine,
{
    type Output = Vector<V>;

    fn dirty(&mut self, child: &<E::AnchorHandle as AnchorHandle>::Token) {
        if *child == self.order.token() {
            self.order_dirty = true;
        } else {
            self.dirty_tokens.insert(*child);
        }
    }

    fn poll_updated<G: UpdateContext<Engine = E>>(&mut self, ctx: &mut G) -> Poll {
        ////////////////////////////////////////////////////////////////////////////////
        // 1) 先 request order，确保依赖关系/必要性正确，并判定是否需要重建顺序。
        ////////////////////////////////////////////////////////////////////////////////
        let order_poll = ctx.request(&self.order, true);
        if order_poll.is_waiting() {
            // order 仍未 ready：只能 Pending（此时 output 不可用）
            return Poll::Pending;
        }

        match order_poll {
            Poll::PendingInvalidToken => {
                ////////////////////////////////////////////////////////////////////////////////
                // order token 失效：按“输入被移除”处理（输出清空 + unrequest 全部子 Anchor），
                // 避免持续 request 死 token 导致 stabilize 自旋。
                ////////////////////////////////////////////////////////////////////////////////
                ctx.unrequest(&self.order);

                for (_, anchor) in self.cache.drain() {
                    ctx.unrequest(&anchor);
                }
                self.order_keys.clear();
                self.committed_keys.clear();
                self.order_anchors.clear();
                self.token_to_indices.clear();
                self.dirty_tokens.clear();
                self.pending_indices.clear();
                self.pending_updated_indices.clear();
                self.force_restructure = false;

                let pool = self.vals_pool.clone();
                self.vals = Some(Vector::with_pool(&pool));
                self.order_dirty = false;
                return Poll::Updated;
            }
            Poll::Updated => {
                // 即使没收到 dirty 通知，也必须重算（与 OrdMapCollectStream 契约一致）
                self.order_dirty = true;
            }
            Poll::Unchanged | Poll::Pending => {}
        }

        // ─────────────────────────────────────────────────────────────
        // 快路径：order 未变且已有历史输出 -> 仅按 dirty_tokens + pending_indices 请求子项
        // ─────────────────────────────────────────────────────────────
        if !self.order_dirty && self.vals.is_some() && !self.force_restructure {
            if self.dirty_tokens.is_empty()
                && self.pending_indices.is_empty()
                && self.pending_updated_indices.is_empty()
            {
                return Poll::Unchanged;
            }

            let len = self.order_anchors.len();
            self.collect_dirty_and_pending_indices(len);
            self.request_indices_buf.sort_unstable();
            self.request_indices_buf.dedup();

            if self.request_indices_buf.is_empty() && self.pending_updated_indices.is_empty() {
                return Poll::Unchanged;
            }

            let mut invalid_indices: Vec<usize> = Vec::new();
            for i in 0..self.request_indices_buf.len() {
                let idx = self.request_indices_buf[i];
                let poll = ctx.request(&self.order_anchors[idx], true);
                match poll {
                    Poll::Pending => {
                        self.pending_indices.insert(idx);
                    }
                    Poll::PendingInvalidToken => {
                        self.pending_updated_indices.remove(&idx);
                        invalid_indices.push(idx);
                    }
                    Poll::Updated => {
                        self.pending_updated_indices.insert(idx);
                    }
                    Poll::Unchanged => {}
                }
            }

            if !invalid_indices.is_empty() {
                let has_pending = !self.pending_indices.is_empty();
                self.remove_invalid_indices(ctx, invalid_indices);
                self.pending_updated_indices.clear();

                if has_pending {
                    // 下标因剔除而前移，置位 order_dirty + force_restructure 交由下一轮全量收敛
                    self.pending_indices.clear();
                    self.force_restructure = true;
                    self.order_dirty = true;
                    return Poll::Pending;
                }

                let pool = self.vals_pool.clone();
                let mut vals = Vector::with_pool(&pool);
                for anchor in self.order_anchors.iter() {
                    vals.push_back(ctx.get(anchor).clone());
                }
                self.vals = Some(vals);
                self.committed_keys.clone_from(&self.order_keys);
                return Poll::Updated;
            }

            if !self.pending_indices.is_empty() {
                // 保持 pending_indices 与 pending_updated_indices，等待下轮全部就绪后再统一提交
                return Poll::Pending;
            }

            if self.pending_updated_indices.is_empty() {
                return Poll::Unchanged;
            }

            let old_vals = self.vals.as_mut().expect("vals 已判定非 None");
            if old_vals.len() != self.order_anchors.len() {
                let pool = self.vals_pool.clone();
                let mut vals = Vector::with_pool(&pool);
                for anchor in self.order_anchors.iter() {
                    vals.push_back(ctx.get(anchor).clone());
                }
                *old_vals = vals;
                self.pending_updated_indices.clear();
            } else {
                for idx in self.pending_updated_indices.drain() {
                    old_vals.set(idx, ctx.get(&self.order_anchors[idx]).clone());
                }
            }
            return Poll::Updated;
        }

        ////////////////////////////////////////////////////////////////////////////////
        // 2) reconcile order：keyed cache 复用，不因 reorder 拆树。
        ////////////////////////////////////////////////////////////////////////////////
        let desired = ctx.get(&self.order).clone();

        let mut next_set: HashSet<K> = HashSet::default();
        let mut next_keys: Vec<K> = Vec::with_capacity(desired.len());
        let mut next_anchors: Vec<Anchor<V, E>> = Vec::with_capacity(desired.len());
        let mut next_tokens: HashSet<AnchorToken<E>> = HashSet::default();

        for key in desired.iter() {
            if self.invalid_keys.contains(key) {
                continue;
            }

            next_set.insert(key.clone());
            next_keys.push(key.clone());

            let anchor = if let Some(existing) = self.cache.get(key) {
                existing.clone()
            } else {
                let created = (self.make_anchor)(key);
                self.cache.insert(key.clone(), created.clone());
                created
            };
            next_tokens.insert(anchor.token());
            next_anchors.push(anchor);
        }

        // 移除 cache 中不再出现的 key（并仅在无其它 key 引用同一 token 时去重 unrequest）
        let mut any_unrequested = false;
        if !self.cache.is_empty() {
            let removed: Vec<K> = self
                .cache
                .keys()
                .filter(|k| !next_set.contains(*k))
                .cloned()
                .collect();
            let mut unrequested_tokens: HashSet<AnchorToken<E>> = HashSet::default();
            for key in removed {
                if let Some(anchor) = self.cache.remove(&key) {
                    let tok = anchor.token();
                    if !next_tokens.contains(&tok) && unrequested_tokens.insert(tok) {
                        ctx.unrequest(&anchor);
                        any_unrequested = true;
                    }
                }
            }
        }

        // ─────────────────────────────────────────────────────────────
        // 顺序变化形态判定(增量输出的依据):
        // - Unchanged: 顺序未变,只替换 dirty_tokens 中 Poll::Updated 的元素;
        // - TailAppend: 旧顺序是新顺序的前缀(tail push k 个) — 前缀按需 set, 尾部 push_back;
        // - TailRemove: 新顺序是旧顺序的前缀(tail pop k 个) — 尾部 pop_back, 剩余按需 set;
        // - Restructure: 中间变化(reorder/中间插入删除) — 保持全量重建。
        // ─────────────────────────────────────────────────────────────
        enum OrderDelta {
            Unchanged,
            TailAppend { start: usize },
            TailRemove,
            Restructure,
        }

        let order_changed = next_keys != self.order_keys;
        if order_changed {
            self.order_keys = next_keys;
            self.order_anchors = next_anchors;
            self.rebuild_token_to_indices();
        }

        // 以 `committed_keys`（而非可能已在上一轮 `Poll::Pending` 提前推进过的 `order_keys`）
        // 为基线判定 `OrderDelta`，确保跨 `Pending` 轮次不会把滑动窗口/重排误判成 `Unchanged`。
        let mut delta = if self.vals.is_none() || self.force_restructure {
            OrderDelta::Restructure
        } else if self.order_keys == self.committed_keys {
            OrderDelta::Unchanged
        } else {
            let old_len = self.committed_keys.len();
            let new_len = self.order_keys.len();
            let shared = old_len.min(new_len);
            let prefix_same = self.committed_keys[..shared] == self.order_keys[..shared];
            if prefix_same && new_len > old_len {
                OrderDelta::TailAppend { start: old_len }
            } else if prefix_same && new_len < old_len {
                OrderDelta::TailRemove
            } else {
                OrderDelta::Restructure
            }
        };

        if order_changed {
            match delta {
                OrderDelta::Restructure => {
                    self.pending_indices.clear();
                    self.pending_updated_indices.clear();
                }
                OrderDelta::TailAppend { start } => {
                    self.pending_indices.retain(|&idx| idx < start);
                    self.pending_updated_indices.retain(|&idx| idx < start);
                }
                OrderDelta::TailRemove | OrderDelta::Unchanged => {
                    let new_len = self.order_anchors.len();
                    self.pending_indices.retain(|&idx| idx < new_len);
                    self.pending_updated_indices.retain(|&idx| idx < new_len);
                }
            }
        }

        ////////////////////////////////////////////////////////////////////////////////
        // 3) request 子 Anchor 并处理 invalid token
        ////////////////////////////////////////////////////////////////////////////////
        let mut invalid_indices: Vec<usize> = Vec::new();
        let len = self.order_anchors.len();

        match delta {
            OrderDelta::Restructure => {
                // Restructure / 首次构建：全量 request 并清空 dirty_tokens/pending_indices
                self.dirty_tokens.clear();
                self.pending_indices.clear();
                for (idx, anchor) in self.order_anchors.iter().enumerate() {
                    let poll = ctx.request(anchor, true);
                    match poll {
                        Poll::Pending => {
                            self.pending_indices.insert(idx);
                        }
                        Poll::PendingInvalidToken => {
                            invalid_indices.push(idx);
                        }
                        Poll::Updated | Poll::Unchanged => {}
                    }
                }
            }
            OrderDelta::Unchanged | OrderDelta::TailAppend { .. } | OrderDelta::TailRemove => {
                self.collect_dirty_and_pending_indices(len);
                if let OrderDelta::TailAppend { start } = delta {
                    for idx in start..len {
                        self.request_indices_buf.push(idx);
                    }
                }
                self.request_indices_buf.sort_unstable();
                self.request_indices_buf.dedup();

                for i in 0..self.request_indices_buf.len() {
                    let idx = self.request_indices_buf[i];
                    let poll = ctx.request(&self.order_anchors[idx], true);
                    match poll {
                        Poll::Pending => {
                            self.pending_indices.insert(idx);
                        }
                        Poll::PendingInvalidToken => {
                            self.pending_updated_indices.remove(&idx);
                            invalid_indices.push(idx);
                        }
                        Poll::Updated => {
                            if !matches!(delta, OrderDelta::TailAppend { start } if idx >= start) {
                                self.pending_updated_indices.insert(idx);
                            }
                        }
                        Poll::Unchanged => {}
                    }
                }
            }
        }

        if !invalid_indices.is_empty() {
            ////////////////////////////////////////////////////////////////////////////////
            // 失效 token：按“元素被移除”处理（unrequest + 缓存 invalid key + 从顺序中剔除）
            ////////////////////////////////////////////////////////////////////////////////
            self.remove_invalid_indices(ctx, invalid_indices);
            self.pending_updated_indices.clear();
            // 中间剔除 => 输出必须全量重建（无法安全增量）
            delta = OrderDelta::Restructure;
            if !self.pending_indices.is_empty() {
                self.pending_indices.clear();
                self.force_restructure = true;
                self.order_dirty = true;
                return Poll::Pending;
            }
        }

        if !self.pending_indices.is_empty() {
            // 若本轮做过 Restructure 或已 unrequest 过旧子节点，即使后续 order 在收敛前翻转回 committed_keys，
            // 也必须强制走 Restructure 补回被 unrequest 的订阅与已推进 read_gen 的子更新。
            if matches!(delta, OrderDelta::Restructure) || any_unrequested {
                self.force_restructure = true;
            }
            // 子节点未全部 ready：保持 order_dirty 与 pending_* 状态，等待下一轮收敛。
            self.order_dirty = true;
            return Poll::Pending;
        }

        // ─────────────────────────────────────────────────────────────
        // 4) 生成/更新输出(按变化形态分派: 增量优先, 无法增量才全量重建)
        // ─────────────────────────────────────────────────────────────
        let mut changed = false;
        if self.vals.is_none() || matches!(delta, OrderDelta::Restructure) {
            let pool = self.vals_pool.clone();
            let mut vals = Vector::with_pool(&pool);
            for anchor in self.order_anchors.iter() {
                vals.push_back(ctx.get(anchor).clone());
            }
            self.vals = Some(vals);
            self.committed_keys.clone_from(&self.order_keys);
            self.pending_updated_indices.clear();
            self.force_restructure = false;
            changed = true;
        } else {
            let need_commit_keys = !matches!(delta, OrderDelta::Unchanged);
            match delta {
                OrderDelta::Unchanged => {
                    let old_vals = self.vals.as_mut().expect("vals 已判定非 None");
                    if old_vals.len() != self.order_anchors.len() {
                        let pool = self.vals_pool.clone();
                        let mut vals = Vector::with_pool(&pool);
                        for anchor in self.order_anchors.iter() {
                            vals.push_back(ctx.get(anchor).clone());
                        }
                        *old_vals = vals;
                        self.pending_updated_indices.clear();
                        changed = true;
                    } else {
                        for idx in self.pending_updated_indices.drain() {
                            old_vals.set(idx, ctx.get(&self.order_anchors[idx]).clone());
                            changed = true;
                        }
                    }
                }
                OrderDelta::TailAppend { start } => {
                    // tail push: 前缀仅对 Updated 下标 set(i), 新部分 push_back(O(k), 结构共享)
                    let old_vals = self.vals.as_mut().expect("vals 已判定非 None");
                    for idx in self.pending_updated_indices.drain() {
                        if idx < start {
                            old_vals.set(idx, ctx.get(&self.order_anchors[idx]).clone());
                        }
                    }
                    // 新 child 此前已确认全部 Ready(pending_indices 为空), 可直接取值
                    for anchor in self.order_anchors[start..].iter() {
                        old_vals.push_back(ctx.get(anchor).clone());
                    }
                    changed = true;
                }
                OrderDelta::TailRemove => {
                    // tail pop: 输出尾部对齐(pop_back 释放尾部 chunk 引用), 剩余部分仅对 Updated 下标 set(i)
                    let old_vals = self.vals.as_mut().expect("vals 已判定非 None");
                    while old_vals.len() > self.order_anchors.len() {
                        old_vals.pop_back();
                    }
                    let new_len = self.order_anchors.len();
                    for idx in self.pending_updated_indices.drain() {
                        if idx < new_len {
                            old_vals.set(idx, ctx.get(&self.order_anchors[idx]).clone());
                        }
                    }
                    // 长度变化 => 输出必变
                    changed = true;
                }
                OrderDelta::Restructure => unreachable!(),
            }
            if need_commit_keys {
                self.committed_keys.clone_from(&self.order_keys);
            }
        }

        self.order_dirty = false;
        if changed {
            Poll::Updated
        } else {
            Poll::Unchanged
        }
    }

    fn output<'slf, 'out, G: OutputContext<'out, Engine = E>>(
        &'slf self,
        _ctx: &mut G,
    ) -> &'out Self::Output
    where
        'slf: 'out,
    {
        self.vals
            .as_ref()
            .expect("DynamicKeyedVectorCollect: output 在未 ready 时被调用")
    }

    fn debug_location(&self) -> Option<(&'static str, &'static Location<'static>)> {
        Some(("DynamicKeyedVectorCollect", self.location))
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Tests（Dummy Engine + DummyCtx，避免依赖 singlethread 引擎细节）
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::DynamicKeyedVectorCollect;
    use crate::expert::{
        Anchor as ExpertAnchor, AnchorHandle, AnchorInner, Engine as EngineTrait, Poll,
        UpdateContext,
    };
    use crate::im_rc::Vector;
    use crate::im_rc::vector;
    use emg_hasher::std::HashMap;
    use std::any::Any;
    use std::cell::Cell;
    use std::panic::Location;

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
    struct DummyToken(u64);

    #[derive(Clone)]
    struct DummyAnchorHandle {
        token: DummyToken,
    }

    impl AnchorHandle for DummyAnchorHandle {
        type Token = DummyToken;
        fn token(&self) -> Self::Token {
            self.token
        }
    }

    #[derive(Clone)]
    struct DummyDirtyHandle;
    impl crate::expert::DirtyHandle for DummyDirtyHandle {
        fn mark_dirty(&self) {}
    }

    struct DummyEngine;
    impl EngineTrait for DummyEngine {
        type AnchorHandle = DummyAnchorHandle;
        type DirtyHandle = DummyDirtyHandle;

        fn mount<I: crate::expert::AnchorInner<Self> + 'static>(
            _inner: I,
        ) -> crate::expert::Anchor<I::Output, Self> {
            unreachable!("测试直接构造 DynamicKeyedVectorCollect，不需要 mount")
        }
    }

    struct DummyCtx {
        polls: HashMap<DummyToken, Poll>,
        // 仅支持 O=Vector<u32> 或 O=u32
        vals: HashMap<DummyToken, Box<dyn Any>>,
        requested: Vec<DummyToken>,
        unrequested: Vec<DummyToken>,
        // get 调用计数: 用于断言增量路径只读取必要的元素(tail 增量不重读全量)
        gets: std::rc::Rc<Cell<usize>>,
    }

    impl DummyCtx {
        fn new() -> Self {
            Self {
                polls: HashMap::default(),
                vals: HashMap::default(),
                requested: Vec::new(),
                unrequested: Vec::new(),
                gets: std::rc::Rc::new(Cell::new(0)),
            }
        }
    }

    impl UpdateContext for DummyCtx {
        type Engine = DummyEngine;

        fn get<'out, 'slf, O: 'static>(
            &'slf self,
            anchor: &ExpertAnchor<O, Self::Engine>,
        ) -> &'out O
        where
            'slf: 'out,
        {
            self.gets.set(self.gets.get() + 1);
            let token = anchor.token();
            let any = self.vals.get(&token).expect("缺少测试值");
            any.downcast_ref::<O>().expect("DummyCtx get 类型不匹配")
        }

        fn request<O: 'static>(
            &mut self,
            anchor: &ExpertAnchor<O, Self::Engine>,
            _necessary: bool,
        ) -> Poll {
            let token = anchor.token();
            self.requested.push(token);
            match self.polls.get(&token) {
                Some(Poll::Updated) => Poll::Updated,
                Some(Poll::Unchanged) => Poll::Unchanged,
                Some(Poll::Pending) => Poll::Pending,
                Some(Poll::PendingInvalidToken) => Poll::PendingInvalidToken,
                None => Poll::Unchanged,
            }
        }

        fn unrequest<O: 'static>(&mut self, anchor: &ExpertAnchor<O, Self::Engine>) {
            self.unrequested.push(anchor.token());
        }

        fn dirty_handle(&mut self) -> <Self::Engine as EngineTrait>::DirtyHandle {
            DummyDirtyHandle
        }
    }

    fn order_anchor(token: DummyToken) -> ExpertAnchor<Vector<u32>, DummyEngine> {
        ExpertAnchor::new_from_expert(DummyAnchorHandle { token })
    }

    fn value_anchor(token: DummyToken) -> ExpertAnchor<u32, DummyEngine> {
        ExpertAnchor::new_from_expert(DummyAnchorHandle { token })
    }

    fn make_inner(
        order: ExpertAnchor<Vector<u32>, DummyEngine>,
        make_anchor: impl Fn(&u32) -> ExpertAnchor<u32, DummyEngine> + 'static,
    ) -> DynamicKeyedVectorCollect<u32, u32, DummyEngine> {
        DynamicKeyedVectorCollect::<u32, u32, DummyEngine> {
            order,
            make_anchor: std::rc::Rc::new(make_anchor),
            location: Location::caller(),
            order_dirty: true,
            dirty_tokens: Default::default(),
            token_to_indices: Default::default(),
            pending_indices: Default::default(),
            pending_updated_indices: Default::default(),
            force_restructure: false,
            invalid_keys: Default::default(),
            cache: Default::default(),
            order_keys: Vec::new(),
            committed_keys: Vec::new(),
            order_anchors: Vec::new(),
            vals: None,
            request_indices_buf: Vec::new(),
            vals_pool: vector::RRBPool::<u32>::new(16),
        }
    }

    #[test]
    fn reorder_reuses_child_anchors_and_only_reorders_output() {
        let order = order_anchor(DummyToken(1));

        let created_count = std::rc::Rc::new(Cell::new(0u32));
        let created_count_for_closure = std::rc::Rc::clone(&created_count);

        let make_anchor = move |key: &u32| {
            created_count_for_closure.set(created_count_for_closure.get() + 1);
            // token 与 key 绑定，便于在 DummyCtx 中预先塞入值
            value_anchor(DummyToken(100 + u64::from(*key)))
        };

        let mut inner = make_inner(order.clone(), make_anchor);

        let mut ctx = DummyCtx::new();
        // 初始 order = [1,2,3]
        ctx.polls.insert(DummyToken(1), Poll::Updated);
        ctx.vals
            .insert(DummyToken(1), Box::new(vector![1u32, 2, 3]));

        // child anchors 预置为 Ready + 给值（与 token 绑定）
        ctx.polls.insert(DummyToken(101), Poll::Unchanged);
        ctx.vals.insert(DummyToken(101), Box::new(10u32));
        ctx.polls.insert(DummyToken(102), Poll::Unchanged);
        ctx.vals.insert(DummyToken(102), Box::new(20u32));
        ctx.polls.insert(DummyToken(103), Poll::Unchanged);
        ctx.vals.insert(DummyToken(103), Box::new(30u32));

        // poll：应创建 3 个 child，并生成 output
        assert_eq!(
            AnchorInner::poll_updated(&mut inner, &mut ctx),
            Poll::Updated
        );
        assert_eq!(created_count.get(), 3, "首次应只创建 3 个 child anchors");
        assert_eq!(inner.vals.clone().unwrap(), vector![10u32, 20, 30]);

        // reorder：order = [3,2,1]
        ctx.polls.insert(DummyToken(1), Poll::Updated);
        ctx.vals
            .insert(DummyToken(1), Box::new(vector![3u32, 2, 1]));
        AnchorInner::dirty(&mut inner, &DummyToken(1));

        // 注意：reorder 不应再次调用 make_anchor（即不应创建新 child）
        assert_eq!(
            AnchorInner::poll_updated(&mut inner, &mut ctx),
            Poll::Updated
        );
        assert_eq!(
            created_count.get(),
            3,
            "reorder 不应创建新 child anchors（必须复用 keyed cache）"
        );

        // 输出应仅重排
        assert_eq!(inner.vals.clone().unwrap(), vector![30u32, 20, 10]);
    }

    #[test]
    fn removed_key_unrequests_child_anchor() {
        let order = order_anchor(DummyToken(1));
        let mut inner = make_inner(order.clone(), |key: &u32| {
            value_anchor(DummyToken(200 + u64::from(*key)))
        });

        let mut ctx = DummyCtx::new();
        // order = [1,2,3]
        ctx.polls.insert(DummyToken(1), Poll::Updated);
        ctx.vals
            .insert(DummyToken(1), Box::new(vector![1u32, 2, 3]));
        // child anchors 预置为 Ready + 给值
        ctx.polls.insert(DummyToken(201), Poll::Unchanged);
        ctx.vals.insert(DummyToken(201), Box::new(10u32));
        ctx.polls.insert(DummyToken(202), Poll::Unchanged);
        ctx.vals.insert(DummyToken(202), Box::new(20u32));
        ctx.polls.insert(DummyToken(203), Poll::Unchanged);
        ctx.vals.insert(DummyToken(203), Box::new(30u32));

        assert_eq!(
            AnchorInner::poll_updated(&mut inner, &mut ctx),
            Poll::Updated
        );
        assert!(ctx.unrequested.is_empty(), "未移除 key 前不应 unrequest");

        // pop：order = [1,2]
        let removed_anchor_token = DummyToken(203);
        ctx.polls.insert(DummyToken(1), Poll::Updated);
        ctx.vals.insert(DummyToken(1), Box::new(vector![1u32, 2]));
        AnchorInner::dirty(&mut inner, &DummyToken(1));
        assert_eq!(
            AnchorInner::poll_updated(&mut inner, &mut ctx),
            Poll::Updated
        );
        assert!(
            ctx.unrequested.contains(&removed_anchor_token),
            "移除 key 必须 unrequest 对应子 Anchor"
        );
    }

    #[test]
    fn append_only_creates_child_anchor_for_new_key() {
        let order = order_anchor(DummyToken(1));

        let created_count = std::rc::Rc::new(Cell::new(0u32));
        let created_count_for_closure = std::rc::Rc::clone(&created_count);

        let make_anchor = move |key: &u32| {
            created_count_for_closure.set(created_count_for_closure.get() + 1);
            // token 与 key 绑定，便于在 DummyCtx 中预先塞入值
            value_anchor(DummyToken(400 + u64::from(*key)))
        };

        let mut inner = make_inner(order.clone(), make_anchor);

        let mut ctx = DummyCtx::new();
        // 初始 order = [1,2]
        ctx.polls.insert(DummyToken(1), Poll::Updated);
        ctx.vals.insert(DummyToken(1), Box::new(vector![1u32, 2]));

        // child anchors 预置为 Ready + 给值（与 token 绑定）
        ctx.polls.insert(DummyToken(401), Poll::Unchanged);
        ctx.vals.insert(DummyToken(401), Box::new(10u32));
        ctx.polls.insert(DummyToken(402), Poll::Unchanged);
        ctx.vals.insert(DummyToken(402), Box::new(20u32));

        assert_eq!(
            AnchorInner::poll_updated(&mut inner, &mut ctx),
            Poll::Updated
        );
        assert_eq!(created_count.get(), 2, "首次应只创建 2 个 child anchors");
        assert_eq!(inner.vals.clone().unwrap(), vector![10u32, 20]);
        assert!(ctx.unrequested.is_empty(), "append 之前不应 unrequest");

        // append：order = [1,2,3]
        ctx.polls.insert(DummyToken(1), Poll::Updated);
        ctx.vals
            .insert(DummyToken(1), Box::new(vector![1u32, 2, 3]));
        ctx.polls.insert(DummyToken(403), Poll::Unchanged);
        ctx.vals.insert(DummyToken(403), Box::new(30u32));

        ctx.unrequested.clear();
        AnchorInner::dirty(&mut inner, &DummyToken(1));
        assert_eq!(
            AnchorInner::poll_updated(&mut inner, &mut ctx),
            Poll::Updated
        );
        assert_eq!(
            created_count.get(),
            3,
            "append 只应为新增 key 创建 1 个 child anchor"
        );
        assert_eq!(inner.vals.clone().unwrap(), vector![10u32, 20, 30]);
        assert!(
            ctx.unrequested.is_empty(),
            "append 不应 unrequest 旧 child anchors"
        );
    }

    #[test]
    fn invalid_child_token_is_removed_and_unrequested_and_not_requested_again() {
        let order = order_anchor(DummyToken(1));
        let mut inner = make_inner(order.clone(), |key: &u32| {
            value_anchor(DummyToken(300 + u64::from(*key)))
        });

        let mut ctx = DummyCtx::new();
        // order = [1,2]
        ctx.polls.insert(DummyToken(1), Poll::Updated);
        ctx.vals.insert(DummyToken(1), Box::new(vector![1u32, 2]));
        // a2 => invalid token（子值在第一次 poll 就会被请求，因此这里提前配置好）
        ctx.polls.insert(DummyToken(301), Poll::Unchanged);
        ctx.vals.insert(DummyToken(301), Box::new(10u32));
        ctx.polls.insert(DummyToken(302), Poll::PendingInvalidToken);

        assert_eq!(
            AnchorInner::poll_updated(&mut inner, &mut ctx),
            Poll::Updated
        );

        // 输出只剩 a1
        assert_eq!(inner.vals.clone().unwrap(), vector![10u32]);
        assert!(
            ctx.unrequested.contains(&DummyToken(302)),
            "invalid token 必须触发 unrequest"
        );

        // 再次 dirty：order 仍包含 key=2，但必须不再 request a2
        ctx.requested.clear();
        AnchorInner::dirty(&mut inner, &DummyToken(1));
        ctx.polls.insert(DummyToken(1), Poll::Unchanged);
        assert_eq!(
            AnchorInner::poll_updated(&mut inner, &mut ctx),
            Poll::Unchanged
        );
        assert!(
            !ctx.requested.contains(&DummyToken(302)),
            "invalid key 必须被跳过，不应再 request 其子 Anchor"
        );
    }
    // ─────────────────────────────────────────────────────────────────
    // tail 增量输出测试(2026-09-02 刀 1):
    // pprof 实证 for_each_state 每次 click 都触发 tail push, 旧实现全量重建
    // 输出 Vector; 以下测试用 get 计数断言增量路径只读取必要元素。
    // ─────────────────────────────────────────────────────────────────

    #[test]
    fn tail_append_pushes_only_new_elements() {
        let order = order_anchor(DummyToken(1));
        let mut inner = make_inner(order.clone(), |key| {
            value_anchor(DummyToken(100 + u64::from(*key)))
        });

        let mut ctx = DummyCtx::new();
        // 初始 order = [1,2,3], 子值 10/20/30
        ctx.polls.insert(DummyToken(1), Poll::Updated);
        ctx.vals
            .insert(DummyToken(1), Box::new(vector![1u32, 2, 3]));
        ctx.polls.insert(DummyToken(101), Poll::Unchanged);
        ctx.vals.insert(DummyToken(101), Box::new(10u32));
        ctx.polls.insert(DummyToken(102), Poll::Unchanged);
        ctx.vals.insert(DummyToken(102), Box::new(20u32));
        ctx.polls.insert(DummyToken(103), Poll::Unchanged);
        ctx.vals.insert(DummyToken(103), Box::new(30u32));

        assert_eq!(
            AnchorInner::poll_updated(&mut inner, &mut ctx),
            Poll::Updated
        );
        assert_eq!(inner.vals.clone().unwrap(), vector![10u32, 20, 30]);

        // tail push: order = [1,2,3,4] — 只应 get 新元素(token 104)
        ctx.gets.set(0);
        ctx.polls.insert(DummyToken(1), Poll::Updated);
        ctx.vals
            .insert(DummyToken(1), Box::new(vector![1u32, 2, 3, 4]));
        ctx.polls.insert(DummyToken(104), Poll::Unchanged);
        ctx.vals.insert(DummyToken(104), Box::new(40u32));
        AnchorInner::dirty(&mut inner, &DummyToken(1));

        assert_eq!(
            AnchorInner::poll_updated(&mut inner, &mut ctx),
            Poll::Updated
        );
        assert_eq!(
            inner.vals.clone().unwrap(),
            vector![10u32, 20, 30, 40],
            "tail append 后输出应等于旧输出 + 新元素"
        );
        // 计数 = 1 次 order 读取 + 1 次新元素读取(旧元素零重读)
        assert_eq!(
            ctx.gets.get(),
            2,
            "tail append 增量路径只应 get 新元素(旧元素不得重读)"
        );
    }

    #[test]
    fn tail_pop_truncates_without_rereading() {
        let order = order_anchor(DummyToken(1));
        let mut inner = make_inner(order.clone(), |key| {
            value_anchor(DummyToken(400 + u64::from(*key)))
        });

        let mut ctx = DummyCtx::new();
        // 初始 order = [1,2,3]
        ctx.polls.insert(DummyToken(1), Poll::Updated);
        ctx.vals
            .insert(DummyToken(1), Box::new(vector![1u32, 2, 3]));
        ctx.polls.insert(DummyToken(401), Poll::Unchanged);
        ctx.vals.insert(DummyToken(401), Box::new(10u32));
        ctx.polls.insert(DummyToken(402), Poll::Unchanged);
        ctx.vals.insert(DummyToken(402), Box::new(20u32));
        ctx.polls.insert(DummyToken(403), Poll::Unchanged);
        ctx.vals.insert(DummyToken(403), Box::new(30u32));

        assert_eq!(
            AnchorInner::poll_updated(&mut inner, &mut ctx),
            Poll::Updated
        );

        // tail pop: order = [1,2] — 被移除 key 的 anchor 应 unrequest, 剩余元素不重读
        ctx.gets.set(0);
        ctx.unrequested.clear();
        ctx.polls.insert(DummyToken(1), Poll::Updated);
        ctx.vals.insert(DummyToken(1), Box::new(vector![1u32, 2]));
        AnchorInner::dirty(&mut inner, &DummyToken(1));

        assert_eq!(
            AnchorInner::poll_updated(&mut inner, &mut ctx),
            Poll::Updated
        );
        assert_eq!(
            inner.vals.clone().unwrap(),
            vector![10u32, 20],
            "tail pop 后输出应截断到新长度"
        );
        // 计数 = 1 次 order 读取 + 0 次元素读取(剩余元素零重读)
        assert_eq!(ctx.gets.get(), 1, "tail pop 增量路径不应重读任何剩余元素");
        assert!(
            ctx.unrequested.contains(&DummyToken(403)),
            "被移除 key 的 anchor 必须 unrequest"
        );
    }

    #[test]
    fn middle_change_still_full_rebuilds() {
        let order = order_anchor(DummyToken(1));
        let mut inner = make_inner(order.clone(), |key| {
            value_anchor(DummyToken(500 + u64::from(*key)))
        });

        let mut ctx = DummyCtx::new();
        // 初始 order = [1,2,3]
        ctx.polls.insert(DummyToken(1), Poll::Updated);
        ctx.vals
            .insert(DummyToken(1), Box::new(vector![1u32, 2, 3]));
        ctx.polls.insert(DummyToken(501), Poll::Unchanged);
        ctx.vals.insert(DummyToken(501), Box::new(10u32));
        ctx.polls.insert(DummyToken(502), Poll::Unchanged);
        ctx.vals.insert(DummyToken(502), Box::new(20u32));
        ctx.polls.insert(DummyToken(503), Poll::Unchanged);
        ctx.vals.insert(DummyToken(503), Box::new(30u32));

        assert_eq!(
            AnchorInner::poll_updated(&mut inner, &mut ctx),
            Poll::Updated
        );

        // 中间变化: order = [1,4,3] — 公共前缀断裂, 必须全量重建(get 全部元素)
        ctx.gets.set(0);
        ctx.polls.insert(DummyToken(1), Poll::Updated);
        ctx.vals
            .insert(DummyToken(1), Box::new(vector![1u32, 4, 3]));
        ctx.polls.insert(DummyToken(504), Poll::Unchanged);
        ctx.vals.insert(DummyToken(504), Box::new(40u32));
        AnchorInner::dirty(&mut inner, &DummyToken(1));

        assert_eq!(
            AnchorInner::poll_updated(&mut inner, &mut ctx),
            Poll::Updated
        );
        assert_eq!(
            inner.vals.clone().unwrap(),
            vector![10u32, 40, 30],
            "中间变化走全量重建, 输出按新顺序取值"
        );
        // 计数 = 1 次 order 读取 + 3 次全量元素读取
        assert_eq!(
            ctx.gets.get(),
            4,
            "中间变化(restructure)路径应全量读取所有元素"
        );
    }

    #[test]
    fn sliding_window_with_pending_new_child_commits_exact_order() {
        let order = order_anchor(DummyToken(1));
        let mut inner = make_inner(order.clone(), |key| {
            value_anchor(DummyToken(600 + u64::from(*key)))
        });

        let mut ctx = DummyCtx::new();
        ctx.polls.insert(DummyToken(1), Poll::Updated);
        ctx.vals
            .insert(DummyToken(1), Box::new(vector![1u32, 2, 3]));
        ctx.polls.insert(DummyToken(601), Poll::Unchanged);
        ctx.vals.insert(DummyToken(601), Box::new(10u32));
        ctx.polls.insert(DummyToken(602), Poll::Unchanged);
        ctx.vals.insert(DummyToken(602), Box::new(20u32));
        ctx.polls.insert(DummyToken(603), Poll::Unchanged);
        ctx.vals.insert(DummyToken(603), Box::new(30u32));

        assert_eq!(
            AnchorInner::poll_updated(&mut inner, &mut ctx),
            Poll::Updated
        );
        assert_eq!(inner.vals.clone().unwrap(), vector![10u32, 20, 30]);

        // 滑动窗口 [1,2,3] -> [2,3,4]，其中新节点 4 首轮返回 Poll::Pending
        ctx.polls.insert(DummyToken(1), Poll::Updated);
        ctx.vals
            .insert(DummyToken(1), Box::new(vector![2u32, 3, 4]));
        ctx.polls.insert(DummyToken(602), Poll::Unchanged);
        ctx.polls.insert(DummyToken(603), Poll::Unchanged);
        ctx.polls.insert(DummyToken(604), Poll::Pending);
        AnchorInner::dirty(&mut inner, &DummyToken(1));

        assert_eq!(
            AnchorInner::poll_updated(&mut inner, &mut ctx),
            Poll::Pending
        );

        // 第二轮：4 收敛为 Updated，order 本轮为 Unchanged；输出必须严格变为 [20, 30, 40]，
        // 不得把旧首元素 10 滞留在下标 0 并覆盖 30。
        ctx.polls.insert(DummyToken(1), Poll::Unchanged);
        ctx.polls.insert(DummyToken(604), Poll::Updated);
        ctx.vals.insert(DummyToken(604), Box::new(40u32));

        assert_eq!(
            AnchorInner::poll_updated(&mut inner, &mut ctx),
            Poll::Updated
        );
        assert_eq!(
            inner.vals.clone().unwrap(),
            vector![20u32, 30, 40],
            "跨 Poll::Pending 的滑动窗口收敛后必须严格对齐新顺序"
        );
    }

    #[test]
    fn tail_append_with_pending_new_child_preserves_incremental_path() {
        let order = order_anchor(DummyToken(1));
        let mut inner = make_inner(order.clone(), |key| {
            value_anchor(DummyToken(700 + u64::from(*key)))
        });

        let mut ctx = DummyCtx::new();
        ctx.polls.insert(DummyToken(1), Poll::Updated);
        ctx.vals.insert(DummyToken(1), Box::new(vector![1u32, 2]));
        ctx.polls.insert(DummyToken(701), Poll::Unchanged);
        ctx.vals.insert(DummyToken(701), Box::new(10u32));
        ctx.polls.insert(DummyToken(702), Poll::Unchanged);
        ctx.vals.insert(DummyToken(702), Box::new(20u32));
        assert_eq!(
            AnchorInner::poll_updated(&mut inner, &mut ctx),
            Poll::Updated
        );

        // tail append [1,2] -> [1,2,3]，新节点 3 首轮 Pending
        ctx.polls.insert(DummyToken(1), Poll::Updated);
        ctx.vals
            .insert(DummyToken(1), Box::new(vector![1u32, 2, 3]));
        ctx.polls.insert(DummyToken(703), Poll::Pending);
        AnchorInner::dirty(&mut inner, &DummyToken(1));
        assert_eq!(
            AnchorInner::poll_updated(&mut inner, &mut ctx),
            Poll::Pending
        );

        // 第二轮收敛：走 TailAppend 增量路径，仅 get order + 新元素 3
        ctx.gets.set(0);
        ctx.polls.insert(DummyToken(1), Poll::Unchanged);
        ctx.polls.insert(DummyToken(703), Poll::Updated);
        ctx.vals.insert(DummyToken(703), Box::new(30u32));
        assert_eq!(
            AnchorInner::poll_updated(&mut inner, &mut ctx),
            Poll::Updated
        );
        assert_eq!(inner.vals.clone().unwrap(), vector![10u32, 20, 30]);
        assert_eq!(
            ctx.gets.get(),
            2,
            "跨 Pending 的 tail append 收敛后仍应保持 O(k) 增量读取"
        );
    }

    #[test]
    fn single_child_dirty_in_100_requests_at_most_two_nodes() {
        let order = order_anchor(DummyToken(1));
        let mut inner = make_inner(order.clone(), |key| {
            value_anchor(DummyToken(1000 + u64::from(*key)))
        });

        let mut ctx = DummyCtx::new();
        let initial_order: Vector<u32> = (0..100u32).collect();
        ctx.polls.insert(DummyToken(1), Poll::Updated);
        ctx.vals.insert(DummyToken(1), Box::new(initial_order));
        for k in 0..100u32 {
            let tok = DummyToken(1000 + u64::from(k));
            ctx.polls.insert(tok, Poll::Unchanged);
            ctx.vals.insert(tok, Box::new(k * 10));
        }
        assert_eq!(
            AnchorInner::poll_updated(&mut inner, &mut ctx),
            Poll::Updated
        );

        // 仅第 42 号子节点变脏并更新
        ctx.requested.clear();
        ctx.gets.set(0);
        ctx.polls.insert(DummyToken(1), Poll::Unchanged);
        ctx.polls.insert(DummyToken(1042), Poll::Updated);
        ctx.vals.insert(DummyToken(1042), Box::new(9999u32));
        AnchorInner::dirty(&mut inner, &DummyToken(1042));

        assert_eq!(
            AnchorInner::poll_updated(&mut inner, &mut ctx),
            Poll::Updated
        );
        assert_eq!(
            ctx.requested.len(),
            2,
            "100 个子节点仅 1 个变化时，只应 request order + 该子节点（<=2）"
        );
        assert_eq!(ctx.requested, vec![DummyToken(1), DummyToken(1042)]);
        assert_eq!(ctx.gets.get(), 1, "仅读取 1 个变化元素");
        assert_eq!(inner.vals.as_ref().unwrap()[42], 9999u32);
        assert_eq!(inner.vals.as_ref().unwrap()[41], 410u32);

        // 空 dirty / 子节点 Unchanged 时应只 request order（1 次）并返回 Unchanged
        ctx.requested.clear();
        ctx.gets.set(0);
        ctx.polls.insert(DummyToken(1042), Poll::Unchanged);
        AnchorInner::dirty(&mut inner, &DummyToken(1042));
        assert_eq!(
            AnchorInner::poll_updated(&mut inner, &mut ctx),
            Poll::Unchanged
        );
        assert_eq!(ctx.requested, vec![DummyToken(1), DummyToken(1042)]);
        assert_eq!(ctx.gets.get(), 0);
    }

    #[test]
    fn duplicate_token_keys_update_all_slots_and_keep_shared_token_subscribed() {
        let order = order_anchor(DummyToken(1));
        // key=1 和 key=2 共享同一个子 Anchor token(900)
        let mut inner = make_inner(order.clone(), |key| {
            if *key == 1 || *key == 2 {
                value_anchor(DummyToken(900))
            } else {
                value_anchor(DummyToken(900 + u64::from(*key)))
            }
        });

        let mut ctx = DummyCtx::new();
        ctx.polls.insert(DummyToken(1), Poll::Updated);
        ctx.vals
            .insert(DummyToken(1), Box::new(vector![1u32, 3, 2]));
        ctx.polls.insert(DummyToken(900), Poll::Unchanged);
        ctx.vals.insert(DummyToken(900), Box::new(11u32));
        ctx.polls.insert(DummyToken(903), Poll::Unchanged);
        ctx.vals.insert(DummyToken(903), Box::new(33u32));

        assert_eq!(
            AnchorInner::poll_updated(&mut inner, &mut ctx),
            Poll::Updated
        );
        assert_eq!(inner.vals.clone().unwrap(), vector![11u32, 33, 11]);

        // token(900) 变脏更新：下标 0 与下标 2 必须同时更新
        ctx.requested.clear();
        ctx.polls.insert(DummyToken(1), Poll::Unchanged);
        ctx.polls.insert(DummyToken(900), Poll::Updated);
        ctx.vals.insert(DummyToken(900), Box::new(77u32));
        AnchorInner::dirty(&mut inner, &DummyToken(900));

        assert_eq!(
            AnchorInner::poll_updated(&mut inner, &mut ctx),
            Poll::Updated
        );
        assert_eq!(inner.vals.clone().unwrap(), vector![77u32, 33, 77]);

        // 移除 key=2，key=1 仍使用 token(900)：不得 unrequest token(900)
        ctx.unrequested.clear();
        ctx.polls.insert(DummyToken(1), Poll::Updated);
        ctx.vals.insert(DummyToken(1), Box::new(vector![1u32, 3]));
        AnchorInner::dirty(&mut inner, &DummyToken(1));

        assert_eq!(
            AnchorInner::poll_updated(&mut inner, &mut ctx),
            Poll::Updated
        );
        assert_eq!(inner.vals.clone().unwrap(), vector![77u32, 33]);
        assert!(
            !ctx.unrequested.contains(&DummyToken(900)),
            "仍有其他 key 持有共享 token 时不得 unrequest"
        );
    }

    #[test]
    fn cross_pending_fast_path_preserves_earlier_updated_child() {
        let order = order_anchor(DummyToken(1));
        let mut inner = make_inner(order.clone(), |key| {
            value_anchor(DummyToken(800 + u64::from(*key)))
        });

        let mut ctx = DummyCtx::new();
        ctx.polls.insert(DummyToken(1), Poll::Updated);
        ctx.vals
            .insert(DummyToken(1), Box::new(vector![1u32, 2, 3]));
        ctx.polls.insert(DummyToken(801), Poll::Unchanged);
        ctx.vals.insert(DummyToken(801), Box::new(10u32));
        ctx.polls.insert(DummyToken(802), Poll::Unchanged);
        ctx.vals.insert(DummyToken(802), Box::new(20u32));
        ctx.polls.insert(DummyToken(803), Poll::Unchanged);
        ctx.vals.insert(DummyToken(803), Box::new(30u32));

        assert_eq!(
            AnchorInner::poll_updated(&mut inner, &mut ctx),
            Poll::Updated
        );
        assert_eq!(inner.vals.clone().unwrap(), vector![10u32, 20, 30]);

        // 首轮：801 返回 Updated，803 返回 Pending
        ctx.polls.insert(DummyToken(1), Poll::Unchanged);
        ctx.polls.insert(DummyToken(801), Poll::Updated);
        ctx.vals.insert(DummyToken(801), Box::new(111u32));
        ctx.polls.insert(DummyToken(803), Poll::Pending);
        AnchorInner::dirty(&mut inner, &DummyToken(801));
        AnchorInner::dirty(&mut inner, &DummyToken(803));

        assert_eq!(
            AnchorInner::poll_updated(&mut inner, &mut ctx),
            Poll::Pending
        );
        // 尚在 Pending 时不得提前修改 committed vals
        assert_eq!(inner.vals.clone().unwrap(), vector![10u32, 20, 30]);

        // 次轮：模拟引擎因 read_gen 已写回导致 801 若被重问会返回 Unchanged，
        // 此时 803 返回 Updated；801 的更新不得丢失
        ctx.requested.clear();
        ctx.polls.insert(DummyToken(801), Poll::Unchanged);
        ctx.polls.insert(DummyToken(803), Poll::Updated);
        ctx.vals.insert(DummyToken(803), Box::new(333u32));

        assert_eq!(
            AnchorInner::poll_updated(&mut inner, &mut ctx),
            Poll::Updated
        );
        assert_eq!(
            ctx.requested,
            vec![DummyToken(1), DummyToken(803)],
            "次轮只应补请求 Pending 的子节点"
        );
        assert_eq!(
            inner.vals.clone().unwrap(),
            vector![111u32, 20, 333],
            "跨 Pending 收敛后先更新的子项 801 不得丢失"
        );
    }

    #[test]
    fn cross_pending_order_flip_back_after_restructure_rerequests_and_preserves_updates() {
        let order = order_anchor(DummyToken(1));
        let mut inner = make_inner(order.clone(), |key| {
            value_anchor(DummyToken(1200 + u64::from(*key)))
        });

        let mut ctx = DummyCtx::new();
        ctx.polls.insert(DummyToken(1), Poll::Updated);
        ctx.vals
            .insert(DummyToken(1), Box::new(vector![1u32, 2, 3]));
        for k in 1..=3u32 {
            let tok = DummyToken(1200 + u64::from(k));
            ctx.polls.insert(tok, Poll::Unchanged);
            ctx.vals.insert(tok, Box::new(k * 10));
        }
        assert_eq!(
            AnchorInner::poll_updated(&mut inner, &mut ctx),
            Poll::Updated
        );
        assert_eq!(inner.vals.clone().unwrap(), vector![10u32, 20, 30]);

        // Poll 1: [1,2,3] -> [4,2,3]（Restructure + unrequest 1；child 2 Updated，child 4 Pending）
        ctx.unrequested.clear();
        ctx.polls.insert(DummyToken(1), Poll::Updated);
        ctx.vals
            .insert(DummyToken(1), Box::new(vector![4u32, 2, 3]));
        ctx.polls.insert(DummyToken(1202), Poll::Updated);
        ctx.vals.insert(DummyToken(1202), Box::new(222u32));
        ctx.polls.insert(DummyToken(1204), Poll::Pending);
        AnchorInner::dirty(&mut inner, &DummyToken(1));
        assert_eq!(
            AnchorInner::poll_updated(&mut inner, &mut ctx),
            Poll::Pending
        );
        assert!(ctx.unrequested.contains(&DummyToken(1201)));

        // Poll 2: 翻转回 [1,2,3]（模拟 read_gen 已推进导致 child 2 返回 Unchanged）
        ctx.requested.clear();
        ctx.polls.insert(DummyToken(1), Poll::Updated);
        ctx.vals
            .insert(DummyToken(1), Box::new(vector![1u32, 2, 3]));
        ctx.polls.insert(DummyToken(1201), Poll::Unchanged);
        ctx.polls.insert(DummyToken(1202), Poll::Unchanged);
        ctx.polls.insert(DummyToken(1203), Poll::Unchanged);
        AnchorInner::dirty(&mut inner, &DummyToken(1));

        assert_eq!(
            AnchorInner::poll_updated(&mut inner, &mut ctx),
            Poll::Updated
        );
        assert!(
            ctx.requested.contains(&DummyToken(1201)),
            "曾被 unrequest 的 key=1 必须被重新 request"
        );
        assert!(
            ctx.requested.contains(&DummyToken(1203)),
            "必须补齐重测 key=3"
        );
        assert_eq!(
            inner.vals.clone().unwrap(),
            vector![10u32, 222, 30],
            "Restructure Pending 期间已更新的 child 2 值不得丢失"
        );
    }

    #[test]
    fn cross_pending_order_flip_back_after_tail_remove_rerequests_removed_child() {
        let order = order_anchor(DummyToken(1));
        let mut inner = make_inner(order.clone(), |key| {
            value_anchor(DummyToken(1300 + u64::from(*key)))
        });

        let mut ctx = DummyCtx::new();
        ctx.polls.insert(DummyToken(1), Poll::Updated);
        ctx.vals
            .insert(DummyToken(1), Box::new(vector![1u32, 2, 3]));
        for k in 1..=3u32 {
            let tok = DummyToken(1300 + u64::from(k));
            ctx.polls.insert(tok, Poll::Unchanged);
            ctx.vals.insert(tok, Box::new(k * 10));
        }
        assert_eq!(
            AnchorInner::poll_updated(&mut inner, &mut ctx),
            Poll::Updated
        );

        // Poll 1: [1,2,3] -> [1,2]（TailRemove，unrequest 3；同时 child 2 Pending）
        ctx.unrequested.clear();
        ctx.polls.insert(DummyToken(1), Poll::Updated);
        ctx.vals.insert(DummyToken(1), Box::new(vector![1u32, 2]));
        ctx.polls.insert(DummyToken(1302), Poll::Pending);
        AnchorInner::dirty(&mut inner, &DummyToken(1));
        AnchorInner::dirty(&mut inner, &DummyToken(1302));
        assert_eq!(
            AnchorInner::poll_updated(&mut inner, &mut ctx),
            Poll::Pending
        );
        assert!(ctx.unrequested.contains(&DummyToken(1303)));

        // Poll 2: 翻转回 [1,2,3]，全部 Ready
        ctx.requested.clear();
        ctx.polls.insert(DummyToken(1), Poll::Updated);
        ctx.vals
            .insert(DummyToken(1), Box::new(vector![1u32, 2, 3]));
        ctx.polls.insert(DummyToken(1302), Poll::Updated);
        ctx.vals.insert(DummyToken(1302), Box::new(222u32));
        ctx.polls.insert(DummyToken(1303), Poll::Unchanged);
        AnchorInner::dirty(&mut inner, &DummyToken(1));

        assert_eq!(
            AnchorInner::poll_updated(&mut inner, &mut ctx),
            Poll::Updated
        );
        assert!(
            ctx.requested.contains(&DummyToken(1303)),
            "曾被 TailRemove unrequest 的 key=3 必须被重新 request"
        );
        assert_eq!(inner.vals.clone().unwrap(), vector![10u32, 222, 30]);
    }

    #[test]
    fn real_engine_single_child_update_in_100_items_keeps_requests_sublinear() {
        use crate::singlethread::{Engine, Var, waiting_stats_snapshot};

        let mut engine = Engine::new();
        let vars: Vec<Var<u32>> = (0..100u32).map(Var::new).collect();
        let watches: Vec<_> = vars.iter().map(Var::watch).collect();
        let order_var = Var::new((0..100u32).collect::<Vector<u32>>());
        let collected = DynamicKeyedVectorCollect::new_to_anchor(order_var.watch(), move |k| {
            watches[*k as usize].clone()
        });

        let initial = engine.get(&collected);
        assert_eq!(initial.len(), 100);
        assert_eq!(initial[50], 50);

        let before = waiting_stats_snapshot();
        vars[50].set(5000);
        let updated = engine.get(&collected);
        let after = waiting_stats_snapshot();

        assert_eq!(updated[50], 5000);
        assert_eq!(updated[49], 49);
        let req_delta =
            (after.req_updated - before.req_updated) + (after.req_unchanged - before.req_unchanged);
        assert!(
            req_delta <= 5,
            "100 项改 1 项的 request 增量应为 O(1) (<=5)，实际 req_delta={req_delta}"
        );
    }

    #[test]
    fn tail_append_pending_then_tail_remove_converges_without_stale_values() {
        let order = order_anchor(DummyToken(1));
        let mut inner = make_inner(order.clone(), |key| {
            value_anchor(DummyToken(1400 + u64::from(*key)))
        });

        let mut ctx = DummyCtx::new();
        ctx.polls.insert(DummyToken(1), Poll::Updated);
        ctx.vals.insert(DummyToken(1), Box::new(vector![1u32, 2]));
        ctx.polls.insert(DummyToken(1401), Poll::Unchanged);
        ctx.vals.insert(DummyToken(1401), Box::new(10u32));
        ctx.polls.insert(DummyToken(1402), Poll::Unchanged);
        ctx.vals.insert(DummyToken(1402), Box::new(20u32));
        assert_eq!(
            AnchorInner::poll_updated(&mut inner, &mut ctx),
            Poll::Updated
        );

        // Poll 1: TailAppend [1,2] -> [1,2,3], child 1 Updated (111), child 3 Pending
        ctx.polls.insert(DummyToken(1), Poll::Updated);
        ctx.vals
            .insert(DummyToken(1), Box::new(vector![1u32, 2, 3]));
        ctx.polls.insert(DummyToken(1401), Poll::Updated);
        ctx.vals.insert(DummyToken(1401), Box::new(111u32));
        ctx.polls.insert(DummyToken(1403), Poll::Pending);
        AnchorInner::dirty(&mut inner, &DummyToken(1));
        AnchorInner::dirty(&mut inner, &DummyToken(1401));
        assert_eq!(
            AnchorInner::poll_updated(&mut inner, &mut ctx),
            Poll::Pending
        );

        // Poll 2: TailRemove -> [1], child 1 already Updated in Poll 1 (now Unchanged)
        ctx.unrequested.clear();
        ctx.polls.insert(DummyToken(1), Poll::Updated);
        ctx.vals.insert(DummyToken(1), Box::new(vector![1u32]));
        ctx.polls.insert(DummyToken(1401), Poll::Unchanged);
        AnchorInner::dirty(&mut inner, &DummyToken(1));
        assert_eq!(
            AnchorInner::poll_updated(&mut inner, &mut ctx),
            Poll::Updated
        );
        assert!(ctx.unrequested.contains(&DummyToken(1402)));
        assert!(ctx.unrequested.contains(&DummyToken(1403)));
        assert_eq!(inner.vals.clone().unwrap(), vector![111u32]);
    }

    #[test]
    fn tail_remove_pending_then_restructure_converges_cleanly() {
        let order = order_anchor(DummyToken(1));
        let mut inner = make_inner(order.clone(), |key| {
            value_anchor(DummyToken(1500 + u64::from(*key)))
        });

        let mut ctx = DummyCtx::new();
        ctx.polls.insert(DummyToken(1), Poll::Updated);
        ctx.vals
            .insert(DummyToken(1), Box::new(vector![1u32, 2, 3]));
        for k in 1..=3u32 {
            let tok = DummyToken(1500 + u64::from(k));
            ctx.polls.insert(tok, Poll::Unchanged);
            ctx.vals.insert(tok, Box::new(k * 10));
        }
        assert_eq!(
            AnchorInner::poll_updated(&mut inner, &mut ctx),
            Poll::Updated
        );

        // Poll 1: TailRemove [1,2,3] -> [1,2], child 1 Updated (111), child 2 Pending
        ctx.unrequested.clear();
        ctx.polls.insert(DummyToken(1), Poll::Updated);
        ctx.vals.insert(DummyToken(1), Box::new(vector![1u32, 2]));
        ctx.polls.insert(DummyToken(1501), Poll::Updated);
        ctx.vals.insert(DummyToken(1501), Box::new(111u32));
        ctx.polls.insert(DummyToken(1502), Poll::Pending);
        AnchorInner::dirty(&mut inner, &DummyToken(1));
        AnchorInner::dirty(&mut inner, &DummyToken(1501));
        AnchorInner::dirty(&mut inner, &DummyToken(1502));
        assert_eq!(
            AnchorInner::poll_updated(&mut inner, &mut ctx),
            Poll::Pending
        );
        assert!(ctx.unrequested.contains(&DummyToken(1503)));

        // Poll 2: Restructure -> [4,1,2], child 4 Ready (40), child 2 Ready (20)
        ctx.polls.insert(DummyToken(1), Poll::Updated);
        ctx.vals
            .insert(DummyToken(1), Box::new(vector![4u32, 1, 2]));
        ctx.polls.insert(DummyToken(1501), Poll::Unchanged);
        ctx.polls.insert(DummyToken(1502), Poll::Updated);
        ctx.vals.insert(DummyToken(1502), Box::new(222u32));
        ctx.polls.insert(DummyToken(1504), Poll::Updated);
        ctx.vals.insert(DummyToken(1504), Box::new(40u32));
        AnchorInner::dirty(&mut inner, &DummyToken(1));
        assert_eq!(
            AnchorInner::poll_updated(&mut inner, &mut ctx),
            Poll::Updated
        );
        assert_eq!(inner.vals.clone().unwrap(), vector![40u32, 111, 222]);
    }

    #[test]
    fn pending_invalid_token_on_order_and_on_child_during_tail_append() {
        // 1) PendingInvalidToken on `order` unrequests order & all cached children and returns empty Vector
        let order = order_anchor(DummyToken(1));
        let mut inner = make_inner(order.clone(), |key| {
            value_anchor(DummyToken(1600 + u64::from(*key)))
        });
        let mut ctx = DummyCtx::new();
        ctx.polls.insert(DummyToken(1), Poll::Updated);
        ctx.vals.insert(DummyToken(1), Box::new(vector![1u32, 2]));
        ctx.polls.insert(DummyToken(1601), Poll::Unchanged);
        ctx.vals.insert(DummyToken(1601), Box::new(10u32));
        ctx.polls.insert(DummyToken(1602), Poll::Unchanged);
        ctx.vals.insert(DummyToken(1602), Box::new(20u32));
        assert_eq!(
            AnchorInner::poll_updated(&mut inner, &mut ctx),
            Poll::Updated
        );

        ctx.unrequested.clear();
        ctx.polls.insert(DummyToken(1), Poll::PendingInvalidToken);
        AnchorInner::dirty(&mut inner, &DummyToken(1));
        assert_eq!(
            AnchorInner::poll_updated(&mut inner, &mut ctx),
            Poll::Updated
        );
        assert_eq!(inner.vals.clone().unwrap(), vector![]);
        assert!(ctx.unrequested.contains(&DummyToken(1)));
        assert!(ctx.unrequested.contains(&DummyToken(1601)));
        assert!(ctx.unrequested.contains(&DummyToken(1602)));

        // 2) PendingInvalidToken on child during TailAppend (with another appended child Pending)
        let order2 = order_anchor(DummyToken(2));
        let mut inner2 = make_inner(order2, |key| {
            value_anchor(DummyToken(1700 + u64::from(*key)))
        });
        let mut ctx2 = DummyCtx::new();
        ctx2.polls.insert(DummyToken(2), Poll::Updated);
        ctx2.vals.insert(DummyToken(2), Box::new(vector![1u32, 2]));
        ctx2.polls.insert(DummyToken(1701), Poll::Unchanged);
        ctx2.vals.insert(DummyToken(1701), Box::new(10u32));
        ctx2.polls.insert(DummyToken(1702), Poll::Unchanged);
        ctx2.vals.insert(DummyToken(1702), Box::new(20u32));
        assert_eq!(
            AnchorInner::poll_updated(&mut inner2, &mut ctx2),
            Poll::Updated
        );

        ctx2.unrequested.clear();
        ctx2.polls.insert(DummyToken(2), Poll::Updated);
        ctx2.vals
            .insert(DummyToken(2), Box::new(vector![1u32, 2, 3, 4]));
        ctx2.polls.insert(DummyToken(1703), Poll::PendingInvalidToken);
        ctx2.polls.insert(DummyToken(1704), Poll::Pending);
        AnchorInner::dirty(&mut inner2, &DummyToken(2));
        assert_eq!(
            AnchorInner::poll_updated(&mut inner2, &mut ctx2),
            Poll::Pending
        );
        assert!(ctx2.unrequested.contains(&DummyToken(1703)));

        ctx2.requested.clear();
        ctx2.polls.insert(DummyToken(2), Poll::Unchanged);
        ctx2.polls.insert(DummyToken(1704), Poll::Updated);
        ctx2.vals.insert(DummyToken(1704), Box::new(40u32));
        assert_eq!(
            AnchorInner::poll_updated(&mut inner2, &mut ctx2),
            Poll::Updated
        );
        assert_eq!(inner2.vals.clone().unwrap(), vector![10u32, 20, 40]);
        assert!(!ctx2.requested.contains(&DummyToken(1703)));
    }
}
