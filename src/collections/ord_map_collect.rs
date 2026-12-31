/*
 * @Author: Rais
 * @Date: 2022-09-14 11:08:53
 * @LastEditTime: 2025-12-09 01:17:30
 * @LastEditors: Rais
 * @Description:
 */

use crate::im_rc::ordmap::{self, DiffItem};

use crate::im_rc::OrdMap;

use crate::expert::{
    Anchor, AnchorHandle, AnchorInner, Engine, OutputContext, Poll, UpdateContext,
    constant::Constant,
};
use emg_hasher::std::{HashMap, HashSet};
use smallvec::SmallVec;
use std::collections::BTreeSet;
use std::panic::Location;
use std::sync::OnceLock;

type AnchorToken<E> = <<E as Engine>::AnchorHandle as AnchorHandle>::Token;

#[inline]
fn debug_collect_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| emg_debug_env::bool_lenient("ANCHORS_DEBUG_COLLECT"))
}

// ╔══════════════════════════════════════════════════════════════════════════════╗
// ║ 从静态字典或迭代器直接构建 Anchor<OrdMap<..>>，内部统一走流式收集器以规避重入 ║
// ╚══════════════════════════════════════════════════════════════════════════════╝
/// 兼容旧 API：保留类型名，内部委派给流式收集器。
pub struct OrdMapCollect;
impl OrdMapCollect {
    #[track_caller]
    pub fn new_to_anchor<I, V, E>(anchors: OrdMap<I, Anchor<V, E>>) -> Anchor<OrdMap<I, V>, E>
    where
        <E as Engine>::AnchorHandle: PartialOrd + Ord,
        V: Clone + 'static,
        I: 'static + Clone + std::cmp::Ord,
        E: Engine,
    {
        OrdMapCollectStream::from_value(anchors)
    }
}

impl<I, V, E> From<OrdMap<I, Anchor<V, E>>> for Anchor<OrdMap<I, V>, E>
where
    <E as Engine>::AnchorHandle: PartialOrd + Ord,
    V: std::clone::Clone + 'static,
    I: 'static + Clone + std::cmp::Ord,
    E: Engine,
{
    #[track_caller]
    fn from(value: OrdMap<I, Anchor<V, E>>) -> Self {
        // 将静态字典包成 Constant，再交给流式收集器统一处理，保证依赖链稳定
        OrdMapCollectStream::from_value(value)
    }
}

// 保留原 API，但内部使用流式收集器；限制为单线程 Engine 以匹配 Var 的 Engine 类型。
impl<I, V>
    From<Anchor<OrdMap<I, Anchor<V, crate::singlethread::Engine>>, crate::singlethread::Engine>>
    for Anchor<OrdMap<I, V>, crate::singlethread::Engine>
where
    <crate::singlethread::Engine as Engine>::AnchorHandle: PartialOrd + Ord,
    V: std::clone::Clone + 'static,
    I: 'static + Clone + std::cmp::Ord,
{
    #[track_caller]
    fn from(
        value: Anchor<
            OrdMap<I, Anchor<V, crate::singlethread::Engine>>,
            crate::singlethread::Engine,
        >,
    ) -> Self {
        OrdMapCollectStream::new_to_anchor(value)
    }
}

impl<I, V, E> std::iter::FromIterator<(I, Anchor<V, E>)> for Anchor<OrdMap<I, V>, E>
where
    <E as Engine>::AnchorHandle: PartialOrd + Ord,
    V: std::clone::Clone + 'static,
    I: 'static + Clone + std::cmp::Ord,
    E: Engine,
{
    #[track_caller]
    fn from_iter<T>(iter: T) -> Self
    where
        T: IntoIterator<Item = (I, Anchor<V, E>)>,
    {
        let anchors: OrdMap<I, Anchor<V, E>> = iter.into_iter().collect();
        OrdMapCollectStream::from_value(anchors)
    }
}

impl<'a, I, V, E> std::iter::FromIterator<&'a (I, Anchor<V, E>)> for Anchor<OrdMap<I, V>, E>
where
    <E as Engine>::AnchorHandle: PartialOrd + Ord,
    V: std::clone::Clone + 'static,
    I: 'static + Clone + std::cmp::Ord,
    E: Engine,
{
    #[track_caller]
    fn from_iter<T>(iter: T) -> Self
    where
        T: IntoIterator<Item = &'a (I, Anchor<V, E>)>,
    {
        let anchors: OrdMap<I, Anchor<V, E>> = iter.into_iter().cloned().collect();
        OrdMapCollectStream::from_value(anchors)
    }
}

impl<'a, I, V, E> std::iter::FromIterator<(&'a I, &'a Anchor<V, E>)> for Anchor<OrdMap<I, V>, E>
where
    <E as Engine>::AnchorHandle: PartialOrd + Ord,
    V: std::clone::Clone + 'static,
    I: 'static + Clone + std::cmp::Ord,
    E: Engine,
{
    #[track_caller]
    fn from_iter<T>(iter: T) -> Self
    where
        T: IntoIterator<Item = (&'a I, &'a Anchor<V, E>)>,
    {
        let anchors: OrdMap<I, Anchor<V, E>> = iter
            .into_iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        OrdMapCollectStream::from_value(anchors)
    }
}

// pub struct OrdMapCollect<I, V, E: Engine> {
//     anchors: OrdMap<I, Anchor<V, E>>,
//     vals: Option<OrdMap<I, V>>,
//     dirty: bool,
//     location: &'static Location<'static>,
// }

// impl<I: 'static + Clone + std::cmp::Ord, V, E: Engine> OrdMapCollect<I, V, E>
// where
//     <E as Engine>::AnchorHandle: PartialOrd + Ord,
//     V: std::clone::Clone + 'static,
//     //TODO 通过特化 制作PartialEq版本, (im_rc 在 PartialEq 的情况下 对比 ,没有Eq 性能高)
//     //TODO 制作 vector smallvec 的对比版本
//     // OrdMap<I, V>: std::cmp::Eq,
// {
//     #[track_caller]
//     pub fn new_to_anchor(anchors: OrdMap<I, Anchor<V, E>>) -> Anchor<OrdMap<I, V>, E> {
//         E::mount(Self {
//             anchors,
//             vals: None,
//             dirty: true,
//             location: Location::caller(),
//         })
//     }
// }

