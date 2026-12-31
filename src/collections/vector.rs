use crate::im_rc::Vector;
use crate::im_rc::vector;

use crate::expert::{
    Anchor, AnchorHandle, AnchorInner, Engine, OutputContext, Poll, UpdateContext,
};
use emg_hasher::std::{HashMap, HashSet};
use smallvec::SmallVec;
use std::panic::Location;

use super::ord_map_methods::Dict;

impl<T, E> Anchor<Vector<T>, E>
where
    T: Clone + PartialEq + 'static,
    E: Engine,
{
    /// 订阅 `Vector<T>` 的单个下标 `index`，带 `PartialEq` 截断：
    /// 仅当该位置的值（含越界存在性）发生真实变化时才向下游传播 `Poll::Updated`。
    #[track_caller]
    pub fn select_index(&self, index: usize) -> Anchor<Option<T>, E> {
        let mut initialized = false;
        self.map_mut(None, move |out: &mut Option<T>, vec: &Vector<T>| {
            let next = vec.get(index);
            if !initialized {
                initialized = true;
                *out = next.cloned();
                return true;
            }
            if out.as_ref() == next {
                false
            } else {
                *out = next.cloned();
                true
            }
        })
    }

    /// 订阅 `Vector<T>` 的区间切片 `range`，带 `PartialEq` 截断：
    /// 超出长度的边界会自动钳位，仅当切片内容真实变化时才向下游传播 `Poll::Updated`。
    #[track_caller]
    pub fn select_slice(&self, range: std::ops::Range<usize>) -> Anchor<Vector<T>, E> {
        let mut initialized = false;
        self.map_mut(Vector::new(), move |out: &mut Vector<T>, vec: &Vector<T>| {
            let len = vec.len();
            let start = range.start.min(len);
            let end = range.end.min(len);
            let next_len = end.saturating_sub(start);
            if !initialized {
                initialized = true;
                let mut next = Vector::new();
                for item in vec.iter().skip(start).take(next_len) {
                    next.push_back(item.clone());
                }
                *out = next;
                return true;
            }
            if out.len() == next_len
                && out
                    .iter()
                    .zip(vec.iter().skip(start).take(next_len))
                    .all(|(a, b)| a == b)
            {
                return false;
            }
            let mut next = Vector::new();
            for item in vec.iter().skip(start).take(next_len) {
                next.push_back(item.clone());
            }
            *out = next;
            true
        })
    }
}

type AnchorToken<E> = <<E as Engine>::AnchorHandle as AnchorHandle>::Token;

impl<I, V, E> From<Anchor<Dict<I, Anchor<V, E>>, E>> for Anchor<Vector<V>, E>
where
    <E as Engine>::AnchorHandle: PartialOrd + Ord,
    V: std::clone::Clone + 'static,
    I: 'static + Clone + std::cmp::Ord,
    E: Engine,
{
    #[track_caller]
    fn from(value: Anchor<Dict<I, Anchor<V, E>>, E>) -> Self {
        DictValuesCollectStream::new_to_anchor(value)
    }
}

impl<V, E> From<&Anchor<Vector<Anchor<V, E>>, E>> for Anchor<Vector<V>, E>
where
    <E as Engine>::AnchorHandle: PartialOrd + Ord,
    V: std::clone::Clone + 'static,
    E: Engine,
{
    #[track_caller]
    fn from(value: &Anchor<Vector<Anchor<V, E>>, E>) -> Self {
        VectorCollectStream::new_to_anchor(value.clone())
    }
}

impl<V, E> From<Anchor<Vector<Anchor<V, E>>, E>> for Anchor<Vector<V>, E>
where
    <E as Engine>::AnchorHandle: PartialOrd + Ord,
    V: std::clone::Clone + 'static,
    E: Engine,
{
    #[track_caller]
    fn from(value: Anchor<Vector<Anchor<V, E>>, E>) -> Self {
        VectorCollectStream::new_to_anchor(value)
    }
}

impl<V, E> From<Vector<Anchor<V, E>>> for Anchor<Vector<V>, E>
where
    <E as Engine>::AnchorHandle: PartialOrd + Ord,
    V: std::clone::Clone + 'static,
    E: Engine,
{
    #[track_caller]
    fn from(value: Vector<Anchor<V, E>>) -> Self {
        VectorCollect::new_to_anchor(value)
    }
}

impl<I: 'static + Clone, E: Engine> std::iter::FromIterator<Anchor<I, E>> for Anchor<Vector<I>, E> {
    #[track_caller]
    fn from_iter<T>(iter: T) -> Self
    where
        T: IntoIterator<Item = Anchor<I, E>>,
    {
        VectorCollect::new_to_anchor(iter.into_iter().collect())
    }
}

impl<'a, I: 'static + Clone, E: Engine> std::iter::FromIterator<&'a Anchor<I, E>>
    for Anchor<Vector<I>, E>
{
    #[track_caller]
    fn from_iter<T>(iter: T) -> Self
    where
        T: IntoIterator<Item = &'a Anchor<I, E>>,
    {
        VectorCollect::new_to_anchor(iter.into_iter().cloned().collect())
    }
}

pub struct VectorCollect<T, E: Engine> {
    anchors: Vector<Anchor<T, E>>,
    vals: Option<Vector<T>>,
    location: &'static Location<'static>,
    dirty_tokens: HashSet<AnchorToken<E>>,
    token_to_indices: HashMap<AnchorToken<E>, SmallVec<[usize; 1]>>,
    pending_indices: HashSet<usize>,
    pending_updated_indices: HashSet<usize>,
    request_indices_buf: Vec<usize>,
    vals_pool: vector::RRBPool<T>,
}

