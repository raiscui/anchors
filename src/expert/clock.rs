use std::{cell::RefCell, panic::Location, rc::Rc};

use super::{
    Anchor, AnchorHandle, AnchorInner, DirtyHandle, Engine, OutputContext, Poll, UpdateContext,
    bind_or_verify_dirty_handle,
};

enum PollClockMode<T> {
    Sampler {
        sample: Option<Box<dyn FnMut() -> T>>,
        dirty: bool,
        manual_override: Option<Rc<T>>,
    },
    Manual {
        pending_val: Option<Rc<T>>,
    },
}

struct PollClockShared<T, E: Engine> {
    dirty_handle: Option<E::DirtyHandle>,
    dirty_handle_owner_id: Option<usize>,
    val: Rc<T>,
    mode: PollClockMode<T>,
    pending_dirty: bool,
}

struct PollClockAnchor<T, E: Engine> {
    inner: Rc<RefCell<PollClockShared<T, E>>>,
    val: Rc<T>,
    first_poll: bool,
    location: &'static Location<'static>,
}

/// 仅在被 poll 时采样的时钟 / 帧源：
/// - `tick()` / `advance()` 在节点处于 `ObservedState::Unnecessary` 时仅做 `Ready -> Needed` 传播，
///   不把未观察节点推进 `recalc` FIFO，也不触发 `sample()`；
/// - 消费侧通过 `engine.get(&derived)` 纯 pull 时会因为 `Needed` 状态按需拉取并采样一次；
/// - 若存在 `Observed` / `Necessary` 订阅者，`tick()` / `advance()` 通过 `DirtyHandle` 正常标脏以推动 `stabilize`。
pub struct PollClock<T, E: Engine = crate::singlethread::Engine> {
    inner: Rc<RefCell<PollClockShared<T, E>>>,
    anchor: Rc<RefCell<Option<Anchor<T, E>>>>,
}

impl<T, E: Engine> Clone for PollClock<T, E> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
            anchor: self.anchor.clone(),
        }
    }
}

impl<T: PartialEq + 'static, E: Engine> PollClock<T, E> {
    #[track_caller]
    pub fn new(initial: T, sample: impl FnMut() -> T + 'static) -> Self {
        Self::from_sampler(initial, sample)
    }

    #[track_caller]
    pub fn from_sampler(initial: T, sample: impl FnMut() -> T + 'static) -> Self {
        let inner = Rc::new(RefCell::new(PollClockShared {
            dirty_handle: None,
            dirty_handle_owner_id: None,
            val: Rc::new(initial),
            mode: PollClockMode::Sampler {
                sample: Some(Box::new(sample)),
                dirty: false,
                manual_override: None,
            },
            pending_dirty: false,
        }));
        Self {
            inner,
            anchor: Rc::new(RefCell::new(None)),
        }
    }

    #[track_caller]
    pub fn manual(initial: T) -> Self {
        let inner = Rc::new(RefCell::new(PollClockShared {
            dirty_handle: None,
            dirty_handle_owner_id: None,
            val: Rc::new(initial),
            mode: PollClockMode::Manual { pending_val: None },
            pending_dirty: false,
        }));
        Self {
            inner,
            anchor: Rc::new(RefCell::new(None)),
        }
    }

    #[track_caller]
    fn ensure_mounted(&self) -> Anchor<T, E> {
        let mut cell = self.anchor.borrow_mut();
        if let Some(a) = &*cell {
            return a.clone();
        }
        let val = self.inner.borrow().val.clone();
        let anchor = E::mount(PollClockAnchor {
            inner: self.inner.clone(),
            val,
            first_poll: true,
            location: Location::caller(),
        });
        if let Some(handle) = <E as Engine>::fallback_dirty_handle(anchor.token()) {
            let mut inner_mut = self.inner.borrow_mut();
            inner_mut.dirty_handle_owner_id = handle.owner_id();
            inner_mut.dirty_handle = Some(handle);
        }
        *cell = Some(anchor.clone());
        anchor
    }

    /// 返回当前已知值快照（不会触发采样或调度）。
    pub fn get(&self) -> Rc<T> {
        self.inner.borrow().val.clone()
    }

    /// 订阅该时钟节点。首次调用时才惰性挂载 `PollClockAnchor`。
    #[track_caller]
    pub fn watch(&self) -> Anchor<T, E> {
        self.ensure_mounted()
    }

    /// 推进一次外部时钟滴答（仅标记需要采样，绝不在未 poll 时调用 `sample()`）。
    pub fn tick(&self) {
        let anchor_opt = self.anchor.borrow().clone();
        let Some(anchor) = anchor_opt else {
            let mut inner = self.inner.borrow_mut();
            if let PollClockMode::Sampler { dirty, .. } = &mut inner.mode {
                *dirty = true;
            }
            return;
        };

        let should_notify = {
            let mut inner = self.inner.borrow_mut();
            match &mut inner.mode {
                PollClockMode::Sampler { dirty, .. } => {
                    *dirty = true;
                    true
                }
                PollClockMode::Manual { pending_val } => pending_val.is_some(),
            }
        };
        if !should_notify {
            return;
        }
        self.notify_dirty(&anchor);
    }

    /// 手动推进时钟值。若当前无观察者（`Unnecessary`），仅把自身及未观察父链转为 `Needed`；
    /// 若存在观察者，则通过 `DirtyHandle` 正常标脏。
    pub fn advance(&self, next: T) {
        let anchor_opt = self.anchor.borrow().clone();
        let Some(anchor) = anchor_opt else {
            let mut inner = self.inner.borrow_mut();
            let next_rc = Rc::new(next);
            inner.val = next_rc.clone();
            match &mut inner.mode {
                PollClockMode::Sampler {
                    dirty,
                    manual_override,
                    ..
                } => {
                    *dirty = false;
                    *manual_override = Some(next_rc);
                }
                PollClockMode::Manual { pending_val } => {
                    *pending_val = None;
                }
            }
            return;
        };

        {
            let mut inner = self.inner.borrow_mut();
            let next_rc = Rc::new(next);
            match &mut inner.mode {
                PollClockMode::Sampler {
                    dirty,
                    manual_override,
                    ..
                } => {
                    *dirty = false;
                    *manual_override = Some(next_rc);
                }
                PollClockMode::Manual { pending_val } => {
                    *pending_val = Some(next_rc);
                }
            }
        }
        self.notify_dirty(&anchor);
    }

    fn notify_dirty(&self, anchor: &Anchor<T, E>) {
        let token = anchor.token();
        if <E as Engine>::mark_pull_only_dirty(token) {
            return;
        }
        let mut inner = self.inner.borrow_mut();
        if inner.dirty_handle.is_none()
            && let Some(handle) = <E as Engine>::fallback_dirty_handle(token)
        {
            inner.dirty_handle_owner_id = handle.owner_id();
            inner.dirty_handle = Some(handle);
        }
        if let Some(waker) = &inner.dirty_handle {
            waker.mark_dirty();
            inner.pending_dirty = false;
        } else if <E as Engine>::fallback_mark_dirty(token) {
            inner.pending_dirty = false;
        } else {
            inner.pending_dirty = true;
        }
    }
}

