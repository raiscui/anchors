use tracing::debug;

use crate::{
    expert::{Anchor, Engine, MultiAnchor, Var, WeakVar},
    im_rc::{OrdMap, ordmap::DiffItem},
    singlethread::Engine as SinglethreadEngine,
};
use smallvec::SmallVec;
use std::{cell::RefCell, collections::BTreeMap, rc::Rc};

pub type Dict<K, V> = OrdMap<K, V>;

impl<E: Engine, K: Ord + Clone + PartialEq + 'static, V: Clone + PartialEq + 'static>
    Anchor<Dict<K, V>, E>
where
    // (K, V): PartialEq,
    Dict<K, V>: PartialEq,
{
    #[track_caller]
    pub fn filter<F: FnMut(&K, &V) -> bool + 'static>(
        &self,
        pool_size: usize,
        mut f: F,
    ) -> Anchor<Dict<K, V>, E> {
        self.filter_map(
            pool_size,
            move |k, v| if f(k, v) { Some(v.clone()) } else { None },
        )
    }
    #[track_caller]
    pub fn filter_with_anchor<A, F>(
        &self,
        pool_size: usize,
        anchor: &Anchor<A, E>,
        mut f: F,
    ) -> Anchor<Dict<K, V>, E>
    where
        A: 'static + std::cmp::PartialEq + std::clone::Clone,
        F: FnMut(&A, &K, &V) -> bool + 'static,
    {
        self.filter_map_with_anchor(pool_size, anchor, move |a, k, v| {
            if f(a, k, v) { Some(v.clone()) } else { None }
        })
    }

    // TODO rlord: fix this name god

    #[track_caller]
    pub fn map_<F: FnMut(&K, &V) -> T + 'static, T: Clone + PartialEq + 'static>(
        &self,
        pool_size: usize,
        mut f: F,
    ) -> Anchor<Dict<K, T>, E> {
        self.filter_map(pool_size, move |k, v| Some(f(k, v)))
    }
    #[track_caller]
    pub fn map_with_anchor<
        A: 'static + std::cmp::PartialEq + std::clone::Clone,
        F: FnMut(&A, &K, &V) -> T + 'static,
        T: Clone + PartialEq + 'static,
    >(
        &self,
        pool_size: usize,
        anchor: &Anchor<A, E>,
        mut f: F,
    ) -> Anchor<Dict<K, T>, E> {
        self.filter_map_with_anchor(pool_size, anchor, move |a, k, v| Some(f(a, k, v)))
    }

    /// FOOBAR
    #[track_caller]
    pub fn filter_map<F: FnMut(&K, &V) -> Option<T> + 'static, T: Clone + PartialEq + 'static>(
        &self,
        pool_size: usize,
        mut f: F,
    ) -> Anchor<Dict<K, T>, E> {
        let pool = crate::im_rc::ordmap::OrdMapPool::new(pool_size);
        let dict = OrdMap::with_pool(&pool);

        self.unordered_fold(dict, move |out, diff_item, len| {
            let out_is_empty = out.is_empty();
            if len == 0 && !out_is_empty {
                out.clear();
                return true;
            } else if len == 0 && out_is_empty {
                return false;
            }
            // ─────────────────────────────────────────────────────

            match diff_item {
                DiffItem::Add(k, v) => {
                    if let Some(new) = f(k, v) {
                        out.insert(k.clone(), new);
                        return true;
                    }
                }
                DiffItem::Update {
                    old: (ok, _ov),
                    new: (k, v),
                } => {
                    #[cfg(debug_assertions)]
                    {
                        if ok != k {
                            panic!("key mismatch");
                        }
                    }

                    //TODO  if key change , v not?
                    if let Some(new) = f(k, v) {
                        out.insert(k.clone(), new);
                        return true;
                    // } else if out.contains_key(k) {
                    } else if out.remove(ok).is_some() {
                        return true;
                    }
                }
                DiffItem::Remove(k, _v) => {
                    if out.remove(k).is_some() {
                        return true;
                    };
                }
            }
            false
        })
    }
    #[track_caller]
    pub fn filter_map_with_anchor<
        A: 'static + std::cmp::PartialEq + Clone,
        F: FnMut(&A, &K, &V) -> Option<T> + 'static,
        T: Clone + PartialEq + 'static,
    >(
        &self,
        pool_size: usize,
        anchor: &Anchor<A, E>,
        mut f: F,
    ) -> Anchor<Dict<K, T>, E> {
        let pool = crate::im_rc::ordmap::OrdMapPool::new(pool_size);
        let dict = OrdMap::with_pool(&pool);

        self.unordered_fold_with_anchor(anchor, dict, move |a, out, diff_item, len| {
            let out_is_empty = out.is_empty();
            if len == 0 && !out_is_empty {
                out.clear();
                return true;
            } else if len == 0 && out_is_empty {
                return false;
            }
            // ─────────────────────────────────────────────────────

            match diff_item {
                DiffItem::Add(k, v) => {
                    if let Some(new) = f(a, k, v) {
                        out.insert(k.clone(), new);
                        return true;
                    }
                }
                DiffItem::Update {
                    old: (ok, _ov),
                    new: (k, v),
                } => {
                    #[cfg(debug_assertions)]
                    {
                        if ok != k {
                            panic!("key mismatch");
                        }
                    }

                    if let Some(new) = f(a, k, v) {
                        out.insert(k.clone(), new);
                        return true;
                    // } else if out.contains_key(k) {
                    } else if out.remove(ok).is_some() {
                        return true;
                    }
                }
                DiffItem::Remove(k, _v) => {
                    if out.remove(k).is_some() {
                        return true;
                    };
                }
            }
            false
        })
    }

    /// Dict 增加/更新 K V 会增量执行 function f , 用于更新 out,
    /// Dict 移除 K V 并不会触发 out 的更新,
    #[track_caller]
    pub fn increment_reduction<F, T>(&self, initial_state: T, mut f: F) -> Anchor<T, E>
    where
        F: FnMut(&mut T, &K, &V) -> bool + 'static,
        T: Clone + PartialEq + 'static,
    {
        self.unordered_fold(initial_state, move |out, diff_item, len| {
            if len == 0 {
                return false;
            }
            match diff_item {
                DiffItem::Add(k, v) => f(out, k, v),
                DiffItem::Update {
                    old: _,
                    new: (k, v),
                } => {
                    //TODO  if key change , v not?
                    f(out, k, v)
                }
                DiffItem::Remove(_k, _v) => false,
            }
        })
    }

    /// Dict 增加/更新 K V 会增量执行 function f , 用于更新 out,
    /// Dict 移除 K V 也会执行 remove f,
    #[track_caller]
    pub fn reduction<F, Fu, T>(
        &self,
        initial_state: T,
        mut add: F,
        mut update: Fu,
        mut remove: F,
    ) -> Anchor<T, E>
    where
        F: FnMut(&mut T, &K, &V) -> bool + 'static,
        Fu: FnMut(&mut T, (&K, &V), &K, &V) -> bool + 'static,
        T: Clone + PartialEq + 'static,
    {
        self.unordered_fold(initial_state, move |out, diff_item, len| {
            if len == 0 {
                return false;
            }
            match diff_item {
                DiffItem::Add(k, v) => add(out, k, v),
                DiffItem::Update { old, new: (k, v) } => update(out, old, k, v),
                DiffItem::Remove(k, v) => remove(out, k, v),
            }
        })
    }

    #[track_caller]
    pub fn unordered_fold<
        T: PartialEq + Clone + 'static,
        F: for<'a> FnMut(&mut T, DiffItem<'a, K, V>, usize) -> bool + 'static,
        // F: for<'a, 'b> FnMut(&mut T, DiffItem<'a, 'b, K, V>, usize) -> bool + 'static,
    >(
        &self,
        initial_state: T,
        mut f: F,
    ) -> Anchor<T, E> {
        let mut last_observation = Dict::new();
        self.map_mut(initial_state, move |out, this| {
            let mut did_update = false;
            let len = this.len();
            // if last_observation.len() == 0 && len==0 {
            //     return false
            // }

            // if len == 0 && last_observation.len() != 0{
            //     out.clear();
            //     last_observation.clear();
            //     return true;
            // }

            for item in last_observation.diff(this) {
                if f(out, item, len) {
                    did_update = true;
                }
            }
            last_observation = this.clone();
            did_update
        })
    }

    ///如果 anchor 更改, 则全部元素执行func
    pub fn unordered_fold_with_anchor<
        A: 'static + std::cmp::PartialEq + Clone,
        T: PartialEq + Clone + 'static,
        // F: for<'a, 'b> FnMut(&A, &mut T, DiffItem<'a, 'b, K, V>, usize) -> bool + 'static,
        F: for<'a, 'b> FnMut(&A, &mut T, DiffItem<'a, K, V>, usize) -> bool + 'static,
    >(
        &self,
        anchor: &Anchor<A, E>,
        initial_state: T,
        mut f: F,
    ) -> Anchor<T, E> {
        let mut last_observation = Dict::new();
        let mut last_observation_a = None;
        let initial_state_save = initial_state.clone();

        (anchor, self).map_mut(initial_state, move |out, a, this| {
            // debug!("a {:?}",a);
            let mut did_update = false;
            let len = this.len();
            // if last_observation.len() == 0 && len==0 {
            //     return false
            // }

            // if len == 0 && last_observation.len() != 0{
            //     out.clear();
            //     last_observation.clear();
            //     return true;
            // }

            if last_observation_a.as_ref().is_some_and(|x| x != a) {
                last_observation.clear();
                *out = initial_state_save.clone();
            }

            for item in last_observation.diff(this) {
                if f(a, out, item, len) {
                    debug!("did Updated");
                    did_update = true;
                }
            }
            last_observation = this.clone();
            last_observation_a = Some(a.clone());

            did_update
        })
    }

    /// 订阅 `Dict<K, V>` 中的单个 key，输出 `Anchor<Option<V>, E>`，并带 `PartialEq` 截断：
    /// 仅当该 key 对应的值（含存在性）发生真实变化时才向下游传播 `Poll::Updated`。
    #[track_caller]
    pub fn select_key(&self, key: K) -> Anchor<Option<V>, E> {
        let mut initialized = false;
        self.map_mut(None, move |out: &mut Option<V>, dict: &Dict<K, V>| {
            let next = dict.get(&key);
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
}

struct KeyedDictVarInner<K, V, E: Engine> {
    dict: Dict<K, V>,
    subs: BTreeMap<K, SmallVec<[WeakVar<Option<V>, E>; 1]>>,
    next_prune_at: usize,
}

/// 持有 `Dict<K, V>` 的细粒度 keyed 数据源：
/// - 写入时用 `OrdMap::diff` 仅定位发生变化的 key；
/// - 只对有活跃 `Weak` 订阅者的变化 key 调用 `set_if_changed`，避免全图 `O(N)` `poll_unchanged` 扇出；
/// - 下游持有的是标准 per-key `Var<Option<V>, E>` 派生锚，`engine.get` 100% pull 安全且无需额外 stabilize 轮次；
/// - 所有订阅者释放 `Anchor<Option<V>, E>` 后，对应 `Weak` 句柄自动失效并在 diff/剪枝时回收。
pub struct KeyedDictVar<K, V, E: Engine = SinglethreadEngine> {
    inner: Rc<RefCell<KeyedDictVarInner<K, V, E>>>,
}

impl<K, V, E: Engine> Clone for KeyedDictVar<K, V, E> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}

fn prune_subs_map<K: Ord, V: 'static, E: Engine>(
    subs: &mut BTreeMap<K, SmallVec<[WeakVar<Option<V>, E>; 1]>>,
) -> usize {
    let mut removed = 0usize;
    subs.retain(|_, list| {
        let before = list.len();
        list.retain(|w| w.is_alive());
        removed += before - list.len();
        !list.is_empty()
    });
    removed
}

impl<K, V, E> KeyedDictVar<K, V, E>
where
    K: Ord + Clone + 'static,
    V: Clone + PartialEq + 'static,
    E: Engine,
{
    pub fn new(initial: Dict<K, V>) -> Self {
        Self {
            inner: Rc::new(RefCell::new(KeyedDictVarInner {
                dict: initial,
                subs: BTreeMap::new(),
                next_prune_at: 64,
            })),
        }
    }

    pub fn get(&self) -> Dict<K, V> {
        self.inner.borrow().dict.clone()
    }

    pub fn watch_key(&self, key: K) -> Anchor<Option<V>, E> {
        let mut inner = self.inner.borrow_mut();
        let initial = inner.dict.get(&key).cloned();
        let var = Var::<Option<V>, E>::new(initial);
        let (anchor, weak) = var.watch_with_weak();
        let list = inner.subs.entry(key).or_default();
        list.retain(|w| w.is_alive());
        list.push(weak);
        if inner.subs.len() >= inner.next_prune_at {
            let _ = prune_subs_map(&mut inner.subs);
            inner.next_prune_at = (inner.subs.len() * 2).max(64);
        }
        anchor
    }

    pub fn set(&self, next: Dict<K, V>) {
        let _ = self.set_if_changed(next);
    }

    pub fn set_if_changed(&self, next: Dict<K, V>) -> bool {
        let mut inner = self.inner.borrow_mut();
        if inner.dict == next {
            return false;
        }
        let inner_mut = &mut *inner;
        let old = std::mem::replace(&mut inner_mut.dict, next);
        Self::dispatch_diff(&old, &inner_mut.dict, &mut inner_mut.subs);
        true
    }

    pub fn update<R>(&self, f: impl FnOnce(&mut Dict<K, V>) -> R) -> R {
        let mut inner = self.inner.borrow_mut();
        let inner_mut = &mut *inner;
        let old = inner_mut.dict.clone();
        let res = f(&mut inner_mut.dict);
        if old != inner_mut.dict {
            Self::dispatch_diff(&old, &inner_mut.dict, &mut inner_mut.subs);
        }
        res
    }

    pub fn insert(&self, key: K, val: V) -> Option<V> {
        let mut inner = self.inner.borrow_mut();
        let prev = inner.dict.insert(key.clone(), val.clone());
        if prev.as_ref() != Some(&val) {
            if let Some(list) = inner.subs.get_mut(&key) {
                list.retain(|w| w.set_if_changed(Some(val.clone())).is_some());
                if list.is_empty() {
                    inner.subs.remove(&key);
                }
            }
        }
        prev
    }

    pub fn remove(&self, key: &K) -> Option<V> {
        let mut inner = self.inner.borrow_mut();
        let prev = inner.dict.remove(key);
        if prev.is_some() {
            if let Some(list) = inner.subs.get_mut(key) {
                list.retain(|w| w.set_if_changed(None).is_some());
                if list.is_empty() {
                    inner.subs.remove(key);
                }
            }
        }
        prev
    }

    pub fn prune_dead(&self) -> usize {
        let mut inner = self.inner.borrow_mut();
        prune_subs_map(&mut inner.subs)
    }

    pub fn subscribed_len(&self) -> usize {
        let mut inner = self.inner.borrow_mut();
        let _ = prune_subs_map(&mut inner.subs);
        inner.subs.len()
    }

    fn dispatch_diff(
        old: &Dict<K, V>,
        next: &Dict<K, V>,
        subs: &mut BTreeMap<K, SmallVec<[WeakVar<Option<V>, E>; 1]>>,
    ) {
        if subs.is_empty() {
            return;
        }
        let mut dead_keys: Vec<K> = Vec::new();
        for item in old.diff(next) {
            match item {
                DiffItem::Add(k, v) | DiffItem::Update { new: (k, v), .. } => {
                    if let Some(list) = subs.get_mut(k) {
                        let val = Some(v.clone());
                        list.retain(|w| w.set_if_changed(val.clone()).is_some());
                        if list.is_empty() {
                            dead_keys.push(k.clone());
                        }
                    }
                }
                DiffItem::Remove(k, _) => {
                    if let Some(list) = subs.get_mut(k) {
                        list.retain(|w| w.set_if_changed(None).is_some());
                        if list.is_empty() {
                            dead_keys.push(k.clone());
                        }
                    }
                }
            }
        }
        for k in dead_keys {
            subs.remove(&k);
        }
    }
}

struct KeyedSelectorHubInner<K, V, E: Engine> {
    source: Anchor<Dict<K, V>, E>,
    last_snapshot: Option<Dict<K, V>>,
    subs: BTreeMap<K, SmallVec<[WeakVar<Option<V>, E>; 1]>>,
    next_prune_at: usize,
}

/// 挂接在任意上游 `Anchor<Dict<K, V>, E>` 上的细粒度 key 选择器枢纽：
/// - 消费侧通过 `watch_key(k)` 获得 per-key `Anchor<Option<V>, E>`；
/// - 驱动方在需要同步时调用 `sync(&mut Engine)`，内部用 `OrdMap::diff` 仅把变化且有活跃订阅者的 key 标脏，
///   同时清理已释放的 `Weak` 订阅槽。
pub struct KeyedSelectorHub<K, V, E: Engine = SinglethreadEngine> {
    inner: Rc<RefCell<KeyedSelectorHubInner<K, V, E>>>,
}

impl<K, V, E: Engine> Clone for KeyedSelectorHub<K, V, E> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}