impl<T: 'static + Clone, E: Engine> VectorCollect<T, E> {
    #[track_caller]
    pub fn new_to_anchor(anchors: Vector<Anchor<T, E>>) -> Anchor<Vector<T>, E> {
        let vals_pool = vector::RRBPool::<T>::new(anchors.len());
        Self::new_to_anchor_with_vals_pool(anchors, vals_pool)
    }

    /// 创建一个 `VectorCollect`，并显式指定用于 `vals` 的 RRBPool。
    #[track_caller]
    pub fn new_to_anchor_with_vals_pool(
        anchors: Vector<Anchor<T, E>>,
        vals_pool: vector::RRBPool<T>,
    ) -> Anchor<Vector<T>, E> {
        let mut token_to_indices: HashMap<AnchorToken<E>, SmallVec<[usize; 1]>> =
            HashMap::default();
        for (idx, anchor) in anchors.iter().enumerate() {
            token_to_indices
                .entry(anchor.token())
                .or_default()
                .push(idx);
        }
        E::mount(Self {
            anchors,
            vals: None,
            location: Location::caller(),
            dirty_tokens: HashSet::default(),
            token_to_indices,
            pending_indices: HashSet::default(),
            pending_updated_indices: HashSet::default(),
            request_indices_buf: Vec::new(),
            vals_pool,
        })
    }

    fn rebuild_token_to_indices(&mut self) {
        self.token_to_indices.clear();
        for (idx, anchor) in self.anchors.iter().enumerate() {
            self.token_to_indices
                .entry(anchor.token())
                .or_default()
                .push(idx);
        }
    }

    fn remove_invalid_indices<G: UpdateContext<Engine = E>>(
        &mut self,
        ctx: &mut G,
        invalid_indices: &[usize],
    ) {
        let mut invalid_set: HashSet<usize> = HashSet::default();
        let mut removed_anchors: Vec<Anchor<T, E>> = Vec::with_capacity(invalid_indices.len());
        for &idx in invalid_indices {
            invalid_set.insert(idx);
        }
        let valid_len = self.anchors.len().saturating_sub(invalid_set.len());
        let pool = vector::RRBPool::<Anchor<T, E>>::new(valid_len);
        let mut next_anchors = Vector::with_pool(&pool);
        for (idx, anchor) in self.anchors.iter().enumerate() {
            if invalid_set.contains(&idx) {
                removed_anchors.push(anchor.clone());
            } else {
                next_anchors.push_back(anchor.clone());
            }
        }
        self.anchors = next_anchors;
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

impl<T: 'static + Clone, E: Engine> AnchorInner<E> for VectorCollect<T, E> {
    type Output = Vector<T>;
    fn dirty(&mut self, child: &<E::AnchorHandle as AnchorHandle>::Token) {
        self.dirty_tokens.insert(*child);
    }

    fn poll_updated<G: UpdateContext<Engine = E>>(&mut self, ctx: &mut G) -> Poll {
        if self.vals.is_none() {
            self.dirty_tokens.clear();
            self.pending_indices.clear();
            self.pending_updated_indices.clear();

            let mut invalid_indices: Vec<usize> = Vec::new();
            let mut pending = false;
            for (idx, anchor) in self.anchors.iter().enumerate() {
                let poll = ctx.request(anchor, true);
                match poll {
                    Poll::Pending => {
                        pending = true;
                    }
                    Poll::PendingInvalidToken => {
                        invalid_indices.push(idx);
                    }
                    Poll::Updated | Poll::Unchanged => {}
                }
            }

            if !invalid_indices.is_empty() {
                self.remove_invalid_indices(ctx, &invalid_indices);
            }
            if pending {
                return Poll::Pending;
            }

            let pool = self.vals_pool.clone();
            let mut vals = Vector::with_pool(&pool);
            self.anchors
                .iter()
                .map(|anchor| ctx.get(anchor).clone())
                .collect_into(&mut vals);
            self.vals = Some(vals);
            return Poll::Updated;
        }

        if self.dirty_tokens.is_empty()
            && self.pending_indices.is_empty()
            && self.pending_updated_indices.is_empty()
        {
            return Poll::Unchanged;
        }

        let len = self.anchors.len();
        self.request_indices_buf.clear();
        for token in self.dirty_tokens.drain() {
            if let Some(indices) = self.token_to_indices.get(&token) {
                for &idx in indices {
                    if idx < len {
                        self.request_indices_buf.push(idx);
                    }
                }
            }
        }
        for idx in self.pending_indices.drain() {
            if idx < len {
                self.request_indices_buf.push(idx);
            }
        }
        self.request_indices_buf.sort_unstable();
        self.request_indices_buf.dedup();

        if self.request_indices_buf.is_empty() && self.pending_updated_indices.is_empty() {
            return Poll::Unchanged;
        }

        let mut invalid_indices: Vec<usize> = Vec::new();
        for i in 0..self.request_indices_buf.len() {
            let idx = self.request_indices_buf[i];
            let poll = ctx.request(&self.anchors[idx], true);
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
            self.remove_invalid_indices(ctx, &invalid_indices);
            self.pending_updated_indices.clear();
            if has_pending {
                self.pending_indices.clear();
                self.vals = None;
                return Poll::Pending;
            }
            let pool = self.vals_pool.clone();
            let mut vals = Vector::with_pool(&pool);
            self.anchors
                .iter()
                .map(|anchor| ctx.get(anchor).clone())
                .collect_into(&mut vals);
            self.vals = Some(vals);
            return Poll::Updated;
        }

        if !self.pending_indices.is_empty() {
            return Poll::Pending;
        }

        if self.pending_updated_indices.is_empty() {
            return Poll::Unchanged;
        }

        let old_vals = self.vals.as_mut().expect("vals 已判定非 None");
        for idx in self.pending_updated_indices.drain() {
            old_vals.set(idx, ctx.get(&self.anchors[idx]).clone());
        }
        Poll::Updated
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
        Some(("VectorCollect", self.location))
    }
}

struct VectorStreamCore<V, E: Engine> {
    active_anchors: Vec<Anchor<V, E>>,
    committed_anchors: Vec<Anchor<V, E>>,
    token_to_indices: HashMap<AnchorToken<E>, SmallVec<[usize; 1]>>,
    dirty_tokens: HashSet<AnchorToken<E>>,
    pending_indices: HashSet<usize>,
    pending_updated_indices: HashSet<usize>,
    invalid_tokens: HashSet<AnchorToken<E>>,
    force_restructure: bool,
    vals: Option<Vector<V>>,
    request_indices_buf: Vec<usize>,
    vals_pool: vector::RRBPool<V>,
}