// impl<I, V, E> AnchorInner<E> for OrdMapCollect<I, V, E>
// where
//     <E as Engine>::AnchorHandle: PartialOrd + Ord,
//     V: std::clone::Clone + 'static,
//     I: 'static + Clone + std::cmp::Ord,
//     E: Engine,
//     // OrdMap<I, V>: std::cmp::Eq,
// {
//     type Output = OrdMap<I, V>;
//     fn dirty(&mut self, _edge: &<E::AnchorHandle as AnchorHandle>::Token) {
//         // self.vals = None;
//         self.dirty = true;
//     }

//     fn poll_updated<G: UpdateContext<Engine = E>>(&mut self, ctx: &mut G) -> Poll {
//         let mut changed = false;

//         if self.dirty {
//             let polls = self
//                 .anchors
//                 .iter()
//                 .try_fold(vec![], |mut acc, (i, anchor)| {
//                     let s = ctx.request(anchor, true);
//                     if s == Poll::Pending {
//                         None
//                     } else {
//                         acc.push((s, (i, anchor)));
//                         Some(acc)
//                     }
//                 });

//             if polls.is_none() {
//                 return Poll::Pending;
//             }

//             self.dirty = false;

//             if let Some(ref mut old_vals) = self.vals {
//                 for (poll, (i, anchor)) in &polls.unwrap() {
//                     if &Poll::Updated == poll {
//                         old_vals.insert((**i).clone(), ctx.get(anchor).clone());
//                         changed = true;
//                     }
//                 }
//             } else {
//                 // self.vals = Some(
//                 //     self.anchors
//                 //         .iter()
//                 //         .map(|(i, anchor)| (i.clone(), ctx.get(anchor).clone()))
//                 //         .collect(),
//                 // );
//                 // changed = true;

//                 let pool = ordmap::OrdMapPool::new(self.anchors.len());
//                 let mut dict = OrdMap::with_pool(&pool);

//                 self.anchors
//                     .iter()
//                     .map(|(i, anchor)| (i.clone(), ctx.get(anchor).clone()))
//                     .collect_into(&mut dict);

//                 self.vals = Some(dict);
//                 changed = true;
//             }
//         }

//         if changed {
//             Poll::Updated
//         } else {
//             Poll::Unchanged
//         }
//     }

//     fn output<'slf, 'out, G: OutputContext<'out, Engine = E>>(
//         &'slf self,
//         _ctx: &mut G,
//     ) -> &'out Self::Output
//     where
//         'slf: 'out,
//     {
//         self.vals.as_ref().unwrap()
//     }

//     fn debug_location(&self) -> Option<(&'static str, &'static Location<'static>)> {
//         Some(("DictCollect", self.location))
//     }
// }

/// 流式版本：只挂一次节点，后续通过输入 Anchor 更新，可增删键且避免 then 的重入风险。
pub struct OrdMapCollectStream<I, V, E: Engine> {
    input: Anchor<OrdMap<I, Anchor<V, E>>, E>,
    vals: Option<OrdMap<I, V>>,
    last_input: Option<OrdMap<I, Anchor<V, E>>>,
    token_to_keys: HashMap<AnchorToken<E>, SmallVec<[I; 1]>>,
    input_dirty: bool,
    dirty_tokens: HashSet<AnchorToken<E>>,
    pending_keys: BTreeSet<I>,
    pending_new_keys: BTreeSet<I>,
    pending_updated_keys: BTreeSet<I>,
    pending_removed_keys: BTreeSet<I>,
    pending_changed: bool,
    /// 记录曾经遇到过的失效 key，避免在输入未变化时反复 request 死 token 造成刷屏。
    invalid_keys: BTreeSet<I>,
    location: &'static Location<'static>,
}

impl<I: 'static + Clone + std::cmp::Ord, V, E: Engine> OrdMapCollectStream<I, V, E>
where
    <E as Engine>::AnchorHandle: PartialOrd + Ord,
    V: std::clone::Clone + 'static,
{
    #[track_caller]
    pub fn new_to_anchor(input: Anchor<OrdMap<I, Anchor<V, E>>, E>) -> Anchor<OrdMap<I, V>, E> {
        E::mount(Self {
            input,
            vals: None,
            last_input: None,
            token_to_keys: HashMap::default(),
            input_dirty: true,
            dirty_tokens: HashSet::default(),
            pending_keys: BTreeSet::new(),
            pending_new_keys: BTreeSet::new(),
            pending_updated_keys: BTreeSet::new(),
            pending_removed_keys: BTreeSet::new(),
            pending_changed: false,
            invalid_keys: BTreeSet::new(),
            location: Location::caller(),
        })
    }

    #[track_caller]
    pub fn from_value(dict: OrdMap<I, Anchor<V, E>>) -> Anchor<OrdMap<I, V>, E> {
        let input = Constant::new_internal::<E>(dict);
        Self::new_to_anchor(input)
    }

    fn track_token_key(
        token_to_keys: &mut HashMap<AnchorToken<E>, SmallVec<[I; 1]>>,
        token: AnchorToken<E>,
        key: &I,
    ) {
        let keys = token_to_keys.entry(token).or_default();
        if !keys.iter().any(|existing| existing == key) {
            keys.push(key.clone());
        }
    }

    /// 从 `token_to_keys` 移除 `(token, key)`；仅当之前确实存在且移除后不再有其他 key 引用该 token 时返回 true。
    fn untrack_token_key(
        token_to_keys: &mut HashMap<AnchorToken<E>, SmallVec<[I; 1]>>,
        token: AnchorToken<E>,
        key: &I,
    ) -> bool {
        let Some(keys) = token_to_keys.get_mut(&token) else {
            return false;
        };
        let Some(pos) = keys.iter().position(|existing| existing == key) else {
            return false;
        };
        keys.swap_remove(pos);
        if keys.is_empty() {
            token_to_keys.remove(&token);
            true
        } else {
            false
        }
    }
}