impl<K, V, E> KeyedSelectorHub<K, V, E>
where
    K: Ord + Clone + 'static,
    V: Clone + PartialEq + 'static,
    E: Engine,
{
    pub fn new(source: Anchor<Dict<K, V>, E>) -> Self {
        Self {
            inner: Rc::new(RefCell::new(KeyedSelectorHubInner {
                source,
                last_snapshot: None,
                subs: BTreeMap::new(),
                next_prune_at: 64,
            })),
        }
    }

    pub fn source(&self) -> Anchor<Dict<K, V>, E> {
        self.inner.borrow().source.clone()
    }

    pub fn watch_key(&self, key: K) -> Anchor<Option<V>, E> {
        let mut inner = self.inner.borrow_mut();
        let initial = inner
            .last_snapshot
            .as_ref()
            .and_then(|d| d.get(&key))
            .cloned();
        let var = Var::<Option<V>, E>::new(initial);
        let (anchor, weak) = var.watch_with_weak();
        let list = inner.subs.entry(key).or_default();
        list.retain(|w| w.is_alive());
        list.push(weak);
        if inner.subs.len() >= inner.next_prune_at {
            let _ = prune_subs_map(&mut inner.subs);
            inner.next_prune_at = (inner.subs.len() * 2).max(64);
        }
        anchor
    }

    pub fn prune_dead(&self) -> usize {
        let mut inner = self.inner.borrow_mut();
        prune_subs_map(&mut inner.subs)
    }

    pub fn subscribed_len(&self) -> usize {
        let mut inner = self.inner.borrow_mut();
        let _ = prune_subs_map(&mut inner.subs);
        inner.subs.len()
    }
}