impl<V: 'static + Clone, E: Engine> VectorStreamCore<V, E> {
    fn new(vals_pool: vector::RRBPool<V>) -> Self {
        Self {
            active_anchors: Vec::new(),
            committed_anchors: Vec::new(),
            token_to_indices: HashMap::default(),
            dirty_tokens: HashSet::default(),
            pending_indices: HashSet::default(),
            pending_updated_indices: HashSet::default(),
            invalid_tokens: HashSet::default(),
            force_restructure: false,
            vals: None,
            request_indices_buf: Vec::new(),
            vals_pool,
        }
    }

    fn rebuild_token_to_indices(&mut self) {
        self.token_to_indices.clear();
        for (idx, anchor) in self.active_anchors.iter().enumerate() {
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
            let anchor = self.active_anchors.remove(idx);
            self.invalid_tokens.insert(anchor.token());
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

    fn anchors_tokens_eq(a: &[Anchor<V, E>], b: &[Anchor<V, E>]) -> bool {
        a.len() == b.len() && a.iter().zip(b.iter()).all(|(x, y)| x.token() == y.token())
    }

    fn poll_fast_path<G: UpdateContext<Engine = E>>(
        &mut self,
        ctx: &mut G,
        input_dirty: &mut bool,
    ) -> Poll {
        if self.dirty_tokens.is_empty()
            && self.pending_indices.is_empty()
            && self.pending_updated_indices.is_empty()
        {
            return Poll::Unchanged;
        }

        let len = self.active_anchors.len();
        self.collect_dirty_and_pending_indices(len);
        self.request_indices_buf.sort_unstable();
        self.request_indices_buf.dedup();

        if self.request_indices_buf.is_empty() && self.pending_updated_indices.is_empty() {
            return Poll::Unchanged;
        }

        let mut invalid_indices: Vec<usize> = Vec::new();
        for i in 0..self.request_indices_buf.len() {
            let idx = self.request_indices_buf[i];
            let poll = ctx.request(&self.active_anchors[idx], true);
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
                self.pending_indices.clear();
                self.force_restructure = true;
                *input_dirty = true;
                return Poll::Pending;
            }
            let pool = self.vals_pool.clone();
            let mut vals = Vector::with_pool(&pool);
            for anchor in self.active_anchors.iter() {
                vals.push_back(ctx.get(anchor).clone());
            }
            self.vals = Some(vals);
            self.committed_anchors.clone_from(&self.active_anchors);
            return Poll::Updated;
        }

        if !self.pending_indices.is_empty() {
            return Poll::Pending;
        }

        if self.pending_updated_indices.is_empty() {
            return Poll::Unchanged;
        }

        let old_vals = self.vals.as_mut().expect("vals 已判定非 None");
        if old_vals.len() != self.active_anchors.len() {
            let pool = self.vals_pool.clone();
            let mut vals = Vector::with_pool(&pool);
            for anchor in self.active_anchors.iter() {
                vals.push_back(ctx.get(anchor).clone());
            }
            *old_vals = vals;
            self.pending_updated_indices.clear();
        } else {
            for idx in self.pending_updated_indices.drain() {
                old_vals.set(idx, ctx.get(&self.active_anchors[idx]).clone());
            }
        }
        Poll::Updated
    }

    fn poll_reconciled<G: UpdateContext<Engine = E>>(
        &mut self,
        ctx: &mut G,
        next_anchors: Vec<Anchor<V, E>>,
        input_dirty: &mut bool,
    ) -> Poll {
        let mut next_tokens: HashSet<AnchorToken<E>> = HashSet::default();
        for anchor in next_anchors.iter() {
            next_tokens.insert(anchor.token());
        }
        let mut unrequested_tokens: HashSet<AnchorToken<E>> = HashSet::default();
        for old_anchor in self.active_anchors.iter() {
            let tok = old_anchor.token();
            if !next_tokens.contains(&tok) && unrequested_tokens.insert(tok) {
                ctx.unrequest(old_anchor);
            }
        }

        enum OrderDelta {
            Unchanged,
            TailAppend { start: usize },
            TailRemove,
            Restructure,
        }

        let order_changed = !Self::anchors_tokens_eq(&next_anchors, &self.active_anchors);
        if order_changed {
            self.active_anchors = next_anchors;
            self.rebuild_token_to_indices();
        }

        let mut delta = if self.vals.is_none() || self.force_restructure {
            OrderDelta::Restructure
        } else if Self::anchors_tokens_eq(&self.active_anchors, &self.committed_anchors) {
            OrderDelta::Unchanged
        } else {
            let old_len = self.committed_anchors.len();
            let new_len = self.active_anchors.len();
            let shared = old_len.min(new_len);
            let prefix_same = Self::anchors_tokens_eq(
                &self.committed_anchors[..shared],
                &self.active_anchors[..shared],
            );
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
                    let new_len = self.active_anchors.len();
                    self.pending_indices.retain(|&idx| idx < new_len);
                    self.pending_updated_indices.retain(|&idx| idx < new_len);
                }
            }
        }

        let mut invalid_indices: Vec<usize> = Vec::new();
        let len = self.active_anchors.len();

        match delta {
            OrderDelta::Restructure => {
                self.dirty_tokens.clear();
                self.pending_indices.clear();
                for (idx, anchor) in self.active_anchors.iter().enumerate() {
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
                    let poll = ctx.request(&self.active_anchors[idx], true);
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
            self.remove_invalid_indices(ctx, invalid_indices);
            self.pending_updated_indices.clear();
            delta = OrderDelta::Restructure;
            if !self.pending_indices.is_empty() {
                self.pending_indices.clear();
                self.force_restructure = true;
                *input_dirty = true;
                return Poll::Pending;
            }
        }

        if !self.pending_indices.is_empty() {
            if matches!(delta, OrderDelta::Restructure) || !unrequested_tokens.is_empty() {
                self.force_restructure = true;
            }
            *input_dirty = true;
            return Poll::Pending;
        }

        let mut changed = false;
        if self.vals.is_none() || matches!(delta, OrderDelta::Restructure) {
            let pool = self.vals_pool.clone();
            let mut vals = Vector::with_pool(&pool);
            for anchor in self.active_anchors.iter() {
                vals.push_back(ctx.get(anchor).clone());
            }
            self.vals = Some(vals);
            self.committed_anchors.clone_from(&self.active_anchors);
            self.pending_updated_indices.clear();
            self.force_restructure = false;
            changed = true;
        } else {
            let need_commit = !matches!(delta, OrderDelta::Unchanged);
            match delta {
                OrderDelta::Unchanged => {
                    let old_vals = self.vals.as_mut().expect("vals 已判定非 None");
                    if old_vals.len() != self.active_anchors.len() {
                        let pool = self.vals_pool.clone();
                        let mut vals = Vector::with_pool(&pool);
                        for anchor in self.active_anchors.iter() {
                            vals.push_back(ctx.get(anchor).clone());
                        }
                        *old_vals = vals;
                        self.pending_updated_indices.clear();
                        changed = true;
                    } else {
                        for idx in self.pending_updated_indices.drain() {
                            old_vals.set(idx, ctx.get(&self.active_anchors[idx]).clone());
                            changed = true;
                        }
                    }
                }
                OrderDelta::TailAppend { start } => {
                    let old_vals = self.vals.as_mut().expect("vals 已判定非 None");
                    for idx in self.pending_updated_indices.drain() {
                        if idx < start {
                            old_vals.set(idx, ctx.get(&self.active_anchors[idx]).clone());
                        }
                    }
                    for anchor in self.active_anchors[start..].iter() {
                        old_vals.push_back(ctx.get(anchor).clone());
                    }
                    changed = true;
                }
                OrderDelta::TailRemove => {
                    let old_vals = self.vals.as_mut().expect("vals 已判定非 None");
                    while old_vals.len() > self.active_anchors.len() {
                        old_vals.pop_back();
                    }
                    let new_len = self.active_anchors.len();
                    for idx in self.pending_updated_indices.drain() {
                        if idx < new_len {
                            old_vals.set(idx, ctx.get(&self.active_anchors[idx]).clone());
                        }
                    }
                    changed = true;
                }
                OrderDelta::Restructure => unreachable!(),
            }
            if need_commit {
                self.committed_anchors.clone_from(&self.active_anchors);
            }
        }

        *input_dirty = false;
        if changed {
            Poll::Updated
        } else {
            Poll::Unchanged
        }
    }
}