impl<I, V, E> AnchorInner<E> for OrdMapCollectStream<I, V, E>
where
    <E as Engine>::AnchorHandle: PartialOrd + Ord,
    V: std::clone::Clone + 'static,
    I: 'static + Clone + std::cmp::Ord,
    E: Engine,
{
    type Output = OrdMap<I, V>;
    fn dirty(&mut self, edge: &<E::AnchorHandle as AnchorHandle>::Token) {
        if *edge == self.input.token() {
            self.input_dirty = true;
        } else {
            self.dirty_tokens.insert(*edge);
        }
    }

    fn poll_updated<G: UpdateContext<Engine = E>>(&mut self, ctx: &mut G) -> Poll {
        if debug_collect_enabled() {
            println!(
                "OrdMapCollectStream poll: input_dirty={} dirty_tokens={} loc={:?}",
                self.input_dirty,
                self.dirty_tokens.len(),
                self.location
            );
        }

        // ─────────────────────────────────────────────────────────────
        // anchors 契约说明（非常重要）：
        // - `poll_updated` 只有在“本轮 request 了某个未就绪子 Anchor”时才允许返回 Pending。
        // - 当 input Updated 时，必须在同一轮直接进入增量 diff 逻辑。
        // ─────────────────────────────────────────────────────────────

        // 1) 先 request 输入字典，确保依赖关系/必要性正确，同时判定是否需要增量 diff。
        let input_poll = ctx.request(&self.input, true);
        if input_poll.is_waiting() {
            return Poll::Pending;
        }
        match input_poll {
            Poll::PendingInvalidToken => {
                // 输入 token 失效属于“无法恢复的依赖丢失”，交给上层/引擎做冻结或 panic（无历史输出）。
                return Poll::PendingInvalidToken;
            }
            Poll::Updated => {
                // 输入字典已更新：即使本节点未收到 dirty 通知，也必须增量 diff。
                self.input_dirty = true;
                // 输入已变化：之前记录的 invalid key 可能被替换为新的有效 Anchor，需要清空后重新判定。
                self.invalid_keys.clear();
            }
            Poll::Unchanged | Poll::Pending => {}
        };

        // 2) 快路径：无输入变化、无子项 dirty、无挂起任务 -> 直接 Unchanged（仅 request 了 input）。
        if self.last_input.is_some()
            && self.vals.is_some()
            && !self.input_dirty
            && self.dirty_tokens.is_empty()
            && self.pending_keys.is_empty()
            && self.pending_updated_keys.is_empty()
            && self.pending_removed_keys.is_empty()
            && !self.pending_changed
        {
            return Poll::Unchanged;
        }

        // 3) 首次构建或 input_dirty 时：通过 `OrdMap::diff` 增量收集待 request 的 key 与退订被移除的 Anchor。
        let dict_in = ctx.get(&self.input).clone();
        if self.last_input.is_none() {
            self.token_to_keys.clear();
            for (k, anchor) in dict_in.iter() {
                if self.invalid_keys.contains(k) {
                    continue;
                }
                Self::track_token_key(&mut self.token_to_keys, anchor.token(), k);
                self.pending_keys.insert(k.clone());
                self.pending_new_keys.insert(k.clone());
            }
            self.last_input = Some(dict_in.clone());
            self.input_dirty = false;
            self.dirty_tokens.clear();
            self.pending_changed = true;
        } else if self.input_dirty {
            let prev = self.last_input.as_ref().expect("last_input 已判定非 None");
            for item in prev.diff(&dict_in) {
                match item {
                    DiffItem::Add(k, new_a) => {
                        if self.invalid_keys.contains(k) {
                            continue;
                        }
                        Self::track_token_key(&mut self.token_to_keys, new_a.token(), k);
                        self.pending_removed_keys.remove(k);
                        self.pending_keys.insert(k.clone());
                        self.pending_new_keys.insert(k.clone());
                    }
                    DiffItem::Update {
                        old: (_, old_a),
                        new: (k, new_a),
                    } => {
                        if old_a != new_a {
                            if Self::untrack_token_key(&mut self.token_to_keys, old_a.token(), k) {
                                ctx.unrequest(old_a);
                            }
                            if !self.invalid_keys.contains(k) {
                                Self::track_token_key(&mut self.token_to_keys, new_a.token(), k);
                                self.pending_removed_keys.remove(k);
                                self.pending_keys.insert(k.clone());
                                self.pending_new_keys.insert(k.clone());
                            }
                        }
                    }
                    DiffItem::Remove(k, old_a) => {
                        if Self::untrack_token_key(&mut self.token_to_keys, old_a.token(), k) {
                            ctx.unrequest(old_a);
                        }
                        self.pending_keys.remove(k);
                        self.pending_new_keys.remove(k);
                        self.pending_updated_keys.remove(k);
                        if self.vals.as_ref().is_some_and(|v| v.contains_key(k)) {
                            self.pending_removed_keys.insert(k.clone());
                            self.pending_changed = true;
                        }
                    }
                }
            }
            self.last_input = Some(dict_in.clone());
            self.input_dirty = false;
        }

        // 4) 将 dirty_tokens 映射为受影响的 key（已过滤 invalid_keys）并入 pending_keys。
        for token in self.dirty_tokens.drain() {
            if let Some(keys) = self.token_to_keys.get(&token) {
                for k in keys {
                    if !self.invalid_keys.contains(k) {
                        self.pending_keys.insert(k.clone());
                    }
                }
            }
        }

        // 5) 仅 request 本轮受影响的 key（去重后由 BTreeSet 保序）。
        let keys_to_poll = std::mem::take(&mut self.pending_keys);
        for k in keys_to_poll {
            let Some(anchor) = dict_in.get(&k) else {
                self.pending_new_keys.remove(&k);
                self.pending_updated_keys.remove(&k);
                continue;
            };
            let poll = ctx.request(anchor, true);
            match poll {
                Poll::Pending => {
                    self.pending_keys.insert(k);
                }
                Poll::PendingInvalidToken => {
                    self.pending_new_keys.remove(&k);
                    self.pending_updated_keys.remove(&k);
                    self.invalid_keys.insert(k.clone());
                    if Self::untrack_token_key(&mut self.token_to_keys, anchor.token(), &k) {
                        ctx.unrequest(anchor);
                    }
                    if self.vals.as_ref().is_some_and(|v| v.contains_key(&k)) {
                        self.pending_removed_keys.insert(k);
                        self.pending_changed = true;
                    }
                }
                Poll::Updated => {
                    self.pending_new_keys.remove(&k);
                    self.pending_removed_keys.remove(&k);
                    self.pending_updated_keys.insert(k);
                    self.pending_changed = true;
                }
                Poll::Unchanged => {
                    if self.pending_new_keys.remove(&k) {
                        self.pending_removed_keys.remove(&k);
                        self.pending_updated_keys.insert(k);
                        self.pending_changed = true;
                    }
                }
            }
        }

        if !self.pending_keys.is_empty() {
            // 仍有子节点 Pending：保留 pending_changed / pending_updated_keys / pending_removed_keys，
            // 等待下一轮全部就绪后统一提交到 vals。
            return Poll::Pending;
        }

        // 6) 全部待处理子节点已就绪，增量提交到 vals（O(Δ log N)）。
        let mut changed = std::mem::take(&mut self.pending_changed);
        if self.vals.is_none() {
            let pool = ordmap::OrdMapPool::new(self.pending_updated_keys.len());
            let mut dict = OrdMap::with_pool(&pool);
            for k in std::mem::take(&mut self.pending_updated_keys) {
                if let Some(anchor) = dict_in.get(&k) {
                    dict.insert(k, ctx.get(anchor).clone());
                }
            }
            self.pending_removed_keys.clear();
            self.vals = Some(dict);
            changed = true;
        } else {
            let old_vals = self.vals.as_mut().expect("vals 已判定非 None");
            for k in std::mem::take(&mut self.pending_removed_keys) {
                if old_vals.remove(&k).is_some() {
                    changed = true;
                }
            }
            for k in std::mem::take(&mut self.pending_updated_keys) {
                if let Some(anchor) = dict_in.get(&k) {
                    old_vals.insert(k, ctx.get(anchor).clone());
                    changed = true;
                }
            }
        }

        if debug_collect_enabled() {
            println!(
                "OrdMapCollectStream 增量提交完成，条目={} changed={} loc={:?}",
                self.vals.as_ref().map_or(0, OrdMap::len),
                changed,
                self.location
            );
        }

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
        self.vals.as_ref().unwrap()
    }

    fn debug_location(&self) -> Option<(&'static str, &'static Location<'static>)> {
        Some(("DictCollectStream", self.location))
    }
}