impl<K, V> KeyedSelectorHub<K, V, SinglethreadEngine>
where
    K: Ord + Clone + 'static,
    V: Clone + PartialEq + 'static,
{
    /// 从上游 `source` 拉取最新 `Dict<K, V>`，通过 `OrdMap::diff` 仅更新发生变化的活跃订阅 key，
    /// 并修剪已 drop 的弱订阅句柄。
    pub fn sync(&self, engine: &mut SinglethreadEngine) -> bool {
        let source = self.inner.borrow().source.clone();
        let current = engine.get(&source);
        let mut inner = self.inner.borrow_mut();
        let mut changed = false;
        match inner.last_snapshot.take() {
            Some(old) => {
                if old != current {
                    changed = true;
                    KeyedDictVar::<K, V, SinglethreadEngine>::dispatch_diff(
                        &old,
                        &current,
                        &mut inner.subs,
                    );
                }
            }
            None => {
                changed = true;
                let mut dead_keys: Vec<K> = Vec::new();
                for (k, list) in inner.subs.iter_mut() {
                    let val = current.get(k).cloned();
                    list.retain(|w| w.set_if_changed(val.clone()).is_some());
                    if list.is_empty() {
                        dead_keys.push(k.clone());
                    }
                }
                for k in dead_keys {
                    inner.subs.remove(&k);
                }
            }
        }
        inner.last_snapshot = Some(current);
        if inner.subs.len() >= inner.next_prune_at {
            let _ = prune_subs_map(&mut inner.subs);
            inner.next_prune_at = (inner.subs.len() * 2).max(64);
        }
        changed
    }
}