/// 流式版本：监听 `Anchor<Vector<Anchor<V, E>>, E>`，只挂一次收集器节点并增量更新输出。
pub struct VectorCollectStream<V, E: Engine> {
    input: Anchor<Vector<Anchor<V, E>>, E>,
    input_dirty: bool,
    core: VectorStreamCore<V, E>,
    location: &'static Location<'static>,
}

impl<V: 'static + Clone, E: Engine> VectorCollectStream<V, E> {
    #[track_caller]
    pub fn new_to_anchor(input: Anchor<Vector<Anchor<V, E>>, E>) -> Anchor<Vector<V>, E> {
        Self::new_to_anchor_with_vals_pool(input, vector::RRBPool::new(64))
    }

    #[track_caller]
    pub fn new_to_anchor_with_vals_pool(
        input: Anchor<Vector<Anchor<V, E>>, E>,
        vals_pool: vector::RRBPool<V>,
    ) -> Anchor<Vector<V>, E> {
        E::mount(Self {
            input,
            input_dirty: true,
            core: VectorStreamCore::new(vals_pool),
            location: Location::caller(),
        })
    }
}

impl<V: 'static + Clone, E: Engine> AnchorInner<E> for VectorCollectStream<V, E> {
    type Output = Vector<V>;

    fn dirty(&mut self, child: &<E::AnchorHandle as AnchorHandle>::Token) {
        if *child == self.input.token() {
            self.input_dirty = true;
        } else {
            self.core.dirty_tokens.insert(*child);
        }
    }

    fn poll_updated<G: UpdateContext<Engine = E>>(&mut self, ctx: &mut G) -> Poll {
        let input_poll = ctx.request(&self.input, true);
        if input_poll.is_waiting() {
            return Poll::Pending;
        }
        match input_poll {
            Poll::PendingInvalidToken => {
                return Poll::PendingInvalidToken;
            }
            Poll::Updated => {
                self.input_dirty = true;
                self.core.invalid_tokens.clear();
            }
            Poll::Unchanged | Poll::Pending => {}
        }

        if !self.input_dirty && self.core.vals.is_some() && !self.core.force_restructure {
            return self.core.poll_fast_path(ctx, &mut self.input_dirty);
        }

        let next_anchors: Vec<Anchor<V, E>> = ctx
            .get(&self.input)
            .iter()
            .filter(|a| !self.core.invalid_tokens.contains(&a.token()))
            .cloned()
            .collect();
        self.core
            .poll_reconciled(ctx, next_anchors, &mut self.input_dirty)
    }

    fn output<'slf, 'out, G: OutputContext<'out, Engine = E>>(
        &'slf self,
        _ctx: &mut G,
    ) -> &'out Self::Output
    where
        'slf: 'out,
    {
        self.core.vals.as_ref().unwrap()
    }

    fn debug_location(&self) -> Option<(&'static str, &'static Location<'static>)> {
        Some(("VectorCollectStream", self.location))
    }
}

/// 流式版本：监听 `Anchor<Dict<I, Anchor<V, E>>, E>`，只挂一次收集器节点并按 key 序增量收集 values。
pub struct DictValuesCollectStream<I, V, E: Engine> {
    input: Anchor<Dict<I, Anchor<V, E>>, E>,
    input_dirty: bool,
    core: VectorStreamCore<V, E>,
    location: &'static Location<'static>,
}

impl<I, V, E> DictValuesCollectStream<I, V, E>
where
    I: 'static + Clone + Ord,
    V: 'static + Clone,
    E: Engine,
{
    #[track_caller]
    pub fn new_to_anchor(input: Anchor<Dict<I, Anchor<V, E>>, E>) -> Anchor<Vector<V>, E> {
        Self::new_to_anchor_with_vals_pool(input, vector::RRBPool::new(64))
    }

    #[track_caller]
    pub fn new_to_anchor_with_vals_pool(
        input: Anchor<Dict<I, Anchor<V, E>>, E>,
        vals_pool: vector::RRBPool<V>,
    ) -> Anchor<Vector<V>, E> {
        E::mount(Self {
            input,
            input_dirty: true,
            core: VectorStreamCore::new(vals_pool),
            location: Location::caller(),
        })
    }
}