#[cfg(test)]
mod test {

    use crate::im_rc::OrdMap;

    use super::OrdMapCollectStream;
    use crate::expert::{
        AnchorHandle, AnchorInner, Engine as AnchorEngine, OutputContext, Poll, UpdateContext,
    };
    use crate::{dict, singlethread::*};
    use emg_hasher::std::{HashMap, HashSet};
    use std::any::Any;
    use std::collections::BTreeSet;
    use std::panic::Location;

    type Token = <<Engine as AnchorEngine>::AnchorHandle as AnchorHandle>::Token;

    /// ////////////////////////////////////////////////////////////////////////////
    /// 回归：防止 “input Updated => dirty=true; return Pending” 这种违规 Pending
    ///
    /// 说明：
    /// - 我们用一个“屏蔽 dirty 转发”的包装器来模拟：输入变了，但收集器内部没收到 dirty 通知。
    /// - 旧实现会在 `dirty=false` 时遇到 `input Updated` 直接返回 Pending，
    ///   引擎会把它当成 unexpected_pending，可能冻结旧输出，导致界面不更新。
    /// - 修复后：必须在同一轮进入重建逻辑，返回 Updated，输出随输入变化而更新。
    /// ////////////////////////////////////////////////////////////////////////////
    struct DirtyDroppedOrdMapCollectStream<I, V> {
        inner: OrdMapCollectStream<I, V, Engine>,
        location: &'static Location<'static>,
    }

    impl<I, V> AnchorInner<Engine> for DirtyDroppedOrdMapCollectStream<I, V>
    where
        V: Clone + 'static,
        I: 'static + Clone + Ord,
    {
        type Output = OrdMap<I, V>;

        fn dirty(&mut self, _edge: &Token) {
            // 故意不转发给 inner.dirty，模拟“dirty 通知丢失”。
        }

        fn poll_updated<G: UpdateContext<Engine = Engine>>(&mut self, ctx: &mut G) -> Poll {
            <OrdMapCollectStream<I, V, Engine> as AnchorInner<Engine>>::poll_updated(
                &mut self.inner,
                ctx,
            )
        }

        fn output<'slf, 'out, G: OutputContext<'out, Engine = Engine>>(
            &'slf self,
            ctx: &mut G,
        ) -> &'out Self::Output
        where
            'slf: 'out,
        {
            <OrdMapCollectStream<I, V, Engine> as AnchorInner<Engine>>::output(&self.inner, ctx)
        }