#[cfg(test)]
mod test {

    // use imbl::ordmap;
    use crate::im_rc::ordmap;

    use crate::singlethread::Var;

    use super::*;
    #[test]
    fn with_anchor() {
        let mut engine = crate::singlethread::Engine::new();
        let mut dict = Dict::new();
        let a = Var::new(dict.clone());

        dict.insert("a".to_string(), 1);
        dict.insert("b".to_string(), 23);
        dict.insert("c".to_string(), 5);
        dict.insert("d".to_string(), 24);
        a.set(dict.clone());

        let var_1 = Var::new("b");
        let anchor1 = var_1.watch();
        let filtered = a.watch().filter_map_with_anchor(10, &anchor1, |aa, k, v| {
            debug!("k={} a={}", k, aa);
            if k != aa { Some(*v) } else { None }
        });

        let expected = ordmap! {"a".to_string()=>1, "c".to_string()=>5,"d".to_string()=>24};
        assert_eq!(engine.get(&filtered), expected);

        var_1.set("c");
        let expected1 = ordmap! {"a".to_string()=>1, "b".to_string()=>23,"d".to_string()=>24};

        assert_eq!(engine.get(&filtered), expected1);

        let sum = filtered.map(|d| d.values().sum::<i32>());
        assert_eq!(engine.get(&sum), 1 + 23 + 24);

        // ─────────────────────────────────────────────────────────────────────────────

        let mut dict = Dict::<String, i32>::new();
        let a = Var::new(dict.clone());
        let var_1 = Var::new("b");
        let anchor1 = var_1.watch();
        let filtered = a.watch().filter_map_with_anchor(8, &anchor1, |aa, k, v| {
            debug!("k={} a={}", k, aa);
            if k != aa { Some(*v) } else { None }
        });

        let sum = filtered.map(|d| d.values().sum::<i32>());
        assert_eq!(engine.get(&sum), 0);

        dict.insert("a".to_string(), 1);
        a.set(dict.clone());
        assert_eq!(engine.get(&sum), 1);

        dict.insert("a".to_string(), 2);
        a.set(dict.clone());
        assert_eq!(engine.get(&sum), 2);

        dict.remove("a");
        a.set(dict.clone());
        assert_eq!(engine.get(&sum), 0);

        dict.insert("b".to_string(), 3);
        a.set(dict.clone());
        assert_eq!(engine.get(&sum), 0);

        var_1.set("c");
        assert_eq!(engine.get(&sum), 3);

        dict.insert("c".to_string(), 4);
        a.set(dict.clone());
        assert_eq!(engine.get(&sum), 3);

        var_1.set("d");
        assert_eq!(engine.get(&sum), 7);
    }