impl<I, V, E> AnchorInner<E> for DictValuesCollectStream<I, V, E>
where
    I: 'static + Clone + Ord,
    V: 'static + Clone,
    E: Engine,
{
    type Output = Vector<V>;

    fn dirty(&mut self, child: &<E::AnchorHandle as AnchorHandle>::Token) {
        if *child == self.input.token() {
            self.input_dirty = true;
        } else {
            self.core.dirty_tokens.insert(*child);
        }
    }

    fn poll_updated<G: UpdateContext<Engine = E>>(&mut self, ctx: &mut G) -> Poll {
        let input_poll = ctx.request(&self.input, true);
        if input_poll.is_waiting() {
            return Poll::Pending;
        }
        match input_poll {
            Poll::PendingInvalidToken => {
                return Poll::PendingInvalidToken;
            }
            Poll::Updated => {
                self.input_dirty = true;
                self.core.invalid_tokens.clear();
            }
            Poll::Unchanged | Poll::Pending => {}
        }

        if !self.input_dirty && self.core.vals.is_some() && !self.core.force_restructure {
            return self.core.poll_fast_path(ctx, &mut self.input_dirty);
        }

        let next_anchors: Vec<Anchor<V, E>> = ctx
            .get(&self.input)
            .values()
            .filter(|a| !self.core.invalid_tokens.contains(&a.token()))
            .cloned()
            .collect();
        self.core
            .poll_reconciled(ctx, next_anchors, &mut self.input_dirty)
    }

    fn output<'slf, 'out, G: OutputContext<'out, Engine = E>>(
        &'slf self,
        _ctx: &mut G,
    ) -> &'out Self::Output
    where
        'slf: 'out,
    {
        self.core.vals.as_ref().unwrap()
    }

    fn debug_location(&self) -> Option<(&'static str, &'static Location<'static>)> {
        Some(("DictValuesCollectStream", self.location))
    }
}

#[cfg(test)]
mod test {

    use super::{DictValuesCollectStream, VectorCollectStream, VectorStreamCore};
    use crate::collections::ord_map_methods::Dict;
    use crate::dict;
    use crate::expert::{
        Anchor as ExpertAnchor, AnchorHandle, AnchorInner, Engine as EngineTrait, Poll,
        UpdateContext,
    };
    use crate::im_rc::{Vector, vector};
    use crate::singlethread::*;
    use emg_hasher::std::HashMap;
    use std::any::Any;
    use std::cell::Cell;
    use std::panic::Location;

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

        let bw = bcut.map(|v| {
            println!("b change");
            *v
        });
        let nums: Anchor<Vector<_>> = vector![a.watch(), bw, c.watch()].into_iter().collect();
        let sum: Anchor<usize> = nums.map(|nums| nums.iter().sum());
        let ns: Anchor<usize> = nums.map(|nums: &Vector<_>| nums.len());

        assert_eq!(engine.get(&sum), 8);

        a.set(2);
        assert_eq!(engine.get(&sum), 9);