        fn debug_location(&self) -> Option<(&'static str, &'static Location<'static>)> {
            Some(("DirtyDroppedOrdMapCollectStream", self.location))
        }
    }

    fn make_stream_for_test<I: Clone + Ord + 'static, V: Clone + 'static, E: AnchorEngine>(
        input: crate::expert::Anchor<OrdMap<I, crate::expert::Anchor<V, E>>, E>,
    ) -> OrdMapCollectStream<I, V, E>
    where
        E::AnchorHandle: Ord,
    {
        OrdMapCollectStream {
            input,
            vals: None,
            last_input: None,
            token_to_keys: HashMap::default(),
            input_dirty: true,
            dirty_tokens: HashSet::default(),
            pending_keys: BTreeSet::new(),
            pending_new_keys: BTreeSet::new(),
            pending_updated_keys: BTreeSet::new(),
            pending_removed_keys: BTreeSet::new(),
            pending_changed: false,
            invalid_keys: BTreeSet::new(),
            location: Location::caller(),
        }
    }

    #[test]
    fn collect_stream_should_rebuild_on_input_updated_even_without_dirty_forwarding() {
        let mut engine = Engine::new();

        let a = Var::new(1usize);
        let b = Var::new(2usize);
        let c = Var::new(10usize);

        let dict_var = Var::new(dict!(1usize=>a.watch(), 2usize=>b.watch()));
        let input = dict_var.watch();

        // 先计算一次，确保有“历史输出”。
        let collected: Anchor<OrdMap<usize, usize>> =
            Engine::mount(DirtyDroppedOrdMapCollectStream {
                inner: make_stream_for_test(input),
                location: Location::caller(),
            });

        let sum: Anchor<usize> = collected.map(|m| m.values().sum());
        assert_eq!(engine.get(&sum), 3);

        // 更新输入字典（新增 key），但包装器不转发 dirty：
        // - 旧实现会走 `dirty=false + input Updated => Pending`，导致冻结旧输出（仍返回 3）。
        // - 新实现必须在同一轮重建并返回 Updated，得到正确的 13。
        dict_var.set(dict!(1usize=>a.watch(), 2usize=>b.watch(), 3usize=>c.watch()));
        assert_eq!(engine.get(&sum), 13);
    }

    #[test]
    fn collect_k_change() {
        let mut engine = Engine::new();
        let a = Var::new(1);
        let b = Var::new(2);
        let c = Var::new(5);
        let d = Var::new(10);
        let dict = dict!(1usize=>a.watch(),2usize=>b.watch(),3usize=>c.watch());
        let f = Var::new(dict.clone());

        // let nums: Anchor<OrdMap<_, _>> = f.watch().into();
        let nums = f.watch().then(|d| {
            let nums: Anchor<OrdMap<_, _>> = d.into_iter().collect();
            nums
        });

        let sum: Anchor<usize> = nums.map(|nums| nums.values().sum());
        assert_eq!(engine.get(&sum), 8);
        f.set(dict!(9usize=>a.watch(),2usize=>b.watch(),3usize=>c.watch()));
        assert_eq!(engine.get(&sum), 8);
        f.set(dict!(10usize=>d.watch(),2usize=>b.watch(),3usize=>c.watch()));
        assert_eq!(engine.get(&sum), 17);

        // ─────────────────────────────────────────────────────────────────────────────
        let f2 = Var::new(dict.clone());

        // let nums2: Anchor<OrdMap<_, _>> = f2.watch().into();
        let nums2 = f2.watch().then(|d| {
            let nums2: Anchor<OrdMap<_, _>> = d.clone().into();
            nums2
        });
        let sum: Anchor<usize> = nums2.map(|nums| nums.values().sum());
        assert_eq!(engine.get(&sum), 8);
        f2.set(dict!(9usize=>a.watch(),2usize=>b.watch(),3usize=>c.watch()));
        assert_eq!(engine.get(&sum), 8);
        f2.set(dict!(10usize=>d.watch(),2usize=>b.watch(),3usize=>c.watch()));
        assert_eq!(engine.get(&sum), 17);
        // ─────────────────────────────────────────────────────────────

        let f2 = Var::new(dict);

        let watch = f2.watch();
        let nums2: Anchor<OrdMap<_, _>> = watch.into();
        let sum: Anchor<usize> = nums2.map(|nums| nums.values().sum());
        assert_eq!(engine.get(&sum), 8);
        f2.set(dict!(9usize=>a.watch(),2usize=>b.watch(),3usize=>c.watch()));
        assert_eq!(engine.get(&sum), 8);
        f2.set(dict!(10usize=>d.watch(),2usize=>b.watch(),3usize=>c.watch()));
        assert_eq!(engine.get(&sum), 17);
    }

    #[test]
    fn collect() {
        let mut engine = Engine::new();
        let a = Var::new(1);
        let b = Var::new(2);
        let c = Var::new(5);
        let bcut = {
            let mut old_num_opt: Option<usize> = None;
            b.watch().cutoff(move |num| {
                if let Some(old_num) = old_num_opt {
                    if old_num == *num {
                        return false;
                    }
                }
                old_num_opt = Some(*num);
                true
            })
        };

        let _bw = bcut.map(|v| {
            println!("b change");
            *v
        });
        let f = dict!(1usize=>a.watch(),2usize=>b.watch(),3usize=>c.watch());
        let nums: Anchor<OrdMap<_, _>> = f.into_iter().collect();
        let sum: Anchor<usize> = nums.map(|nums| nums.values().sum());
        let ns: Anchor<usize> = nums.map(|nums: &OrdMap<_, _>| nums.len());

        assert_eq!(engine.get(&sum), 8);

        a.set(2);
        assert_eq!(engine.get(&sum), 9);

        c.set(1);
        assert_eq!(engine.get(&sum), 5);
        println!("ns {}", engine.get(&ns));
        b.set(9);
        println!("after b set: {}", engine.get(&sum)); // [2,1,9]
        assert_eq!(engine.get(&sum), 12);

        b.set(9);
        println!("after b set2: {}", engine.get(&sum));
        assert_eq!(engine.get(&sum), 12);
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
    struct DummyToken(u64);

    #[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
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

    impl AnchorEngine for DummyEngine {
        type AnchorHandle = DummyAnchorHandle;
        type DirtyHandle = DummyDirtyHandle;

        fn mount<I: crate::expert::AnchorInner<Self> + 'static>(
            _inner: I,
        ) -> crate::expert::Anchor<I::Output, Self> {
            unreachable!("该测试直接构造 OrdMapCollectStream，不需要 mount")
        }
    }

    struct DummyCtx {
        polls: HashMap<DummyToken, Poll>,
        vals: HashMap<DummyToken, Box<dyn Any>>,
        requests: Vec<DummyToken>,
        unrequests: Vec<DummyToken>,
    }

    impl DummyCtx {
        fn new() -> Self {
            Self {
                polls: HashMap::default(),
                vals: HashMap::default(),
                requests: Vec::new(),
                unrequests: Vec::new(),
            }
        }
    }

    impl UpdateContext for DummyCtx {
        type Engine = DummyEngine;

        fn get<'out, 'slf, O: 'static>(
            &'slf self,
            anchor: &crate::expert::Anchor<O, Self::Engine>,
        ) -> &'out O
        where
            'slf: 'out,
        {
            let token = anchor.token();
            let val = self.vals.get(&token).expect("缺少测试值");
            val.as_ref()
                .downcast_ref::<O>()
                .expect("DummyCtx get downcast 失败")
        }

        fn request<O: 'static>(
            &mut self,
            anchor: &crate::expert::Anchor<O, Self::Engine>,
            _necessary: bool,
        ) -> Poll {
            let token = anchor.token();
            self.requests.push(token);
            match self.polls.get(&token) {
                Some(Poll::Updated) => Poll::Updated,
                Some(Poll::Unchanged) => Poll::Unchanged,
                Some(Poll::Pending) => Poll::Pending,
                Some(Poll::PendingInvalidToken) => Poll::PendingInvalidToken,
                None => Poll::Unchanged,
            }
        }

        fn unrequest<O: 'static>(&mut self, anchor: &crate::expert::Anchor<O, Self::Engine>) {
            self.unrequests.push(anchor.token());
        }

        fn dirty_handle(&mut self) -> <Self::Engine as AnchorEngine>::DirtyHandle {
            DummyDirtyHandle
        }
    }

    fn dummy_input()
    -> crate::expert::Anchor<OrdMap<usize, crate::expert::Anchor<u32, DummyEngine>>, DummyEngine>
    {
        crate::expert::Anchor::new_from_expert(DummyAnchorHandle {
            token: DummyToken(100),
        })
    }

    fn dummy_val(id: u64) -> crate::expert::Anchor<u32, DummyEngine> {
        crate::expert::Anchor::new_from_expert(DummyAnchorHandle {
            token: DummyToken(id),
        })
    }

    #[test]
    fn collect_stream_should_drop_invalid_token_instead_of_pending_forever() {
        ////////////////////////////////////////////////////////////////////////////////
        // 该测试验证一个关键契约：
        // - 当某个子 Anchor request 返回 `PendingInvalidToken` 时，OrdMapCollectStream 不能返回 Pending；
        // - 否则会导致每轮 stabilize 都重复 request 死 token，刷屏并且图永远不收敛；
        // - 正确行为是：把该 key 当作“已移除”，从输出中剔除，并缓存 key 以避免重复 request。
        ////////////////////////////////////////////////////////////////////////////////
        let input = dummy_input();
        let a = dummy_val(1);
        let b = dummy_val(2);

        let pool = crate::im_rc::ordmap::OrdMapPool::new(2);
        let mut dict_in: OrdMap<usize, crate::expert::Anchor<u32, DummyEngine>> =
            OrdMap::with_pool(&pool);
        dict_in.insert(1usize, a.clone());
        dict_in.insert(2usize, b.clone());

        let mut inner = make_stream_for_test(input.clone());

        let mut ctx = DummyCtx::new();
        ctx.polls.insert(DummyToken(100), Poll::Unchanged);
        ctx.polls.insert(DummyToken(1), Poll::Unchanged);
        ctx.polls.insert(DummyToken(2), Poll::PendingInvalidToken);

        ctx.vals.insert(DummyToken(100), Box::new(dict_in));
        ctx.vals.insert(DummyToken(1), Box::new(5u32));

        assert_eq!(
            AnchorInner::poll_updated(&mut inner, &mut ctx),
            Poll::Updated
        );
        let out = inner.vals.clone().expect("必须生成输出");

        let pool = crate::im_rc::ordmap::OrdMapPool::new(1);
        let mut expected: OrdMap<usize, u32> = OrdMap::with_pool(&pool);
        expected.insert(1usize, 5u32);
        assert_eq!(out, expected);

        // 再次触发重建：不应再次 request 已确认失效的 token(2)，且无变化应返回 Unchanged。
        ctx.requests.clear();
        AnchorInner::dirty(&mut inner, &DummyToken(100));
        assert_eq!(
            AnchorInner::poll_updated(&mut inner, &mut ctx),
            Poll::Unchanged
        );
        assert!(
            !ctx.requests.contains(&DummyToken(2)),
            "不应重复 request 死 token，避免 invalid_token 日志刷屏"
        );
    }

    #[test]
    fn ord_map_diff_incremental_update_unrequests_removed_and_replaced_keys() {
        let input = dummy_input();
        let a1 = dummy_val(1);
        let a2 = dummy_val(2);
        let a3 = dummy_val(3);
        let a4 = dummy_val(4);

        let mut dict1 = OrdMap::new();
        dict1.insert(1usize, a1.clone());
        dict1.insert(2usize, a2.clone());

        let mut inner = make_stream_for_test(input.clone());
        let mut ctx = DummyCtx::new();
        ctx.polls.insert(DummyToken(100), Poll::Updated);
        ctx.vals.insert(DummyToken(100), Box::new(dict1));
        ctx.polls.insert(DummyToken(1), Poll::Unchanged);
        ctx.vals.insert(DummyToken(1), Box::new(10u32));
        ctx.polls.insert(DummyToken(2), Poll::Unchanged);
        ctx.vals.insert(DummyToken(2), Box::new(20u32));

        assert_eq!(
            AnchorInner::poll_updated(&mut inner, &mut ctx),
            Poll::Updated
        );
        assert_eq!(inner.vals.as_ref().unwrap().get(&1), Some(&10));
        assert_eq!(inner.vals.as_ref().unwrap().get(&2), Some(&20));

        // 仅 a1 变脏但返回 Unchanged -> 只 request input + a1，且结果返回 Poll::Unchanged
        ctx.requests.clear();
        ctx.polls.insert(DummyToken(100), Poll::Unchanged);
        ctx.polls.insert(DummyToken(1), Poll::Unchanged);
        AnchorInner::dirty(&mut inner, &DummyToken(1));
        assert_eq!(
            AnchorInner::poll_updated(&mut inner, &mut ctx),
            Poll::Unchanged
        );
        assert_eq!(ctx.requests, vec![DummyToken(100), DummyToken(1)]);

        // diff: 保留 key=1（不请求），替换 key=2（a2 -> a4），移除 key=2 旧锚（必须 unrequest），新增 key=3
        let mut dict2 = OrdMap::new();
        dict2.insert(1usize, a1);
        dict2.insert(2usize, a4);
        dict2.insert(3usize, a3);

        ctx.requests.clear();
        ctx.unrequests.clear();
        ctx.polls.insert(DummyToken(100), Poll::Updated);
        ctx.vals.insert(DummyToken(100), Box::new(dict2.clone()));
        ctx.polls.insert(DummyToken(4), Poll::Unchanged);
        ctx.vals.insert(DummyToken(4), Box::new(40u32));
        ctx.polls.insert(DummyToken(3), Poll::Unchanged);
        ctx.vals.insert(DummyToken(3), Box::new(30u32));

        assert_eq!(
            AnchorInner::poll_updated(&mut inner, &mut ctx),
            Poll::Updated
        );
        assert_eq!(ctx.unrequests, vec![DummyToken(2)]);
        assert!(
            !ctx.requests.contains(&DummyToken(1)),
            "未变化的 key=1 不应重新 request"
        );
        assert!(ctx.requests.contains(&DummyToken(4)));
        assert!(ctx.requests.contains(&DummyToken(3)));
        assert_eq!(inner.vals.as_ref().unwrap().get(&1), Some(&10));
        assert_eq!(inner.vals.as_ref().unwrap().get(&2), Some(&40));
        assert_eq!(inner.vals.as_ref().unwrap().get(&3), Some(&30));

        // 移除 key=3 -> 必须 unrequest a3 且不重请求 key=1/2
        let mut dict3 = dict2;
        dict3.remove(&3);
        ctx.requests.clear();
        ctx.unrequests.clear();
        ctx.polls.insert(DummyToken(100), Poll::Updated);
        ctx.vals.insert(DummyToken(100), Box::new(dict3));

        assert_eq!(
            AnchorInner::poll_updated(&mut inner, &mut ctx),
            Poll::Updated
        );
        assert_eq!(ctx.requests, vec![DummyToken(100)]);
        assert_eq!(ctx.unrequests, vec![DummyToken(3)]);
        assert_eq!(inner.vals.as_ref().unwrap().get(&3), None);
        assert_eq!(inner.vals.as_ref().unwrap().len(), 2);
    }

    #[test]
    fn ord_map_diff_cross_pending_preserves_removals_and_updates() {
        let input = dummy_input();
        let a1 = dummy_val(1);
        let a2 = dummy_val(2);
        let a3 = dummy_val(3);

        let mut dict1 = OrdMap::new();
        dict1.insert(1usize, a1.clone());
        dict1.insert(2usize, a2);

        let mut inner = make_stream_for_test(input.clone());
        let mut ctx = DummyCtx::new();
        ctx.polls.insert(DummyToken(100), Poll::Updated);
        ctx.vals.insert(DummyToken(100), Box::new(dict1));
        ctx.polls.insert(DummyToken(1), Poll::Unchanged);
        ctx.vals.insert(DummyToken(1), Box::new(10u32));
        ctx.polls.insert(DummyToken(2), Poll::Unchanged);
        ctx.vals.insert(DummyToken(2), Box::new(20u32));

        assert_eq!(
            AnchorInner::poll_updated(&mut inner, &mut ctx),
            Poll::Updated
        );

        // 同时发生：移除 key=2 + a1 更新 + 新增 key=3（首轮 Pending）
        let mut dict2 = OrdMap::new();
        dict2.insert(1usize, a1);
        dict2.insert(3usize, a3);

        ctx.unrequests.clear();
        ctx.polls.insert(DummyToken(100), Poll::Updated);
        ctx.vals.insert(DummyToken(100), Box::new(dict2));
        ctx.polls.insert(DummyToken(1), Poll::Updated);
        ctx.vals.insert(DummyToken(1), Box::new(111u32));
        ctx.polls.insert(DummyToken(3), Poll::Pending);
        AnchorInner::dirty(&mut inner, &DummyToken(1));

        assert_eq!(
            AnchorInner::poll_updated(&mut inner, &mut ctx),
            Poll::Pending
        );
        assert_eq!(ctx.unrequests, vec![DummyToken(2)]);
        // Pending 期间未提交 vals
        assert_eq!(inner.vals.as_ref().unwrap().get(&1), Some(&10));
        assert_eq!(inner.vals.as_ref().unwrap().get(&2), Some(&20));

        // 次轮：模拟 read_gen 已推进导致 a1 不再重问，a3 收敛为 Updated
        ctx.requests.clear();
        ctx.polls.insert(DummyToken(100), Poll::Unchanged);
        ctx.polls.insert(DummyToken(1), Poll::Unchanged);
        ctx.polls.insert(DummyToken(3), Poll::Updated);
        ctx.vals.insert(DummyToken(3), Box::new(333u32));

        assert_eq!(
            AnchorInner::poll_updated(&mut inner, &mut ctx),
            Poll::Updated
        );
        assert_eq!(ctx.requests, vec![DummyToken(100), DummyToken(3)]);
        assert_eq!(inner.vals.as_ref().unwrap().get(&1), Some(&111));
        assert_eq!(inner.vals.as_ref().unwrap().get(&2), None);
        assert_eq!(inner.vals.as_ref().unwrap().get(&3), Some(&333));
    }

    #[test]
    fn ord_map_add_update_remove_pending_then_revert_and_modify_other_key() {
        let input = dummy_input();
        let a1 = dummy_val(1);
        let a2 = dummy_val(2);
        let a2_new = dummy_val(20);
        let a3 = dummy_val(3);
        let a4 = dummy_val(4);
        let a1_mod = dummy_val(10);

        let mut dict1 = OrdMap::new();
        dict1.insert(1usize, a1.clone());
        dict1.insert(2usize, a2.clone());
        dict1.insert(3usize, a3);

        let mut inner = make_stream_for_test(input.clone());
        let mut ctx = DummyCtx::new();
        ctx.polls.insert(DummyToken(100), Poll::Updated);
        ctx.vals.insert(DummyToken(100), Box::new(dict1));
        ctx.polls.insert(DummyToken(1), Poll::Unchanged);
        ctx.vals.insert(DummyToken(1), Box::new(10u32));
        ctx.polls.insert(DummyToken(2), Poll::Unchanged);
        ctx.vals.insert(DummyToken(2), Box::new(20u32));
        ctx.polls.insert(DummyToken(3), Poll::Unchanged);
        ctx.vals.insert(DummyToken(3), Box::new(30u32));

        assert_eq!(
            AnchorInner::poll_updated(&mut inner, &mut ctx),
            Poll::Updated
        );

        // Poll 1: Add(4, Pending) + Update(2 -> a2_new=200) + Remove(3)
        let mut dict2 = OrdMap::new();
        dict2.insert(1usize, a1);
        dict2.insert(2usize, a2_new);
        dict2.insert(4usize, a4.clone());

        ctx.unrequests.clear();
        ctx.polls.insert(DummyToken(100), Poll::Updated);
        ctx.vals.insert(DummyToken(100), Box::new(dict2));
        ctx.polls.insert(DummyToken(20), Poll::Updated);
        ctx.vals.insert(DummyToken(20), Box::new(200u32));
        ctx.polls.insert(DummyToken(4), Poll::Pending);
        AnchorInner::dirty(&mut inner, &DummyToken(100));
        assert_eq!(
            AnchorInner::poll_updated(&mut inner, &mut ctx),
            Poll::Pending
        );
        assert!(ctx.unrequests.contains(&DummyToken(2)));
        assert!(ctx.unrequests.contains(&DummyToken(3)));

        // Poll 2: revert key 2 back to a2 (Unchanged=20), modify key 1 -> a1_mod (111), and key 4 Ready (400)
        let mut dict3 = OrdMap::new();
        dict3.insert(1usize, a1_mod);
        dict3.insert(2usize, a2);
        dict3.insert(4usize, a4);

        ctx.unrequests.clear();
        ctx.polls.insert(DummyToken(100), Poll::Updated);
        ctx.vals.insert(DummyToken(100), Box::new(dict3));
        ctx.polls.insert(DummyToken(10), Poll::Updated);
        ctx.vals.insert(DummyToken(10), Box::new(111u32));
        ctx.polls.insert(DummyToken(2), Poll::Unchanged);
        ctx.polls.insert(DummyToken(4), Poll::Updated);
        ctx.vals.insert(DummyToken(4), Box::new(400u32));
        AnchorInner::dirty(&mut inner, &DummyToken(100));

        assert_eq!(
            AnchorInner::poll_updated(&mut inner, &mut ctx),
            Poll::Updated
        );
        assert!(ctx.unrequests.contains(&DummyToken(1)));
        assert!(ctx.unrequests.contains(&DummyToken(20)));
        assert_eq!(inner.vals.as_ref().unwrap().get(&1), Some(&111));
        assert_eq!(inner.vals.as_ref().unwrap().get(&2), Some(&20));
        assert_eq!(inner.vals.as_ref().unwrap().get(&3), None);
        assert_eq!(inner.vals.as_ref().unwrap().get(&4), Some(&400));
    }

    #[test]
    fn ord_map_shared_token_remove_replace_and_pending_invalid_token_then_input_updated() {
        let input = dummy_input();
        let shared = dummy_val(1);
        let other = dummy_val(2);

        let mut dict1 = OrdMap::new();
        dict1.insert(1usize, shared.clone());
        dict1.insert(2usize, shared.clone());

        let mut inner = make_stream_for_test(input.clone());
        let mut ctx = DummyCtx::new();
        ctx.polls.insert(DummyToken(100), Poll::Updated);
        ctx.vals.insert(DummyToken(100), Box::new(dict1));
        ctx.polls.insert(DummyToken(1), Poll::Unchanged);
        ctx.vals.insert(DummyToken(1), Box::new(10u32));
        assert_eq!(
            AnchorInner::poll_updated(&mut inner, &mut ctx),
            Poll::Updated
        );

        // Remove key 1 while key 2 survives with shared token: must NOT unrequest shared
        let mut dict2 = OrdMap::new();
        dict2.insert(2usize, shared.clone());
        ctx.unrequests.clear();
        ctx.polls.insert(DummyToken(100), Poll::Updated);
        ctx.vals.insert(DummyToken(100), Box::new(dict2));
        AnchorInner::dirty(&mut inner, &DummyToken(100));
        assert_eq!(
            AnchorInner::poll_updated(&mut inner, &mut ctx),
            Poll::Updated
        );
        assert!(
            !ctx.unrequests.contains(&DummyToken(1)),
            "shared token surviving on key 2 must not be unrequested"
        );

        // Replace key 2 with `other`: NOW shared token has 0 users and must be unrequested
        let mut dict3 = OrdMap::new();
        dict3.insert(2usize, other.clone());
        ctx.unrequests.clear();
        ctx.polls.insert(DummyToken(100), Poll::Updated);
        ctx.vals.insert(DummyToken(100), Box::new(dict3));
        ctx.polls.insert(DummyToken(2), Poll::Unchanged);
        ctx.vals.insert(DummyToken(2), Box::new(20u32));
        AnchorInner::dirty(&mut inner, &DummyToken(100));
        assert_eq!(
            AnchorInner::poll_updated(&mut inner, &mut ctx),
            Poll::Updated
        );
        assert!(ctx.unrequests.contains(&DummyToken(1)));

        // PendingInvalidToken on child (key 2) followed by input Poll::Updated (adding key 3 and replacing key 2)
        ctx.unrequests.clear();
        ctx.polls.insert(DummyToken(100), Poll::Unchanged);
        ctx.polls.insert(DummyToken(2), Poll::PendingInvalidToken);
        AnchorInner::dirty(&mut inner, &DummyToken(2));
        assert_eq!(
            AnchorInner::poll_updated(&mut inner, &mut ctx),
            Poll::Updated
        );
        assert!(ctx.unrequests.contains(&DummyToken(2)));
        assert_eq!(inner.vals.as_ref().unwrap().get(&2), None);

        // Input Updated: replaces key 2 with valid anchor `shared` (new val=55) + adds key 3
        let a3 = dummy_val(3);
        let mut dict4 = OrdMap::new();
        dict4.insert(2usize, shared);
        dict4.insert(3usize, a3);
        ctx.polls.insert(DummyToken(100), Poll::Updated);
        ctx.vals.insert(DummyToken(100), Box::new(dict4));
        ctx.polls.insert(DummyToken(1), Poll::Updated);
        ctx.vals.insert(DummyToken(1), Box::new(55u32));
        ctx.polls.insert(DummyToken(3), Poll::Updated);
        ctx.vals.insert(DummyToken(3), Box::new(33u32));
        AnchorInner::dirty(&mut inner, &DummyToken(100));
        assert_eq!(
            AnchorInner::poll_updated(&mut inner, &mut ctx),
            Poll::Updated
        );
        assert_eq!(inner.vals.as_ref().unwrap().get(&2), Some(&55));
        assert_eq!(inner.vals.as_ref().unwrap().get(&3), Some(&33));
    }
}