impl<E: Engine, T: PartialEq + 'static> AnchorInner<E> for PollClockAnchor<T, E> {
    type Output = T;

    fn dirty(&mut self, _edge: &<E::AnchorHandle as AnchorHandle>::Token) {}

    fn poll_updated<G: UpdateContext<Engine = E>>(&mut self, ctx: &mut G) -> Poll {
        let is_first = self.first_poll;
        self.first_poll = false;

        enum Action<T> {
            Sample(Box<dyn FnMut() -> T>),
            Manual(Rc<T>),
            None,
        }

        let action = {
            let mut inner = self.inner.borrow_mut();
            let PollClockShared {
                dirty_handle,
                dirty_handle_owner_id,
                ..
            } = &mut *inner;
            bind_or_verify_dirty_handle::<E, G>(
                dirty_handle,
                dirty_handle_owner_id,
                ctx,
                "PollClock",
                std::any::type_name::<T>(),
            );
            if inner.pending_dirty {
                if let Some(waker) = &inner.dirty_handle {
                    waker.mark_dirty();
                }
                inner.pending_dirty = false;
            }
            match &mut inner.mode {
                PollClockMode::Sampler {
                    sample,
                    dirty,
                    manual_override,
                } => {
                    if let Some(v) = manual_override.take() {
                        *dirty = false;
                        Action::Manual(v)
                    } else if *dirty {
                        *dirty = false;
                        if let Some(s) = sample.take() {
                            Action::Sample(s)
                        } else {
                            Action::None
                        }
                    } else {
                        Action::None
                    }
                }
                PollClockMode::Manual { pending_val } => {
                    if let Some(v) = pending_val.take() {
                        Action::Manual(v)
                    } else {
                        Action::None
                    }
                }
            }
        };

        let next_rc = match action {
            Action::Sample(mut sampler) => {
                let sampled = sampler();
                let mut inner = self.inner.borrow_mut();
                if let PollClockMode::Sampler { sample, .. } = &mut inner.mode {
                    *sample = Some(sampler);
                }
                Some(Rc::new(sampled))
            }
            Action::Manual(v) => Some(v),
            Action::None => None,
        };

        if let Some(next_rc) = next_rc {
            let changed = *next_rc != *self.val;
            if changed {
                self.val = next_rc.clone();
                self.inner.borrow_mut().val = next_rc;
                return Poll::Updated;
            }
        }

        if is_first {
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
        &self.val
    }

    fn debug_location(&self) -> Option<(&'static str, &'static Location<'static>)> {
        Some(("PollClock", self.location))
    }
}