        c.set(1);
        assert_eq!(engine.get(&sum), 5);
        println!("ns {}", engine.get(&ns));
        b.set(9);
        println!("after b set: {}", engine.get(&sum));
        b.set(9);
        println!("after b set2: {}", engine.get(&sum));
    }

    #[test]
    fn from_anchor_dict_and_vector_mount_once_without_remounting() {
        let mut engine = Engine::new();
        let a = Var::new(1usize);
        let b = Var::new(2usize);
        let c = Var::new(3usize);
        let c_watch = c.watch();

        let dict_var = Var::new(dict!(1usize => a.watch(), 2usize => b.watch()));
        let from_dict: Anchor<Vector<usize>> = dict_var.watch().into();
        let dict_collector_token = from_dict.token();

        let vec_var = Var::new(vector![a.watch(), b.watch()]);
        let from_vec_ref: Anchor<Vector<usize>> = (&vec_var.watch()).into();
        let from_vec_owned: Anchor<Vector<usize>> = vec_var.watch().into();
        let vec_ref_token = from_vec_ref.token();
        let vec_owned_token = from_vec_owned.token();

        assert_eq!(engine.get(&from_dict), vector![1, 2]);
        assert_eq!(engine.get(&from_vec_ref), vector![1, 2]);
        assert_eq!(engine.get(&from_vec_owned), vector![1, 2]);

        let active_before = engine.metrics_snapshot().active_nodes;

        // 变更输入内容（增删 key/item）不应重新挂载新的收集器节点
        dict_var.set(dict!(1usize => a.watch(), 3usize => c_watch.clone()));
        vec_var.set(vector![a.watch(), c_watch, b.watch()]);

        assert_eq!(from_dict.token(), dict_collector_token);
        assert_eq!(from_vec_ref.token(), vec_ref_token);
        assert_eq!(from_vec_owned.token(), vec_owned_token);
        assert_eq!(engine.get(&from_dict), vector![1, 3]);
        assert_eq!(engine.get(&from_vec_ref), vector![1, 3, 2]);
        assert_eq!(engine.get(&from_vec_owned), vector![1, 3, 2]);
        assert_eq!(
            engine.metrics_snapshot().active_nodes,
            active_before,
            "流式收集器只挂载一次，输入更新不得产生额外收集器节点"
        );

        // 修改子项值：增量更新并保持节点不变
        b.set(20);
        assert_eq!(engine.get(&from_dict), vector![1, 3]);
        assert_eq!(engine.get(&from_vec_ref), vector![1, 3, 20]);
        assert_eq!(engine.get(&from_vec_owned), vector![1, 3, 20]);
        assert_eq!(engine.metrics_snapshot().active_nodes, active_before);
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
    impl EngineTrait for DummyEngine {
        type AnchorHandle = DummyAnchorHandle;
        type DirtyHandle = DummyDirtyHandle;

        fn mount<I: crate::expert::AnchorInner<Self> + 'static>(
            _inner: I,
        ) -> crate::expert::Anchor<I::Output, Self> {
            unreachable!("测试直接构造流式收集器")
        }
    }

    struct DummyCtx {
        polls: HashMap<DummyToken, Poll>,
        vals: HashMap<DummyToken, Box<dyn Any>>,
        requested: Vec<DummyToken>,
        unrequested: Vec<DummyToken>,
        gets: Cell<usize>,
    }

    impl DummyCtx {
        fn new() -> Self {
            Self {
                polls: HashMap::default(),
                vals: HashMap::default(),
                requested: Vec::new(),
                unrequested: Vec::new(),
                gets: Cell::new(0),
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
            let any = self.vals.get(&anchor.token()).expect("缺少测试值");
            any.downcast_ref::<O>().expect("DummyCtx get downcast 失败")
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

    fn val_anchor(id: u64) -> ExpertAnchor<u32, DummyEngine> {
        ExpertAnchor::new_from_expert(DummyAnchorHandle {
            token: DummyToken(id),
        })
    }

    #[test]
    fn vector_collect_stream_incremental_single_update_unrequest_and_cross_pending() {
        let input: ExpertAnchor<Vector<ExpertAnchor<u32, DummyEngine>>, DummyEngine> =
            ExpertAnchor::new_from_expert(DummyAnchorHandle {
                token: DummyToken(1),
            });

        let mut inner = VectorCollectStream {
            input: input.clone(),
            input_dirty: true,
            core: VectorStreamCore::new(vector::RRBPool::new(64)),
            location: Location::caller(),
        };

        let mut ctx = DummyCtx::new();
        let initial: Vector<ExpertAnchor<u32, DummyEngine>> = (10..60u64).map(val_anchor).collect();
        ctx.polls.insert(DummyToken(1), Poll::Updated);
        ctx.vals.insert(DummyToken(1), Box::new(initial));
        for id in 10..60u64 {
            ctx.polls.insert(DummyToken(id), Poll::Unchanged);
            ctx.vals.insert(DummyToken(id), Box::new(id as u32));
        }

        assert_eq!(
            AnchorInner::poll_updated(&mut inner, &mut ctx),
            Poll::Updated
        );
        assert_eq!(inner.core.vals.as_ref().unwrap().len(), 50);

        // 1) 50 个元素中仅第 25 号元素（token=35）变化：只 request input + 35，且只读取 1 次
        ctx.requested.clear();
        ctx.gets.set(0);
        ctx.polls.insert(DummyToken(1), Poll::Unchanged);
        ctx.polls.insert(DummyToken(35), Poll::Updated);
        ctx.vals.insert(DummyToken(35), Box::new(999u32));
        AnchorInner::dirty(&mut inner, &DummyToken(35));

        assert_eq!(
            AnchorInner::poll_updated(&mut inner, &mut ctx),
            Poll::Updated
        );
        assert_eq!(ctx.requested, vec![DummyToken(1), DummyToken(35)]);
        assert_eq!(ctx.gets.get(), 1);
        assert_eq!(inner.core.vals.as_ref().unwrap()[25], 999u32);

        // 2) 跨 Pending 保留先更新元素
        ctx.polls.insert(DummyToken(20), Poll::Updated);
        ctx.vals.insert(DummyToken(20), Box::new(777u32));
        ctx.polls.insert(DummyToken(21), Poll::Pending);
        AnchorInner::dirty(&mut inner, &DummyToken(20));
        AnchorInner::dirty(&mut inner, &DummyToken(21));

        assert_eq!(
            AnchorInner::poll_updated(&mut inner, &mut ctx),
            Poll::Pending
        );
        assert_eq!(inner.core.vals.as_ref().unwrap()[10], 20u32);

        ctx.requested.clear();
        ctx.polls.insert(DummyToken(20), Poll::Unchanged);
        ctx.polls.insert(DummyToken(21), Poll::Updated);
        ctx.vals.insert(DummyToken(21), Box::new(888u32));
        assert_eq!(
            AnchorInner::poll_updated(&mut inner, &mut ctx),
            Poll::Updated
        );
        assert_eq!(ctx.requested, vec![DummyToken(1), DummyToken(21)]);
        assert_eq!(inner.core.vals.as_ref().unwrap()[10], 777u32);
        assert_eq!(inner.core.vals.as_ref().unwrap()[11], 888u32);

        // 3) 移除尾部元素必须 unrequest 被移除的 child anchor
        let shrunk: Vector<ExpertAnchor<u32, DummyEngine>> = (10..58u64).map(val_anchor).collect();
        ctx.unrequested.clear();
        ctx.polls.insert(DummyToken(1), Poll::Updated);
        ctx.vals.insert(DummyToken(1), Box::new(shrunk));
        AnchorInner::dirty(&mut inner, &DummyToken(1));

        assert_eq!(
            AnchorInner::poll_updated(&mut inner, &mut ctx),
            Poll::Updated
        );
        assert_eq!(inner.core.vals.as_ref().unwrap().len(), 48);
        assert!(ctx.unrequested.contains(&DummyToken(58)));
        assert!(ctx.unrequested.contains(&DummyToken(59)));
    }

    #[test]
    fn dict_values_collect_stream_unrequests_removed_keys_and_updates_single_item() {
        let input: ExpertAnchor<Dict<usize, ExpertAnchor<u32, DummyEngine>>, DummyEngine> =
            ExpertAnchor::new_from_expert(DummyAnchorHandle {
                token: DummyToken(2),
            });

        let mut inner = DictValuesCollectStream {
            input: input.clone(),
            input_dirty: true,
            core: VectorStreamCore::new(vector::RRBPool::new(16)),
            location: Location::caller(),
        };

        let mut ctx = DummyCtx::new();
        let mut dict1 = Dict::new();
        dict1.insert(1usize, val_anchor(101));
        dict1.insert(2usize, val_anchor(102));
        dict1.insert(3usize, val_anchor(103));
        ctx.polls.insert(DummyToken(2), Poll::Updated);
        ctx.vals.insert(DummyToken(2), Box::new(dict1));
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
        assert_eq!(inner.core.vals.clone().unwrap(), vector![10u32, 20, 30]);

        // 单子项更新：只 request input + 102
        ctx.requested.clear();
        ctx.gets.set(0);
        ctx.polls.insert(DummyToken(2), Poll::Unchanged);
        ctx.polls.insert(DummyToken(102), Poll::Updated);
        ctx.vals.insert(DummyToken(102), Box::new(222u32));
        AnchorInner::dirty(&mut inner, &DummyToken(102));

        assert_eq!(
            AnchorInner::poll_updated(&mut inner, &mut ctx),
            Poll::Updated
        );
        assert_eq!(ctx.requested, vec![DummyToken(2), DummyToken(102)]);
        assert_eq!(ctx.gets.get(), 1);
        assert_eq!(inner.core.vals.clone().unwrap(), vector![10u32, 222, 30]);

        // 移除 key=2：unrequest 102
        let mut dict2 = Dict::new();
        dict2.insert(1usize, val_anchor(101));
        dict2.insert(3usize, val_anchor(103));
        ctx.unrequested.clear();
        ctx.polls.insert(DummyToken(2), Poll::Updated);
        ctx.vals.insert(DummyToken(2), Box::new(dict2));
        AnchorInner::dirty(&mut inner, &DummyToken(2));

        assert_eq!(
            AnchorInner::poll_updated(&mut inner, &mut ctx),
            Poll::Updated
        );
        assert_eq!(ctx.unrequested, vec![DummyToken(102)]);
        assert_eq!(inner.core.vals.clone().unwrap(), vector![10u32, 30]);
    }

    #[test]
    fn vector_stream_cross_pending_flip_back_after_restructure_rerequests_and_preserves_updates() {
        let input: ExpertAnchor<Vector<ExpertAnchor<u32, DummyEngine>>, DummyEngine> =
            ExpertAnchor::new_from_expert(DummyAnchorHandle {
                token: DummyToken(1),
            });

        let mut inner = VectorCollectStream {
            input,
            input_dirty: true,
            core: VectorStreamCore::new(vector::RRBPool::new(16)),
            location: Location::caller(),
        };

        let mut ctx = DummyCtx::new();
        ctx.polls.insert(DummyToken(1), Poll::Updated);
        ctx.vals.insert(
            DummyToken(1),
            Box::new(vector![val_anchor(11), val_anchor(12), val_anchor(13)]),
        );
        for id in [11u64, 12, 13] {
            ctx.polls.insert(DummyToken(id), Poll::Unchanged);
            ctx.vals.insert(DummyToken(id), Box::new(id as u32 * 10));
        }
        assert_eq!(
            AnchorInner::poll_updated(&mut inner, &mut ctx),
            Poll::Updated
        );
        assert_eq!(inner.core.vals.clone().unwrap(), vector![110u32, 120, 130]);

        // Poll 1: [11, 12, 13] -> [14, 12, 13]（Restructure + unrequest 11；child 12 Updated，child 14 Pending）
        ctx.unrequested.clear();
        ctx.polls.insert(DummyToken(1), Poll::Updated);
        ctx.vals.insert(
            DummyToken(1),
            Box::new(vector![val_anchor(14), val_anchor(12), val_anchor(13)]),
        );
        ctx.polls.insert(DummyToken(12), Poll::Updated);
        ctx.vals.insert(DummyToken(12), Box::new(222u32));
        ctx.polls.insert(DummyToken(14), Poll::Pending);
        AnchorInner::dirty(&mut inner, &DummyToken(1));
        assert_eq!(
            AnchorInner::poll_updated(&mut inner, &mut ctx),
            Poll::Pending
        );
        assert!(ctx.unrequested.contains(&DummyToken(11)));

        // Poll 2: 翻转回 [11, 12, 13]（模拟 read_gen 已推进导致 child 12 返回 Unchanged）
        ctx.requested.clear();
        ctx.polls.insert(DummyToken(1), Poll::Updated);
        ctx.vals.insert(
            DummyToken(1),
            Box::new(vector![val_anchor(11), val_anchor(12), val_anchor(13)]),
        );
        ctx.polls.insert(DummyToken(11), Poll::Unchanged);
        ctx.polls.insert(DummyToken(12), Poll::Unchanged);
        ctx.polls.insert(DummyToken(13), Poll::Unchanged);
        AnchorInner::dirty(&mut inner, &DummyToken(1));

        assert_eq!(
            AnchorInner::poll_updated(&mut inner, &mut ctx),
            Poll::Updated
        );
        assert!(
            ctx.requested.contains(&DummyToken(11)),
            "曾被 unrequest 的 child 11 必须重新 request"
        );
        assert!(
            ctx.requested.contains(&DummyToken(13)),
            "必须补齐重测 child 13"
        );
        assert_eq!(
            inner.core.vals.clone().unwrap(),
            vector![110u32, 222, 130],
            "Restructure Pending 期间已更新的 child 12 值不得丢失"
        );
    }

    #[test]
    fn vector_stream_cross_pending_flip_back_after_tail_remove_rerequests_removed_child() {
        let input: ExpertAnchor<Vector<ExpertAnchor<u32, DummyEngine>>, DummyEngine> =
            ExpertAnchor::new_from_expert(DummyAnchorHandle {
                token: DummyToken(1),
            });

        let mut inner = VectorCollectStream {
            input,
            input_dirty: true,
            core: VectorStreamCore::new(vector::RRBPool::new(16)),
            location: Location::caller(),
        };

        let mut ctx = DummyCtx::new();
        ctx.polls.insert(DummyToken(1), Poll::Updated);
        ctx.vals.insert(
            DummyToken(1),
            Box::new(vector![val_anchor(21), val_anchor(22), val_anchor(23)]),
        );
        for id in [21u64, 22, 23] {
            ctx.polls.insert(DummyToken(id), Poll::Unchanged);
            ctx.vals.insert(DummyToken(id), Box::new(id as u32 * 10));
        }
        assert_eq!(
            AnchorInner::poll_updated(&mut inner, &mut ctx),
            Poll::Updated
        );

        // Poll 1: [21, 22, 23] -> [21, 22]（TailRemove，unrequest 23；同时 child 22 Pending）
        ctx.unrequested.clear();
        ctx.polls.insert(DummyToken(1), Poll::Updated);
        ctx.vals.insert(
            DummyToken(1),
            Box::new(vector![val_anchor(21), val_anchor(22)]),
        );
        ctx.polls.insert(DummyToken(22), Poll::Pending);
        AnchorInner::dirty(&mut inner, &DummyToken(1));
        AnchorInner::dirty(&mut inner, &DummyToken(22));
        assert_eq!(
            AnchorInner::poll_updated(&mut inner, &mut ctx),
            Poll::Pending
        );
        assert!(ctx.unrequested.contains(&DummyToken(23)));

        // Poll 2: 翻转回 [21, 22, 23]，全部 Ready
        ctx.requested.clear();
        ctx.polls.insert(DummyToken(1), Poll::Updated);
        ctx.vals.insert(
            DummyToken(1),
            Box::new(vector![val_anchor(21), val_anchor(22), val_anchor(23)]),
        );
        ctx.polls.insert(DummyToken(22), Poll::Updated);
        ctx.vals.insert(DummyToken(22), Box::new(222u32));
        ctx.polls.insert(DummyToken(23), Poll::Unchanged);
        AnchorInner::dirty(&mut inner, &DummyToken(1));

        assert_eq!(
            AnchorInner::poll_updated(&mut inner, &mut ctx),
            Poll::Updated
        );
        assert!(
            ctx.requested.contains(&DummyToken(23)),
            "曾被 TailRemove unrequest 的 child 23 必须重新 request"
        );
        assert_eq!(inner.core.vals.clone().unwrap(), vector![210u32, 222, 230]);
    }

    #[test]
    fn vector_stream_tail_append_pending_then_tail_remove_and_tail_remove_pending_then_restructure() {
        let input: ExpertAnchor<Vector<ExpertAnchor<u32, DummyEngine>>, DummyEngine> =
            ExpertAnchor::new_from_expert(DummyAnchorHandle {
                token: DummyToken(1),
            });

        let mut inner = VectorCollectStream {
            input,
            input_dirty: true,
            core: VectorStreamCore::new(vector::RRBPool::new(16)),
            location: Location::caller(),
        };

        let mut ctx = DummyCtx::new();
        ctx.polls.insert(DummyToken(1), Poll::Updated);
        ctx.vals
            .insert(DummyToken(1), Box::new(vector![val_anchor(11), val_anchor(12)]));
        ctx.polls.insert(DummyToken(11), Poll::Unchanged);
        ctx.vals.insert(DummyToken(11), Box::new(10u32));
        ctx.polls.insert(DummyToken(12), Poll::Unchanged);
        ctx.vals.insert(DummyToken(12), Box::new(20u32));
        assert_eq!(
            AnchorInner::poll_updated(&mut inner, &mut ctx),
            Poll::Updated
        );

        // 1) TailAppend [11, 12] -> [11, 12, 13] (11 Updated, 13 Pending) -> TailRemove [11]
        ctx.polls.insert(DummyToken(1), Poll::Updated);
        ctx.vals.insert(
            DummyToken(1),
            Box::new(vector![val_anchor(11), val_anchor(12), val_anchor(13)]),
        );
        ctx.polls.insert(DummyToken(11), Poll::Updated);
        ctx.vals.insert(DummyToken(11), Box::new(111u32));
        ctx.polls.insert(DummyToken(13), Poll::Pending);
        AnchorInner::dirty(&mut inner, &DummyToken(1));
        AnchorInner::dirty(&mut inner, &DummyToken(11));
        assert_eq!(
            AnchorInner::poll_updated(&mut inner, &mut ctx),
            Poll::Pending
        );

        ctx.unrequested.clear();
        ctx.polls.insert(DummyToken(1), Poll::Updated);
        ctx.vals
            .insert(DummyToken(1), Box::new(vector![val_anchor(11)]));
        ctx.polls.insert(DummyToken(11), Poll::Unchanged);
        AnchorInner::dirty(&mut inner, &DummyToken(1));
        assert_eq!(
            AnchorInner::poll_updated(&mut inner, &mut ctx),
            Poll::Updated
        );
        assert!(ctx.unrequested.contains(&DummyToken(12)));
        assert!(ctx.unrequested.contains(&DummyToken(13)));
        assert_eq!(inner.core.vals.clone().unwrap(), vector![111u32]);

        // Reset to [11, 12, 13]
        ctx.polls.insert(DummyToken(1), Poll::Updated);
        ctx.vals.insert(
            DummyToken(1),
            Box::new(vector![val_anchor(11), val_anchor(12), val_anchor(13)]),
        );
        ctx.polls.insert(DummyToken(12), Poll::Unchanged);
        ctx.polls.insert(DummyToken(13), Poll::Unchanged);
        ctx.vals.insert(DummyToken(13), Box::new(30u32));
        AnchorInner::dirty(&mut inner, &DummyToken(1));
        assert_eq!(
            AnchorInner::poll_updated(&mut inner, &mut ctx),
            Poll::Updated
        );
        assert_eq!(inner.core.vals.clone().unwrap(), vector![111u32, 20, 30]);

        // 2) TailRemove [11, 12, 13] -> [11, 12] (12 Pending) -> Restructure [14, 11, 12]
        ctx.unrequested.clear();
        ctx.polls.insert(DummyToken(1), Poll::Updated);
        ctx.vals
            .insert(DummyToken(1), Box::new(vector![val_anchor(11), val_anchor(12)]));
        ctx.polls.insert(DummyToken(12), Poll::Pending);
        AnchorInner::dirty(&mut inner, &DummyToken(1));
        AnchorInner::dirty(&mut inner, &DummyToken(12));
        assert_eq!(
            AnchorInner::poll_updated(&mut inner, &mut ctx),
            Poll::Pending
        );
        assert!(ctx.unrequested.contains(&DummyToken(13)));

        ctx.polls.insert(DummyToken(1), Poll::Updated);
        ctx.vals.insert(
            DummyToken(1),
            Box::new(vector![val_anchor(14), val_anchor(11), val_anchor(12)]),
        );
        ctx.polls.insert(DummyToken(14), Poll::Updated);
        ctx.vals.insert(DummyToken(14), Box::new(40u32));
        ctx.polls.insert(DummyToken(12), Poll::Updated);
        ctx.vals.insert(DummyToken(12), Box::new(222u32));
        AnchorInner::dirty(&mut inner, &DummyToken(1));
        assert_eq!(
            AnchorInner::poll_updated(&mut inner, &mut ctx),
            Poll::Updated
        );
        assert_eq!(inner.core.vals.clone().unwrap(), vector![40u32, 111, 222]);
    }
}
