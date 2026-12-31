use std::cell::RefCell;
use std::hash::Hash;

use emg_hasher::std::HashMap;

use crate::expert::{Anchor, Engine as EngineTrait};
use crate::singlethread::Engine;

/// 锚身份缓存（收拢 `anchor-identity-handle-held-pattern.md` 模式）：
/// - 按业务语义键 `K` 持有 `Anchor<V, E>` 强句柄；
/// - `get_or_mount` 在调用 `mount()` 前释放内部 `RefCell` 借用，支持嵌套 `KeyedMemo` 挂载而不触发 `BorrowMutError`。
pub struct KeyedMemo<K, V, E: EngineTrait = Engine> {
    entries: RefCell<HashMap<K, Anchor<V, E>>>,
}

impl<K, V, E: EngineTrait> Default for KeyedMemo<K, V, E>
where
    K: Eq + Hash,
{
    fn default() -> Self {
        Self::new()
    }
}

impl<K, V, E: EngineTrait> KeyedMemo<K, V, E>
where
    K: Eq + Hash,
{
    pub fn new() -> Self {
        Self {
            entries: RefCell::new(HashMap::default()),
        }
    }

    /// 若 `key` 已存在则返回缓存的 `Anchor`；否则释放 `RefCell` 借用后调用 `mount()` 并写入缓存。
    pub fn get_or_mount(&self, key: K, mount: impl FnOnce() -> Anchor<V, E>) -> Anchor<V, E> {
        if let Some(existing) = self.entries.borrow().get(&key) {
            return existing.clone();
        }
        let mounted = mount();
        let mut entries = self.entries.borrow_mut();
        entries.entry(key).or_insert(mounted).clone()
    }

    pub fn get(&self, key: &K) -> Option<Anchor<V, E>> {
        self.entries.borrow().get(key).cloned()
    }

    pub fn remove(&self, key: &K) -> Option<Anchor<V, E>> {
        self.entries.borrow_mut().remove(key)
    }

    pub fn retain(&self, f: impl FnMut(&K, &mut Anchor<V, E>) -> bool) {
        self.entries.borrow_mut().retain(f);
    }

    pub fn clear(&self) {
        self.entries.borrow_mut().clear();
    }

    pub fn len(&self) -> usize {
        self.entries.borrow().len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.borrow().is_empty()
    }
}