    #[test]
    fn test_filter() {
        let mut engine = crate::singlethread::Engine::new();
        let mut dict = Dict::new();
        let a = crate::expert::Var::new(dict.clone());
        let b = a.watch().filter(0, |_, n| *n > 10);
        let b_out = engine.get(&b);
        assert_eq!(0, b_out.len());

        dict.insert("a".to_string(), 1);
        dict.insert("b".to_string(), 23);
        dict.insert("c".to_string(), 5);
        dict.insert("d".to_string(), 24);
        a.set(dict.clone());
        let b_out = engine.get(&b);
        assert_eq!(2, b_out.len());
        assert_eq!(Some(&23), b_out.get("b"));
        assert_eq!(Some(&24), b_out.get("d"));

        dict.insert("a".to_string(), 25);
        dict.insert("b".to_string(), 5);
        dict.remove("d");
        dict.insert("e".to_string(), 50);
        a.set(dict.clone());
        let b_out = engine.get(&b);
        assert_eq!(2, b_out.len());
        assert_eq!(Some(&25), b_out.get("a"));
        assert_eq!(Some(&50), b_out.get("e"));
    }

    #[test]
    fn test_map() {
        let mut engine = crate::singlethread::Engine::new();
        let mut dict = Dict::new();
        let a = crate::expert::Var::new(dict.clone());
        let b = a.watch().map_(4, |_, n| *n + 1);
        let b_out = engine.get(&b);
        assert_eq!(0, b_out.len());

        dict.insert("a".to_string(), 1);
        dict.insert("b".to_string(), 2);
        dict.insert("c".to_string(), 3);
        dict.insert("d".to_string(), 4);
        a.set(dict.clone());
        let b_out = engine.get(&b);
        assert_eq!(4, b_out.len());
        assert_eq!(Some(&2), b_out.get("a"));
        assert_eq!(Some(&3), b_out.get("b"));
        assert_eq!(Some(&4), b_out.get("c"));
        assert_eq!(Some(&5), b_out.get("d"));

        dict.insert("a".to_string(), 10);
        dict.insert("b".to_string(), 11);
        dict.remove("d");
        dict.insert("e".to_string(), 12);
        a.set(dict.clone());
        let b_out = engine.get(&b);
        assert_eq!(4, b_out.len());
        assert_eq!(Some(&11), b_out.get("a"));
        assert_eq!(Some(&12), b_out.get("b"));
        assert_eq!(Some(&4), b_out.get("c"));
        assert_eq!(Some(&13), b_out.get("e"));
    }
}
