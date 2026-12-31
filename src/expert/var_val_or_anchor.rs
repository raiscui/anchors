/*
 * @Author: Rais
 * @Date: 2023-03-23 10:44:30
 * @LastEditTime: 2026-01-15 14:37:14
 * @LastEditors: Rais
 * @Description:
 */
mod external_impl;
use tracing::{debug, error, trace};

use super::{
    Anchor, AnchorHandle, AnchorInner, DirtyHandle, Engine, OutputContext, Poll, UpdateContext,
    Var, bind_or_verify_dirty_handle,
};

use std::{cell::RefCell, fmt::Debug};
use std::{fmt::Display, rc::Rc};
#[cfg(debug_assertions)]
use std::sync::OnceLock;

#[cfg(debug_assertions)]
#[inline]
fn debug_scene_ctx_ptr_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| emg_debug_env::bool_lenient("EMG_DEBUG_SCENE_CTX_PTR"))
}

/// An Anchor type for values that are mutated by calling a setter function from outside of the Anchors recomputation graph.
struct VarEitherAnchor<T, E: Engine> {
    inner: Rc<RefCell<VarEAShared<T, E>>>,
    val: Rc<ValOrAnchor<T, E>>,
    /// 记录当前已向引擎 `ctx.request(..., true)` 过的子 Anchor：
    /// - 仅在 `ctx.request` / `ctx.unrequest` 实际发生时同步维护；
    /// - 即使在 `Pending` 或重入 `set()` 打断 `self.val` 提交时，下一次 poll 仍能准确 `unrequest`。
    active_requested_anchor: Option<Anchor<T, E>>,
}

#[derive(Clone)]
struct VarEAShared<T, E: Engine> {
    dirty_handle: Option<E::DirtyHandle>,
    dirty_handle_owner_id: Option<usize>,
    val: Rc<ValOrAnchor<T, E>>,
    output_stale: bool,
    ////////////////////////////////////////////////////////////////////////////////
    // 延迟补偿：记录“set 发生但未能入队 dirty”的情况
    ////////////////////////////////////////////////////////////////////////////////
    pending_dirty: bool,
}

impl<T: Debug, E: Engine> Debug for VarEAShared<T, E>
where
    E::DirtyHandle: Debug,
    <E as Engine>::AnchorHandle: std::fmt::Debug,
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VarShared")
            .field("dirty_handle", &self.dirty_handle)
            .field("dirty_handle_owner_id", &self.dirty_handle_owner_id)
            .field("val", &self.val)
            .field("value_changed", &self.output_stale)
            .field("pending_dirty", &self.pending_dirty)
            .finish()
    }
}

/// A setter that can update values inside an associated `VarAnchor`.
pub struct VarVOA<T, E: Engine> {
    inner: Rc<RefCell<VarEAShared<T, E>>>,
    ////////////////////////////////////////////////////////////////////////////////
    // 惰性 mount: anchor(VarEitherAnchor 代理)推迟到首次 set/watch 时才创建。
    //
    // 背景(2026-09-02 topo mount 时机重构战役):
    // - n400 直方图实测 91% 的 VarVOA 出生即 Val, 且相当一部分从未被 set/watch,
    //   构造期无条件 mount 的 VarEitherAnchor 是纯浪费的常驻节点;
    // - mount 与 topo slot 身份无耦合(E::mount = slotmap insert, 不入队不传播),
    //   推迟安全的充要条件是避开活跃的 inner 借用窗口(见 set 的顺序约束)。
    //
    // 设计:
    // - Rc<RefCell<Option<Anchor>>> 共享: 同一 VarVOA 的所有 clone 看到同一份 anchor,
    //   防止"各自 mount"分叉出多个代理节点;
    // - Val-at-birth 不 mount: 从未被 set/watch 的 VarVOA 零节点成本;
    // - Anchor-at-birth 保持立即 mount(它携带真实依赖, 推迟无收益)。
    ////////////////////////////////////////////////////////////////////////////////
    anchor: Rc<RefCell<Option<Anchor<T, E>>>>,
}

impl<T: 'static, E: Engine> VarVOA<T, E> {
    /// 惰性 mount: 若代理 anchor 尚未创建, 则在当前时机 mount VarEitherAnchor。
    ///
    /// 调用约束: 调用方不得持有 `self.inner` 的活跃借用(本函数会 borrow/borrow_mut inner)。
    fn ensure_mounted(&self) -> Anchor<T, E> {
        let mut cell = self.anchor.borrow_mut();
        if let Some(a) = &*cell {
            return a.clone();
        }
        let val = self.inner.borrow().val.clone();
        let anchor = E::mount(VarEitherAnchor {
            inner: self.inner.clone(),
            val,
            active_requested_anchor: None,
        });
        if let Some(handle) = <E as Engine>::fallback_dirty_handle(anchor.token()) {
            let mut inner_mut = self.inner.borrow_mut();
            inner_mut.dirty_handle_owner_id = handle.owner_id();
            inner_mut.dirty_handle = Some(handle);
        }
        *cell = Some(anchor.clone());
        anchor
    }
}

impl<T, E: Engine> Eq for VarVOA<T, E> {}
impl<T, E: Engine> PartialEq for VarVOA<T, E> {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.inner, &other.inner) && *self.anchor.borrow() == *other.anchor.borrow()
    }
}
impl<T: Debug + 'static> Debug for VarVOA<T, crate::singlethread::Engine> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_fmt(format_args!("Var({:?}) ", &*self.get()))
    }
}
impl<T: Display + 'static, E: Engine> Display for VarVOA<T, E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_fmt(format_args!("Var({}) ", &*self.get()))
    }
}

impl<T, E: Engine> Clone for VarVOA<T, E> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
            anchor: self.anchor.clone(),
        }
    }
}

pub fn voa<T, X: Into<T>, E: Engine>(x: X) -> ValOrAnchor<T, E> {
    ValOrAnchor::Val(x.into())
}

pub enum ValOrAnchor<T, E: Engine> {
    Val(T),
    Anchor(Anchor<T, E>),
}

impl<T, E: Engine> ValOrAnchor<T, E> {
    pub fn new_val(v: T) -> Self {
        Self::Val(v)
    }
}

impl<T: Default, E: Engine> Default for ValOrAnchor<T, E> {
    fn default() -> Self {
        Self::Val(T::default())
    }
}

impl<T: Eq, E: Engine> Eq for ValOrAnchor<T, E> {}

impl<T: PartialEq, E: Engine> PartialEq for ValOrAnchor<T, E> {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Val(l0), Self::Val(r0)) => l0 == r0,
            (Self::Anchor(l0), Self::Anchor(r0)) => l0 == r0,
            _ => false,
        }
    }
}

impl<T: PartialEq, E: Engine> PartialEq<T> for ValOrAnchor<T, E> {
    fn eq(&self, other: &T) -> bool {
        match self {
            ValOrAnchor::Val(v) => v == other,
            ValOrAnchor::Anchor(_) => false,
        }
    }
}

impl<T: PartialEq, E: Engine> PartialEq<Anchor<T, E>> for ValOrAnchor<T, E> {
    fn eq(&self, other: &Anchor<T, E>) -> bool {
        match self {
            ValOrAnchor::Val(_) => false,
            ValOrAnchor::Anchor(an) => an == other,
        }
    }
}
//@ ops ─────────────────────────────────────────────────────────────────────────────

impl<T: std::ops::Sub<Output = T>, E: Engine> core::ops::Sub<T> for ValOrAnchor<T, E> {
    type Output = Self;

    fn sub(self, rhs: T) -> Self::Output {
        match self {
            ValOrAnchor::Val(v) => ValOrAnchor::Val(v - rhs),
            ValOrAnchor::Anchor(_) => panic!("ValOrAnchor::Anchor sub not allowed"),
        }
    }
}

impl<T: std::ops::Add<Output = T>, E: Engine> core::ops::Add<T> for ValOrAnchor<T, E> {
    type Output = Self;

    fn add(self, rhs: T) -> Self::Output {
        match self {
            ValOrAnchor::Val(v) => ValOrAnchor::Val(v + rhs),
            ValOrAnchor::Anchor(_) => panic!("ValOrAnchor::Anchor add not allowed"),
        }
    }
}

impl<T, E: Engine> core::ops::AddAssign<T> for ValOrAnchor<T, E>
where
    T: core::ops::AddAssign<T>,
{
    fn add_assign(&mut self, rhs: T) {
        match self {
            ValOrAnchor::Val(t) => *t += rhs,
            ValOrAnchor::Anchor(_) => panic!("ValOrAnchor::Anchor add_assign not allowed"),
        }
    }
}
impl<T, E: Engine> core::ops::SubAssign<T> for ValOrAnchor<T, E>
where
    T: core::ops::SubAssign<T>,
{
    fn sub_assign(&mut self, rhs: T) {
        match self {
            ValOrAnchor::Val(t) => *t -= rhs,
            ValOrAnchor::Anchor(_) => panic!("ValOrAnchor::Anchor sub_assign not allowed"),
        }
    }
}

pub fn force_op<T, E: Engine>(voa: ValOrAnchor<T, E>) -> ForceOpVOA<T, E> {
    ForceOpVOA(voa)
}

pub struct ForceOpVOA<T, E: Engine>(ValOrAnchor<T, E>);

impl<T: std::ops::Sub<Output = T> + std::clone::Clone + std::cmp::PartialEq + 'static, E: Engine>
    core::ops::Sub<T> for ForceOpVOA<T, E>
{
    type Output = ValOrAnchor<T, E>;

    fn sub(self, rhs: T) -> Self::Output {
        match self.0 {
            ValOrAnchor::Val(v) => ValOrAnchor::Val(v - rhs),
            ValOrAnchor::Anchor(an) => {
                ValOrAnchor::Anchor(an.map(move |x| x.clone() - rhs.clone()))
            }
        }
    }
}

impl<T: std::ops::Add<Output = T> + std::clone::Clone + std::cmp::PartialEq + 'static, E: Engine>
    core::ops::Add<T> for ForceOpVOA<T, E>
{
    type Output = ValOrAnchor<T, E>;

    fn add(self, rhs: T) -> Self::Output {
        match self.0 {
            ValOrAnchor::Val(v) => ValOrAnchor::Val(v + rhs),
            ValOrAnchor::Anchor(an) => {
                ValOrAnchor::Anchor(an.map(move |x| x.clone() + rhs.clone()))
            }
        }
    }
}

impl<T, E: Engine> core::ops::AddAssign<T> for ForceOpVOA<T, E>
where
    T: core::ops::AddAssign<T>
        + std::cmp::PartialEq
        + Clone
        + std::ops::Add<T, Output = T>
        + 'static,
{
    fn add_assign(&mut self, rhs: T) {
        match &mut self.0 {
            ValOrAnchor::Val(t) => {
                *t += rhs;
            }
            ValOrAnchor::Anchor(an) => {
                *an = an.map(move |x| x.clone() + rhs.clone());
            }
        };
    }
}
impl<T, E: Engine> core::ops::SubAssign<T> for ForceOpVOA<T, E>
where
    T: core::ops::SubAssign<T>
        + std::cmp::PartialEq
        + Clone
        + std::ops::Sub<T, Output = T>
        + 'static,
{
    fn sub_assign(&mut self, rhs: T) {
        match &mut self.0 {
            ValOrAnchor::Val(t) => *t -= rhs,
            ValOrAnchor::Anchor(an) => {
                *an = an.map(move |x| x.clone() - rhs.clone());
            }
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────

impl<T: Clone, E: Engine> Clone for ValOrAnchor<T, E> {
    fn clone(&self) -> Self {
        match self {
            Self::Val(arg0) => Self::Val(arg0.clone()),
            Self::Anchor(arg0) => Self::Anchor(arg0.clone()),
        }
    }
}

impl<T, E: Engine> ValOrAnchor<T, E> {
    /// Returns `true` if the either anchor is [`Val`].
    ///
    /// [`Val`]: EitherAnchor::Val
    #[must_use]
    pub fn is_val(&self) -> bool {
        matches!(self, Self::Val(..))
    }

    #[must_use]
    pub fn as_anchor(&self) -> Option<&Anchor<T, E>> {
        if let Self::Anchor(v) = self {
            Some(v)
        } else {
            None
        }
    }

    #[must_use]
    pub fn as_val(&self) -> Option<&T> {
        if let Self::Val(v) = self {
            Some(v)
        } else {
            None
        }
    }

    pub fn try_into_val(self) -> Result<T, Self> {
        if let Self::Val(v) = self {
            Ok(v)
        } else {
            Err(self)
        }
    }

    pub fn try_into_anchor(self) -> Result<Anchor<T, E>, Self> {
        if let Self::Anchor(v) = self {
            Ok(v)
        } else {
            Err(self)
        }
    }
}

impl<T: Debug, E: Engine> Debug for ValOrAnchor<T, E>
where
    <E as Engine>::AnchorHandle: std::fmt::Debug,
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Val(arg0) => f.debug_tuple("EitherAnchor::Val").field(arg0).finish(),
            Self::Anchor(arg0) => f.debug_tuple("EitherAnchor::Anchor").field(arg0).finish(),
        }
    }
}

impl<T: Display, E: Engine> Display for ValOrAnchor<T, E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Val(arg0) => f.write_fmt(format_args!("Val({})", arg0)),
            Self::Anchor(_arg0) => {
                f.write_fmt(format_args!("Anchor<{}>", std::any::type_name::<T>()))
            }
        }
    }
}

pub auto trait NotAnchorOrEA {}
impl<T, E: Engine + ?Sized> !NotAnchorOrEA for Anchor<T, E> {}
impl<T, E> !NotAnchorOrEA for ValOrAnchor<T, E> {}

// impl<T, X, E: Engine> From<X> for ValOrAnchor<T, E>
// where
//     T: NotAnchorOrEA,
//     X: Into<T> + NotAnchorOrEA,
// {
//     fn from(value: X) -> Self {
//         Self::Val(value.into())
//     }
// }
impl<T, E: Engine> From<T> for ValOrAnchor<T, E> {
    fn from(value: T) -> Self {
        Self::Val(value)
    }
}

impl<T, E: Engine> From<Anchor<T, E>> for ValOrAnchor<T, E> {
    fn from(value: Anchor<T, E>) -> Self {
        Self::Anchor(value)
    }
}

pub trait CastFromValOrAnchor<T>: Sized {
    fn cast_from(value: T) -> Self;
}
pub trait CastIntoValOrAnchor<T, E: Engine>: Sized {
    fn cast_into(self) -> ValOrAnchor<T, E>;
}
impl<W, T, E: Engine> CastIntoValOrAnchor<T, E> for W
where
    ValOrAnchor<T, E>: CastFromValOrAnchor<W>,
{
    #[inline]
    fn cast_into(self) -> ValOrAnchor<T, E> {
        ValOrAnchor::<T, E>::cast_from(self)
    }
}

impl<T, X, E: Engine> CastFromValOrAnchor<VarVOA<X, E>> for ValOrAnchor<T, E>
where
    X: Into<T> + Clone + 'static,
    T: PartialEq + 'static,
{
    fn cast_from(value: VarVOA<X, E>) -> Self {
        ValOrAnchor::Anchor(value.watch().map(|x| x.clone().into()))
    }
}
impl<T, X, E: Engine> CastFromValOrAnchor<Var<X, E>> for ValOrAnchor<T, E>
where
    X: Into<T> + Clone + 'static,
    T: PartialEq + 'static,
{
    fn cast_from(value: Var<X, E>) -> Self {
        ValOrAnchor::Anchor(value.watch().map(|x| x.clone().into()))
    }
}
impl<T, X, E: Engine> CastFromValOrAnchor<Anchor<X, E>> for ValOrAnchor<T, E>
where
    X: Into<T> + Clone + 'static,
    T: PartialEq + 'static,
{
    fn cast_from(value: Anchor<X, E>) -> Self {
        ValOrAnchor::Anchor(value.map(|x| x.clone().into()))
    }
}

impl<E: Engine, X, T> CastFromValOrAnchor<ValOrAnchor<X, E>> for ValOrAnchor<T, E>
where
    T: 'static + PartialEq,
    X: Into<T> + Clone + 'static,
{
    fn cast_from(value: ValOrAnchor<X, E>) -> Self {
        match value {
            ValOrAnchor::Val(v) => ValOrAnchor::Val(v.into()),
            ValOrAnchor::Anchor(av) => ValOrAnchor::Anchor(av.map(|x| x.clone().into())),
        }
    }
}

// default impl<T, X, E: Engine> FromValOrAnchor<ValOrAnchor<X, E>> for ValOrAnchor<T, E>
// where
//     T: NotAnchorOrEA + std::cmp::PartialEq + 'static,
//     X: NotAnchorOrEA + std::cmp::PartialEq + Into<T> + Clone + 'static,
// {
//     fn from_voa(value: ValOrAnchor<X, E>) -> Self {
//         println!(" use map");
//         match value {
//             ValOrAnchor::Val(x) => ValOrAnchor::Val(x.into()),
//             ValOrAnchor::Anchor(ax) => ValOrAnchor::Anchor(ax.map(|x| x.clone().into())),
//         }
//     }
// }

#[cfg(test)]
mod voa {
    use crate::{
        expert::CastIntoValOrAnchor,
        singlethread::{Engine, ValOrAnchor, Var},
    };

    #[test]
    fn test_into() {
        let _engine = Engine::new();
        let x = Var::new(1i32);
        let xw = x.watch();
        // let a = ValOrAnchor::Val(1i32);
        let n = 1i32;
        let _nn: i64 = n.into();

        let b: ValOrAnchor<i64> = xw.cast_into();
        // let b: ValOrAnchor<i64> = n.into();
        // let x = 1i32;
        // let y: i64 = x.into();
        // println!("y {:?}", y);
        println!("b {:?}", b);
    }
}

impl<T: 'static, E: Engine> VarVOA<T, E> {
    /// Creates a new Var
    pub fn new(val: impl Into<ValOrAnchor<T, E>>) -> VarVOA<T, E> {
        let val: Rc<ValOrAnchor<T, E>> = Rc::new(val.into());
        let inner = Rc::new(RefCell::new(VarEAShared {
            dirty_handle: None,
            dirty_handle_owner_id: None,
            val: val.clone(),
            output_stale: true,
            pending_dirty: false,
        }));
        ////////////////////////////////////////////////////////////////////////////////
        // 惰性 mount: Val-at-birth 不立即创建代理 anchor。
        //
        // - Anchor 分支保持立即 mount(它有真实依赖要建立);
        // - Val 分支推迟到 set/watch 的 ensure_mounted。
        ////////////////////////////////////////////////////////////////////////////////
        let anchor_cell = match &*val {
            ValOrAnchor::Val(_) => Rc::new(RefCell::new(None)),
            ValOrAnchor::Anchor(_) => {
                let cell = Rc::new(RefCell::new(None));
                let this = VarVOA {
                    inner: inner.clone(),
                    anchor: cell.clone(),
                };
                this.ensure_mounted();
                cell
            }
        };
        VarVOA {
            inner,
            anchor: anchor_cell,
        }
    }

    /// Updates the value inside the VarAnchor, and indicates to the recomputation graph that
    /// the value has changed.
    pub fn set(&self, val: impl Into<ValOrAnchor<T, E>>) {
        ////////////////////////////////////////////////////////////////////////////////
        // 惰性 mount(T5): 未 mount 时 set 走纯数据面 — 不物化响应面(与 Var::set 同构)。
        //
        // - 无消费者(anchor 未创建 ⇔ 从未被 watch)时, mark_dirty 没有可唤醒的对象,
        //   mount 出来的节点纯属浪费(set-only VarVOA 零节点的依据);
        // - 值累积在 inner.val; 未来首次 watch 时 ensure_mounted 用最新值构造
        //   VarEitherAnchor, 消费者首次 poll 即读到最新值;
        // - 已 mount 后的 set 走下方原路径(mark_dirty 通知既有消费者)。
        ////////////////////////////////////////////////////////////////////////////////
        if self.anchor.borrow().is_none() {
            let mut inner = self.inner.borrow_mut();
            inner.val = Rc::new(val.into());
            return;
        }
        ////////////////////////////////////////////////////////////////////////////////
        // 惰性 mount(T1): set 前先确保代理已 mount(mark_dirty 依赖 anchor token)。
        //
        // ⚠️ 顺序约束(防 RefCell 双借 panic): ensure_mounted 必须在 inner.borrow_mut()
        //    之前调用 — 它内部会读 inner.val 构造 VarEitherAnchor。
        //    实测教训: gtree shaper(css_values)会在 shaping 期间对 Val-born VarVOA set,
        //    若 ensure_mounted 落在 borrow_mut 窗口内, 此处会 "already mutably borrowed"
        //    panic, 且发生在 objc 回调等不可 unwind 边界时直接 abort。
        ////////////////////////////////////////////////////////////////////////////////
        let anchor = self.ensure_mounted();
        let mut inner = self.inner.borrow_mut();
        inner.val = Rc::new(val.into());
        // if let None = &inner.dirty_handle {
        //     debug!( "===inner.dirty_handle None");
        // }
        // debug!("set0");

        ////////////////////////////////////////////////////////////////////////////////
        // 优先尝试在 set 阶段建立 dirty_handle,避免持续走“无 handle”路径。
        ////////////////////////////////////////////////////////////////////////////////
        if inner.dirty_handle.is_none() {
            let token = anchor.token();
            if let Some(handle) = <E as Engine>::fallback_dirty_handle(token) {
                inner.dirty_handle_owner_id = handle.owner_id();
                inner.dirty_handle = Some(handle);
            }
        }

        if let Some(waker) = &inner.dirty_handle {
            // debug!( "===mark_dirty()");

            waker.mark_dirty();
            inner.pending_dirty = false;
        } else {
            ////////////////////////////////////////////////////////////////////////////////
            // 兜底：dirty_handle 尚未建立时，仍尝试把自身 token 推入 dirty_marks。
            //
            // 说明：
            // - 这不是“额外 get”，只是入队一个 token；
            // - 若当前 Engine 不支持兜底入队（fallback_mark_dirty=false），才仅打印诊断信息。
            ////////////////////////////////////////////////////////////////////////////////
            let token = anchor.token();
            let queued = <E as Engine>::fallback_mark_dirty(token);

            ////////////////////////////////////////////////////////////////////////////////
            // 补偿：若本次 set 无法入队，记录 pending_dirty，待首次 poll_updated 建立 handle 后补偿入队。
            ////////////////////////////////////////////////////////////////////////////////
            if queued {
                inner.pending_dirty = false;
            } else {
                inner.pending_dirty = true;
                #[cfg(debug_assertions)]
                if debug_scene_ctx_ptr_enabled() {
                    let thread_id = std::thread::current().id();
                    let engine_inited = <E as Engine>::is_engine_initialized();
                    eprintln!(
                        "[anchors][var_voa] dirty_handle missing type={} val_ptr={:p} thread={:?} engine_inited={}",
                        std::any::type_name::<T>(),
                        Rc::as_ptr(&inner.val),
                        thread_id,
                        engine_inited
                    );
                }
            }
        }
        // debug!("set2");

        inner.output_stale = true;
    }

    /// 仅当新值与当前值不等时更新并标脏；相等时完全 no-op（不触发 ensure_mounted / mark_dirty / output_stale）。
    pub fn set_if_changed(&self, val: impl Into<ValOrAnchor<T, E>>) -> bool
    where
        T: PartialEq,
    {
        let val = val.into();
        if *self.inner.borrow().val == val {
            return false;
        }
        self.set(val);
        true
    }

    /// Retrieves the last value set
    pub fn get(&self) -> Rc<ValOrAnchor<T, E>> {
        self.inner.borrow().val.clone()
    }

    pub fn watch(&self) -> Anchor<T, E> {
        // 惰性 mount: watch 时确保代理已 mount, 返回共享 anchor。
        self.ensure_mounted()
    }

    ////////////////////////////////////////////////////////////////////////////////
    // 动态性判据(S2 战役): anchor 未 mount ⇔ 该 VOA 处于 Val 且从未被
    // set/watch — 管线可据此走"常量折叠"分支(跳过 watch 链建链)。
    // 语义契约(S2 v0): 走了常量折叠的槽, 运行期 set 不生效(无链可升级);
    // 动态化需求由上层"该项重建"语义承接(S2.2)。
    ////////////////////////////////////////////////////////////////////////////////
    pub fn is_dynamic(&self) -> bool {
        self.anchor.borrow().is_some()
    }
}

impl<E: Engine, T: 'static> AnchorInner<E> for VarEitherAnchor<T, E> {
    type Output = T;
    fn dirty(&mut self, edge: &<E::AnchorHandle as AnchorHandle>::Token) {
        // println!("dirty...");
        let mut inner = self.inner.borrow_mut();

        // inner.output_stale = true;
        // return;
        if inner.output_stale {
            return;
        }
        if let ValOrAnchor::<T, E>::Anchor(an) = &*inner.val {
            if &an.token() == edge {
                inner.output_stale = true;
            }
        } else {
            //NOTE is val
            error!(
                target:"anchors",
                "dirty,  edge: {:?},  ,type: {:?}",
                edge,
                std::any::type_name::<T>(),
            );
        };
    }

    fn poll_updated<G: UpdateContext<Engine = E>>(&mut self, ctx: &mut G) -> Poll {
        trace!("poll_updated");
        let mut inner = self.inner.borrow_mut();

        if inner.output_stale {
            ////////////////////////////////////////////////////////////////////////////////
            // 收口语义:
            // - dirty_handle 只在首次 poll 时绑定到当前 engine；
            // - 若后续 poll 发生在另一份 engine 上,直接 panic；
            // - 不再为“跨 engine 漂移”付出每次 poll 都重绑的常态成本。
            ////////////////////////////////////////////////////////////////////////////////
            let VarEAShared {
                dirty_handle,
                dirty_handle_owner_id,
                ..
            } = &mut *inner;
            bind_or_verify_dirty_handle::<E, G>(
                dirty_handle,
                dirty_handle_owner_id,
                ctx,
                "VarVOA",
                std::any::type_name::<T>(),
            );
            if inner.pending_dirty {
                if let Some(waker) = &inner.dirty_handle {
                    waker.mark_dirty();
                }
                inner.pending_dirty = false;
            }
            let target_val = Rc::clone(&inner.val);
            // B8: 在调用 ctx.request/unrequest 前释放 inner 借用，避免回调或
            // update_necessary_children -> dirty 重入访问 VarVOA 触发 BorrowMutError。
            drop(inner);

            debug!("a0");
            let prev_req = self.active_requested_anchor.take();
            let mut force_unchanged_no_clone = false;
            let mut rollback_to_old = false;
            let poll = match &*target_val {
                ValOrAnchor::Val(_) => {
                    debug!("a1/a3");
                    if let Some(old_a) = prev_req {
                        ctx.unrequest(&old_a);
                    }
                    if Rc::ptr_eq(&self.val, &target_val) {
                        force_unchanged_no_clone = true;
                        Poll::Unchanged
                    } else {
                        Poll::Updated
                    }
                }
                ValOrAnchor::Anchor(new_a) => {
                    debug!("a2/a4");
                    if let Some(old_a) = prev_req {
                        if &old_a != new_a {
                            ctx.unrequest(&old_a);
                        }
                    }
                    self.active_requested_anchor = Some(new_a.clone());
                    match ctx.request(new_a, true) {
                        Poll::PendingInvalidToken => {
                            self.active_requested_anchor = None;
                            match &*self.val {
                                ValOrAnchor::Anchor(old_anchor) if old_anchor == new_a => {
                                    ////////////////////////////////////////////////////////////////////////////////
                                    // 当前生效 Anchor 自身已失效：无可回退值，直接向上传递 PendingInvalidToken。
                                    ////////////////////////////////////////////////////////////////////////////////
                                    Poll::PendingInvalidToken
                                }
                                ValOrAnchor::Anchor(old_anchor) => {
                                    ////////////////////////////////////////////////////////////////////////////////
                                    // 新 Anchor 已失效：回退到旧 Anchor，并恢复依赖边。
                                    ////////////////////////////////////////////////////////////////////////////////
                                    rollback_to_old = true;
                                    self.active_requested_anchor = Some(old_anchor.clone());
                                    match ctx.request(old_anchor, true) {
                                        Poll::PendingInvalidToken => {
                                            self.active_requested_anchor = None;
                                            Poll::PendingInvalidToken
                                        }
                                        Poll::Unchanged => {
                                            force_unchanged_no_clone = true;
                                            Poll::Unchanged
                                        }
                                        up_or_pending => up_or_pending,
                                    }
                                }
                                ValOrAnchor::Val(_) => {
                                    ////////////////////////////////////////////////////////////////////////////////
                                    // `PendingInvalidToken` 不会变 Ready：
                                    // - 这代表“新赋值进来的 Anchor 已经失效/不属于当前引擎”。
                                    // - 若继续返回 Pending，会导致 stabilize 自旋或刷屏。
                                    // - 这里选择回退到旧值（self.val），并返回 Unchanged。
                                    ////////////////////////////////////////////////////////////////////////////////
                                    rollback_to_old = true;
                                    force_unchanged_no_clone = true;
                                    Poll::Unchanged
                                }
                            }
                        }
                        Poll::Unchanged => {
                            if matches!(&*self.val, ValOrAnchor::Anchor(old) if old == new_a) {
                                force_unchanged_no_clone = true;
                            }
                            Poll::Unchanged
                        }
                        other => other,
                    }
                }
            };

            {
                let mut inner = self.inner.borrow_mut();
                let no_concurrent_set = Rc::ptr_eq(&inner.val, &target_val);
                if rollback_to_old && no_concurrent_set {
                    inner.val = Rc::clone(&self.val);
                }
                // 仅在期间未发生新的并发 set() 且未处于 Pending/PendingInvalidToken 时清理 output_stale，
                // 否则保留 stale 以便下一轮消费新值或重新尝试。
                if no_concurrent_set && !poll.is_waiting() && !poll.is_invalid_token() {
                    inner.output_stale = false;
                }
            }

            if poll.is_waiting() {
                debug!("a pending");
                return Poll::Pending;
            }
            if poll.is_invalid_token() {
                debug!("a invalid token pending");
                return Poll::PendingInvalidToken;
            }

            if force_unchanged_no_clone {
                Poll::Unchanged
            } else {
                // NOTE 不能直接反馈 poll, 因为有可能 new anchor 自上次以来并没有变更,但是 anchor是新赋予此VarEitherAnchor 的,
                // NOTE 如果反馈 new anchor unchanged 状态, 下层会不更新 此 VarEitherAnchor 的历史值
                debug!("a up-- val set up");

                if !rollback_to_old {
                    self.val = target_val;
                }

                Poll::Updated
            }
        } else {
            debug!("in update - unchanged");
            let val = Rc::clone(&inner.val);
            drop(inner);

            match &*val {
                ValOrAnchor::Val(_) => {
                    if let Some(old_a) = self.active_requested_anchor.take() {
                        ctx.unrequest(&old_a);
                    }
                    Poll::Unchanged
                }
                ValOrAnchor::Anchor(an) => {
                    if let Some(old_a) = self.active_requested_anchor.take() {
                        if &old_a != an {
                            ctx.unrequest(&old_a);
                        }
                    }
                    self.active_requested_anchor = Some(an.clone());
                    let poll = ctx.request(an, true);
                    if poll.is_invalid_token() {
                        self.active_requested_anchor = None;
                    }
                    poll
                }
            }
        }
    }

    fn output<'slf, 'out, G: OutputContext<'out, Engine = E>>(
        &'slf self,
        ctx: &mut G,
    ) -> &'out Self::Output
    where
        'slf: 'out,
    {
        match &*self.val {
            ValOrAnchor::Val(v) => v,
            ValOrAnchor::Anchor(an) => ctx.get(an),
        }
    }
}

#[cfg(test)]
mod tests {

    #[allow(dead_code)]
    fn tracing_init() {
        use tracing_subscriber::prelude::*;
        // A general-purpose logging layer.
        let fmt_layer = tracing_subscriber::fmt::layer();

        // Build a subscriber that combines the access log and stdout log
        // layers.
        tracing_subscriber::registry()
            .with(fmt_layer)
            .try_init()
            .ok();
    }
    use tracing::debug;

    use crate::{
        expert::{
            Constant,
            ext::MultiAnchor,
            var_val_or_anchor::{ValOrAnchor, VarVOA},
        },
        singlethread::{Engine, Var},
    };


    // ═══════════════════════════════════════════════════════════════════════
    // [plugs VOA 原型验证 PoC] 骨架刀二期成败点(2026-09-15, 支线 __plugs_voa):
    //
    // 验证 emg::Node plugs VOA 化的两个核心问题:
    // - Q1 节点账本: Val-born 不 watch 不 set / 只 set(T5 纯数据面) 是否恒 0 节点;
    //   watch 才 ensure_mounted(+1)。
    // - Q2 升级语义: set-before-watch 的值累积, 首次 watch 构造代理即读最新值;
    //   set-after-watch 走 mark_dirty, 既有消费者重算跟上。
    // ═══════════════════════════════════════════════════════════════════════
    #[test]
    fn plugs_voa_poc_node_ledger_and_upgrade_semantics() {
        let mut engine = Engine::new();
        let base = engine.metrics_snapshot().active_nodes;

        // ── Q1a: Val-born 只 set(T5 纯数据面) — 零节点 ──
        let set_only: Vec<VarVOA<Vec<u32>, Engine>> =
            (0..50).map(|i| VarVOA::new(vec![i])).collect();
        for (i, v) in set_only.iter().enumerate() {
            v.set(vec![i as u32, 99]); // 未 mount: 值累积在 inner.val, 不物化
        }
        let after_set = engine.metrics_snapshot().active_nodes;
        assert_eq!(
            base, after_set,
            "Q1a: 未 watch 的 VOA set 走纯数据面, 应零新节点(50 个 set-only VOA)"
        );

        // ── Q1b: set 之后的读(get)同样零节点(数据面读) ──
        for (i, v) in set_only.iter().enumerate() {
            // get() 返回 Rc<ValOrAnchor<T>> — Val 分支即数据面真值
            // (Node plugs 的 contains fast path 同款读法)。
            let ValOrAnchor::Val(val) = &*v.get() else {
                panic!("未 mount 的 VOA 数据面读应为 Val 分支");
            };
            assert_eq!(val[0], i as u32, "数据面读应见最新累积值");
            assert_eq!(val[1], 99);
        }
        assert_eq!(
            engine.metrics_snapshot().active_nodes, base,
            "Q1b: get 不物化"
        );

        // ── Q1c: watch 才物化(每 VOA +1 代理节点) ──
        let watched: Vec<_> = set_only.iter().take(20).map(|v| v.watch()).collect();
        let after_watch = engine.metrics_snapshot().active_nodes;
        assert_eq!(
            after_watch - base, 20,
            "Q1c: watch 的 ensure_mounted 每 VOA 恰 +1 节点(其余 30 个仍 0)"
        );
        drop(watched);

        // ── Q2a: set-before-watch 的值累积 → 首次消费读到最新值 ──
        let late = VarVOA::new(vec![1u32]);
        late.set(vec![7]); // 未 watch 先写(数据面)
        let consumer = late.watch().map(|v: &Vec<u32>| v[0] * 10);
        assert_eq!(
            engine.get(&consumer), 70,
            "Q2a: watch 时 ensure_mounted 用最新累积值构造, 消费者首评即正确"
        );

        // ── Q2b: set-after-watch 的 mark_dirty → 既有消费者重算 ──
        late.set(vec![8]);
        assert_eq!(
            engine.get(&consumer), 80,
            "Q2b: 已 mount 后 set 走 mark_dirty, 消费者跟上新值"
        );
    }
    #[test]
    // 惰性 mount 的引擎归属语义变化: Val-born 延迟 mount 后, anchor 归属引擎 =
    // 首次 set/watch 时的当前引擎(原为构造时引擎)。
    // 本测试的旧前提("engine_a 构造 + engine_b poll"必 panic)不再成立:
    // watch 发生在 engine_b 上下文 → mount 进 graph_b → 轮询同引擎, 自洽。
    // 单引擎 app 完全等价; 跨引擎错配的保护仍由 poll 期 owner 校验承载。
    #[ignore = "惰性 mount: 引擎归属语义已变为首次触碰时确定(单引擎等价)"]
    #[should_panic(expected = "dirty_handle 绑定的 engine 发生切换")]
    fn var_voa_should_panic_when_polled_by_another_engine() {
        // ─────────────────────────────────────────────────────────────
        // 场景:
        // - VarVOA 在 engine-A 创建时,可能先缓存了一个旧 dirty_handle。
        // - 真正把它 request/get 的却是 engine-B。
        // - 现在改为显式约束:
        //   一旦跨 engine 轮询,立即 panic,不再自动重绑。
        // ─────────────────────────────────────────────────────────────
        let _engine_a = Engine::new();
        let source = VarVOA::<u32, Engine>::new(1u32);

        let mut engine_b = Engine::new();
        let mapped = source.watch().map(|value: &u32| *value + 1);

        let _ = engine_b.get(&mapped);
    }
    // #[test]
    // fn test_var_mem() {
    //     let mut engine = Engine::new();

    //     let mut f = || {
    //         // 创建锚点 a 和 b
    //         let a1 = Var::new(1);
    //         let aw = a1.watch();
    //         let awm = aw.map(|x| x + 1);
    //         let x = engine.get(&awm);
    //     };
    //     for x in 0..100000000 {
    //         f();
    //     }
    // }

    #[test]
    fn var_voa_set_only_should_not_mount_any_node() {
        ////////////////////////////////////////////////////////////////////////////////
        // 惰性 mount 回归(T5, 与 Var::set_only 同构):
        // - set-only(从未 watch)的 VarVOA 零节点物化;
        // - get 读累积最新值; 事后首次 watch 仍能拿到最新值。
        ////////////////////////////////////////////////////////////////////////////////
        let mut engine = Engine::new();
        let before = engine.metrics_snapshot().active_nodes;

        let v = VarVOA::<u32, Engine>::new(1);
        v.set(2);
        v.set(3);
        assert_eq!(
            engine.metrics_snapshot().active_nodes,
            before,
            "set-only(未 watch)的 VarVOA 不应 mount 节点"
        );
        assert_eq!(*v.get(), 3, "get 应读到累积的最新值");

        let w = v.watch();
        assert_eq!(engine.get(&w), 3, "事后首次 watch 应读到最新值");
    }

    #[test]
    fn var_voa_val_at_birth_should_not_mount_until_touched() {
        ////////////////////////////////////////////////////////////////////////////////
        // 惰性 mount 回归:
        // - Val-born 的 VarVOA 在被 set/watch 触碰前, 不得向引擎 mount 任何节点;
        // - 首次 watch 时 mount 恰好一个 VarEitherAnchor 代理。
        ////////////////////////////////////////////////////////////////////////////////
        let engine = Engine::new();
        let before = engine.metrics_snapshot().active_nodes;

        let v = VarVOA::<u32, Engine>::new(1u32);
        assert_eq!(
            engine.metrics_snapshot().active_nodes,
            before,
            "Val-born 未触碰的 VarVOA 不应 mount 节点"
        );

        let _anchor = v.watch();
        assert_eq!(
            engine.metrics_snapshot().active_nodes,
            before + 1,
            "首次 watch 应恰好 mount 一个代理节点"
        );
    }

    #[test]
    fn var_voa_set_before_watch_should_not_double_borrow_and_should_converge() {
        ////////////////////////////////////////////////////////////////////////////////
        // 惰性 mount 回归(RefCell 双借防线):
        // - set 先于 watch 发生(Val-born 未 mount 状态)时, set 内的 ensure_mounted
        //   必须在 inner.borrow_mut() 窗口之前完成, 不得 panic;
        // - 值语义: mount 时的构造值 = 旧 Val, set 写入的新值应在首次 poll 后生效。
        ////////////////////////////////////////////////////////////////////////////////
        let mut engine = Engine::new();
        let v = VarVOA::<u32, Engine>::new(1u32);

        v.set(2u32);
        let w = v.watch();
        assert_eq!(engine.get(&w), 2);
    }

    #[test]
    fn var_voa_multiple_sets_before_watch_should_expose_latest_value() {
        ////////////////////////////////////////////////////////////////////////////////
        // 惰性 mount 回归(多 set 后 mount):
        // - 多次 set 都发生在 mount 前时, watch 时 mount 的代理应以最新值收敛。
        ////////////////////////////////////////////////////////////////////////////////
        let mut engine = Engine::new();
        let v = VarVOA::<u32, Engine>::new(0u32);

        v.set(1u32);
        v.set(2u32);
        v.set(3u32);
        let w = v.watch();
        assert_eq!(engine.get(&w), 3);
    }

    #[test]
    fn test_var_either2() {
        let mut engine = Engine::new();
        // 创建锚点 a 和 b
        let a1 = VarVOA::new(1);

        let aw = a1.watch().map(|x| x + 1);

        // debug!("{}", engine.get(&aw));
        assert_eq!(engine.get(&aw), 2)
    }

    #[test]
    fn test_var_either() {
        // tracing_init();
        let mut engine = Engine::new();
        let _xx: ValOrAnchor<i32, Engine> = 2.into();
        let _xx: ValOrAnchor<i32, Engine> = Var::new(2).watch().into();
        // 创建锚点 a 和 b
        let a1 = VarVOA::new(1);

        let aw = a1.watch();

        debug!("{}", engine.get(&aw));
        let c1 = Constant::new_internal(2);
        a1.set(c1);
        debug!("{}", engine.get(&aw));
        assert_eq!(engine.get(&aw), 2);
        let c2 = Var::new(3);
        a1.set(c2.watch());
        debug!("{}", engine.get(&aw));
        // ─────────────────────────────────────────────────────────────

        debug!("step --- 0");

        assert_eq!(engine.get(&aw), 3);
        debug!("step --- 1");

        c2.set(4);
        debug!("step --- 2");

        debug!("{}", engine.get(&aw));
        debug!("step --- 3");

        assert_eq!(engine.get(&aw), 4);
        a1.set(5);
        debug!("{}", engine.get(&aw));

        assert_eq!(engine.get(&aw), 5);
        debug!("step --- 4");

        debug!("{}", engine.get(&aw));
        debug!("{}", engine.get(&aw));
    }

    #[test]
    fn var_voa_set_during_output_should_converge_in_same_get() {
        ////////////////////////////////////////////////////////////////////////////////
        // 回归测试：
        // - output 阶段触发 set 时，Engine::get 应能在同一轮内完成收敛；
        // - 避免“先输出旧值，再把新值留到下一轮”的中间态。
        ////////////////////////////////////////////////////////////////////////////////
        let mut engine = Engine::new();
        let data = VarVOA::new(0i32);
        let flag = VarVOA::new(false);

        let data_w = data.watch();
        let flag_w = flag.watch();

        let data_set = data.clone();
        let flag_set = flag.clone();
        let out = (&data_w, &flag_w).map(move |v: &i32, f: &bool| {
            if !*f {
                data_set.set(1);
                flag_set.set(true);
            }
            *v
        });

        let got = engine.get(&out);
        assert_eq!(got, 1);
    }

    // * 测试在做什么
    // 通过 DummyEngine 让 fallback_dirty_handle / fallback_mark_dirty 都失败，模拟“set 发生在 stabilize 期间、且首次 poll 之前”的极端情况。
    // 在这种情况下，set 没法把 dirty 入队（旧逻辑会丢更新）。
    // 新逻辑会把 pending_dirty = true，并在首次 poll_updated 建立 dirty_handle 后立即补一次 mark_dirty。
    // * 测试通过说明什么
    // set 时无法入队 → pending_dirty 被记录。
    // 首次 poll_updated 建 handle → 补偿 mark_dirty 被实际调用一次。
    // 即 “dirty_handle 缺失导致丢更新” 这条路径被修复。
    //
    #[test]
    fn var_voa_pending_dirty_should_mark_on_first_poll() {
        use std::cell::{Cell, RefCell};
        use std::rc::Rc;

        use crate::expert::{
            Anchor, AnchorHandle, AnchorInner, DirtyHandle, Engine as EngineTrait, Poll,
            UpdateContext,
        };

        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
        struct PendingToken(u64);

        #[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
        struct PendingAnchorHandle {
            token: PendingToken,
        }

        impl AnchorHandle for PendingAnchorHandle {
            type Token = PendingToken;

            fn token(&self) -> Self::Token {
                self.token
            }
        }

        #[derive(Clone)]
        struct PendingDirtyHandle {
            count: Rc<Cell<usize>>,
        }

        impl DirtyHandle for PendingDirtyHandle {
            fn mark_dirty(&self) {
                let next = self.count.get().saturating_add(1);
                self.count.set(next);
            }
        }

        struct PendingEngine;

        impl EngineTrait for PendingEngine {
            type AnchorHandle = PendingAnchorHandle;
            type DirtyHandle = PendingDirtyHandle;

            fn mount<I: AnchorInner<Self> + 'static>(_inner: I) -> Anchor<I::Output, Self> {
                unreachable!("该测试直接构造 VarEitherAnchor，不需要 mount")
            }
        }

        struct PendingCtx {
            count: Rc<Cell<usize>>,
        }

        impl UpdateContext for PendingCtx {
            type Engine = PendingEngine;

            fn get<'out, 'slf, O: 'static>(&'slf self, _anchor: &Anchor<O, Self::Engine>) -> &'out O
            where
                'slf: 'out,
            {
                panic!("该测试不应调用 get()")
            }

            fn request<O: 'static>(
                &mut self,
                _anchor: &Anchor<O, Self::Engine>,
                _necessary: bool,
            ) -> Poll {
                Poll::Unchanged
            }

            fn unrequest<O: 'static>(&mut self, _anchor: &Anchor<O, Self::Engine>) {}

            fn dirty_handle(&mut self) -> <Self::Engine as EngineTrait>::DirtyHandle {
                PendingDirtyHandle {
                    count: self.count.clone(),
                }
            }
        }

        let inner = Rc::new(RefCell::new(super::VarEAShared::<u32, PendingEngine> {
            dirty_handle: None,
            dirty_handle_owner_id: None,
            val: Rc::new(ValOrAnchor::Val(1u32)),
            output_stale: false,
            pending_dirty: false,
        }));
        let anchor: Anchor<u32, PendingEngine> = Anchor::new_from_expert(PendingAnchorHandle {
            token: PendingToken(1),
        });
        // 惰性 mount: anchor 字段为共享 Option cell, 测试预置"已 mount"状态。
        let var = VarVOA::<u32, PendingEngine> {
            inner: inner.clone(),
            anchor: Rc::new(RefCell::new(Some(anchor))),
        };

        var.set(2u32);
        assert!(inner.borrow().pending_dirty);

        let mut inner_anchor = super::VarEitherAnchor::<u32, PendingEngine> {
            inner: inner.clone(),
            val: Rc::new(ValOrAnchor::Val(1u32)),
            active_requested_anchor: None,
        };
        let marks = Rc::new(Cell::new(0));
        let mut ctx = PendingCtx {
            count: marks.clone(),
        };

        let poll =
            <super::VarEitherAnchor<u32, PendingEngine> as AnchorInner<PendingEngine>>::poll_updated(
                &mut inner_anchor,
                &mut ctx,
            );
        assert!(matches!(poll, Poll::Updated | Poll::Unchanged));
        assert_eq!(marks.get(), 1);
        assert!(!inner.borrow().pending_dirty);
    }

    #[test]
    fn var_either_should_fallback_on_pending_invalid_token_when_switching_to_new_anchor() {
        ////////////////////////////////////////////////////////////////////////////////
        // 回归测试：
        // - 当 VarEitherAnchor “切换到一个新 Anchor”时，如果该 Anchor request 返回 PendingInvalidToken，
        //   不能把它当作普通 Pending（否则可能 stabilize 自旋/刷屏）。
        // - 期望行为：回退到旧值，并返回 Unchanged。
        ////////////////////////////////////////////////////////////////////////////////

        use std::cell::RefCell;
        use std::collections::HashMap;
        use std::rc::Rc;

        use crate::expert::{
            Anchor, AnchorHandle, AnchorInner, DirtyHandle, Engine as EngineTrait, Poll,
            UpdateContext,
        };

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

        impl DirtyHandle for DummyDirtyHandle {
            fn mark_dirty(&self) {}
        }

        struct DummyEngine;

        impl EngineTrait for DummyEngine {
            type AnchorHandle = DummyAnchorHandle;
            type DirtyHandle = DummyDirtyHandle;

            fn mount<I: AnchorInner<Self> + 'static>(_inner: I) -> Anchor<I::Output, Self> {
                unreachable!("该测试直接构造 VarEitherAnchor，不需要 mount")
            }
        }

        struct DummyCtx {
            polls: HashMap<DummyToken, Poll>,
        }

        impl DummyCtx {
            fn new() -> Self {
                Self {
                    polls: HashMap::new(),
                }
            }
        }

        impl UpdateContext for DummyCtx {
            type Engine = DummyEngine;

            fn get<'out, 'slf, O: 'static>(&'slf self, _anchor: &Anchor<O, Self::Engine>) -> &'out O
            where
                'slf: 'out,
            {
                panic!("该测试不应调用 get()")
            }

            fn request<O: 'static>(
                &mut self,
                anchor: &Anchor<O, Self::Engine>,
                _necessary: bool,
            ) -> Poll {
                match self.polls.get(&anchor.token()) {
                    Some(Poll::Updated) => Poll::Updated,
                    Some(Poll::Unchanged) => Poll::Unchanged,
                    Some(Poll::Pending) => Poll::Pending,
                    Some(Poll::PendingInvalidToken) => Poll::PendingInvalidToken,
                    None => Poll::Unchanged,
                }
            }

            fn unrequest<O: 'static>(&mut self, _anchor: &Anchor<O, Self::Engine>) {}

            fn dirty_handle(&mut self) -> <Self::Engine as EngineTrait>::DirtyHandle {
                DummyDirtyHandle
            }
        }

        let bad_anchor: Anchor<u32, DummyEngine> = Anchor::new_from_expert(DummyAnchorHandle {
            token: DummyToken(1),
        });
        let old_rc: Rc<ValOrAnchor<u32, DummyEngine>> = Rc::new(ValOrAnchor::Val(10u32));

        let shared = Rc::new(RefCell::new(super::VarEAShared::<u32, DummyEngine> {
            dirty_handle: None,
            dirty_handle_owner_id: None,
            val: Rc::new(ValOrAnchor::Anchor(bad_anchor)),
            output_stale: true,
            pending_dirty: false,
        }));

        let mut inner = super::VarEitherAnchor::<u32, DummyEngine> {
            inner: shared.clone(),
            val: old_rc,
            active_requested_anchor: None,
        };

        let mut ctx = DummyCtx::new();
        ctx.polls.insert(DummyToken(1), Poll::PendingInvalidToken);

        let poll =
            <super::VarEitherAnchor<u32, DummyEngine> as AnchorInner<DummyEngine>>::poll_updated(
                &mut inner, &mut ctx,
            );
        assert_eq!(poll, Poll::Unchanged);

        // 必须回退为旧值（Val），并清理 output_stale，避免后续继续 request 死 token 或重复重算。
        assert!(
            !shared.borrow().output_stale,
            "PendingInvalidToken 回退后 output_stale 应清理为 false"
        );
        match &*shared.borrow().val {
            ValOrAnchor::Val(v) => assert_eq!(*v, 10u32),
            ValOrAnchor::Anchor(_) => panic!("预期回退为 Val，但仍然是 Anchor"),
        }
    }

    #[test]
    fn var_either_should_propagate_pending_invalid_token_when_current_anchor_is_invalid() {
        ////////////////////////////////////////////////////////////////////////////////
        // 回归测试：
        // - 当当前生效的 Anchor 已经失效时（无可回退值），poll_updated 应直接返回 PendingInvalidToken，
        //   交给引擎用 last_ready 冻结或 panic（无历史输出）处理，而不是错误地转成 Pending。
        ////////////////////////////////////////////////////////////////////////////////

        use std::cell::RefCell;
        use std::collections::HashMap;
        use std::rc::Rc;

        use crate::expert::{
            Anchor, AnchorHandle, AnchorInner, DirtyHandle, Engine as EngineTrait, Poll,
            UpdateContext,
        };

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

        impl DirtyHandle for DummyDirtyHandle {
            fn mark_dirty(&self) {}
        }

        struct DummyEngine;

        impl EngineTrait for DummyEngine {
            type AnchorHandle = DummyAnchorHandle;
            type DirtyHandle = DummyDirtyHandle;

            fn mount<I: AnchorInner<Self> + 'static>(_inner: I) -> Anchor<I::Output, Self> {
                unreachable!("该测试直接构造 VarEitherAnchor，不需要 mount")
            }
        }

        struct DummyCtx {
            polls: HashMap<DummyToken, Poll>,
        }

        impl DummyCtx {
            fn new() -> Self {
                Self {
                    polls: HashMap::new(),
                }
            }
        }

        impl UpdateContext for DummyCtx {
            type Engine = DummyEngine;

            fn get<'out, 'slf, O: 'static>(&'slf self, _anchor: &Anchor<O, Self::Engine>) -> &'out O
            where
                'slf: 'out,
            {
                panic!("该测试不应调用 get()")
            }

            fn request<O: 'static>(
                &mut self,
                anchor: &Anchor<O, Self::Engine>,
                _necessary: bool,
            ) -> Poll {
                match self.polls.get(&anchor.token()) {
                    Some(Poll::Updated) => Poll::Updated,
                    Some(Poll::Unchanged) => Poll::Unchanged,
                    Some(Poll::Pending) => Poll::Pending,
                    Some(Poll::PendingInvalidToken) => Poll::PendingInvalidToken,
                    None => Poll::Unchanged,
                }
            }

            fn unrequest<O: 'static>(&mut self, _anchor: &Anchor<O, Self::Engine>) {}

            fn dirty_handle(&mut self) -> <Self::Engine as EngineTrait>::DirtyHandle {
                DummyDirtyHandle
            }
        }

        let bad_anchor: Anchor<u32, DummyEngine> = Anchor::new_from_expert(DummyAnchorHandle {
            token: DummyToken(1),
        });
        let bad_rc: Rc<ValOrAnchor<u32, DummyEngine>> = Rc::new(ValOrAnchor::Anchor(bad_anchor));

        let shared = Rc::new(RefCell::new(super::VarEAShared::<u32, DummyEngine> {
            dirty_handle: None,
            dirty_handle_owner_id: None,
            val: bad_rc.clone(),
            output_stale: false,
            pending_dirty: false,
        }));

        let mut inner = super::VarEitherAnchor::<u32, DummyEngine> {
            inner: shared,
            val: bad_rc,
            active_requested_anchor: None,
        };

        let mut ctx = DummyCtx::new();
        ctx.polls.insert(DummyToken(1), Poll::PendingInvalidToken);

        let poll =
            <super::VarEitherAnchor<u32, DummyEngine> as AnchorInner<DummyEngine>>::poll_updated(
                &mut inner, &mut ctx,
            );
        assert_eq!(poll, Poll::PendingInvalidToken);
    }

    #[test]
    fn b8_var_either_poll_updated_allows_reentrant_access_during_request_and_unrequest() {
        use std::cell::{Cell, RefCell};
        use std::rc::Rc;

        use crate::expert::{
            Anchor, AnchorHandle, AnchorInner, DirtyHandle, Engine as EngineTrait, Poll,
            UpdateContext,
        };

        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
        struct ReentToken(u64);

        #[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
        struct ReentAnchorHandle {
            token: ReentToken,
        }

        impl AnchorHandle for ReentAnchorHandle {
            type Token = ReentToken;
            fn token(&self) -> Self::Token {
                self.token
            }
        }

        #[derive(Clone)]
        struct ReentDirtyHandle(Rc<Cell<usize>>);

        impl DirtyHandle for ReentDirtyHandle {
            fn mark_dirty(&self) {
                self.0.set(self.0.get() + 1);
            }
        }

        struct ReentEngine;

        impl EngineTrait for ReentEngine {
            type AnchorHandle = ReentAnchorHandle;
            type DirtyHandle = ReentDirtyHandle;

            fn mount<I: AnchorInner<Self> + 'static>(_inner: I) -> Anchor<I::Output, Self> {
                unreachable!("direct VarEitherAnchor construction")
            }
        }

        struct ReentCtx {
            var_voa: VarVOA<u32, ReentEngine>,
            dirty_count: Rc<Cell<usize>>,
            set_on_request: Option<u32>,
            set_on_unrequest: Option<u32>,
            observed_get_in_request: Cell<Option<u32>>,
            observed_get_in_unrequest: Cell<Option<u32>>,
        }

        impl UpdateContext for ReentCtx {
            type Engine = ReentEngine;

            fn get<'out, 'slf, O: 'static>(&'slf self, _anchor: &Anchor<O, Self::Engine>) -> &'out O
            where
                'slf: 'out,
            {
                panic!("unexpected get()")
            }

            fn request<O: 'static>(
                &mut self,
                _anchor: &Anchor<O, Self::Engine>,
                _necessary: bool,
            ) -> Poll {
                if let ValOrAnchor::Val(v) = *self.var_voa.get() {
                    self.observed_get_in_request.set(Some(v));
                }
                if let Some(next) = self.set_on_request.take() {
                    self.var_voa.set(next);
                }
                Poll::Unchanged
            }

            fn unrequest<O: 'static>(&mut self, _anchor: &Anchor<O, Self::Engine>) {
                if let ValOrAnchor::Val(v) = *self.var_voa.get() {
                    self.observed_get_in_unrequest.set(Some(v));
                }
                if let Some(next) = self.set_on_unrequest.take() {
                    self.var_voa.set(next);
                }
            }

            fn dirty_handle(&mut self) -> <Self::Engine as EngineTrait>::DirtyHandle {
                ReentDirtyHandle(self.dirty_count.clone())
            }
        }

        let old_anchor: Anchor<u32, ReentEngine> = Anchor::new_from_expert(ReentAnchorHandle {
            token: ReentToken(1),
        });
        let new_anchor: Anchor<u32, ReentEngine> = Anchor::new_from_expert(ReentAnchorHandle {
            token: ReentToken(2),
        });

        let shared = Rc::new(RefCell::new(super::VarEAShared::<u32, ReentEngine> {
            dirty_handle: None,
            dirty_handle_owner_id: None,
            val: Rc::new(ValOrAnchor::Anchor(new_anchor)),
            output_stale: true,
            pending_dirty: false,
        }));
        let var_voa = VarVOA::<u32, ReentEngine> {
            inner: shared.clone(),
            anchor: Rc::new(RefCell::new(Some(Anchor::new_from_expert(
                ReentAnchorHandle {
                    token: ReentToken(99),
                },
            )))),
        };
        let mut inner = super::VarEitherAnchor::<u32, ReentEngine> {
            inner: shared.clone(),
            val: Rc::new(ValOrAnchor::Anchor(old_anchor.clone())),
            active_requested_anchor: Some(old_anchor),
        };

        let dirty_count = Rc::new(Cell::new(0));
        let mut ctx = ReentCtx {
            var_voa: var_voa.clone(),
            dirty_count: dirty_count.clone(),
            set_on_request: Some(777),
            set_on_unrequest: None,
            observed_get_in_request: Cell::new(None),
            observed_get_in_unrequest: Cell::new(None),
        };

        // 切换 old_anchor -> new_anchor 期间在 unrequest/request 内重入 get() 与 set(777)：
        // - 不得触发 BorrowMutError panic；
        // - 并发 set(777) 必须保留（inner.val == Val(777) 且 output_stale == true）。
        let poll =
            <super::VarEitherAnchor<u32, ReentEngine> as AnchorInner<ReentEngine>>::poll_updated(
                &mut inner, &mut ctx,
            );
        assert_eq!(poll, Poll::Updated);
        assert!(
            shared.borrow().output_stale,
            "并发 set 后 output_stale 应保持 true"
        );
        match &*shared.borrow().val {
            ValOrAnchor::Val(v) => assert_eq!(*v, 777),
            ValOrAnchor::Anchor(_) => panic!("并发 set(777) 被意外覆盖"),
        }
        assert!(dirty_count.get() >= 1);

        // 再次 poll 消费 Val(777)
        let poll2 =
            <super::VarEitherAnchor<u32, ReentEngine> as AnchorInner<ReentEngine>>::poll_updated(
                &mut inner, &mut ctx,
            );
        assert_eq!(poll2, Poll::Updated);
        assert_eq!(ctx.observed_get_in_unrequest.get(), Some(777));
        assert!(!shared.borrow().output_stale);
    }

    #[test]
    fn b8_var_either_pending_invalid_token_rollback_with_concurrent_set() {
        use std::cell::{Cell, RefCell};
        use std::collections::HashMap;
        use std::rc::Rc;

        use crate::expert::{
            Anchor, AnchorHandle, AnchorInner, DirtyHandle, Engine as EngineTrait, Poll,
            UpdateContext,
        };

        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
        struct RT(u64);
        #[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
        struct RH(RT);
        impl AnchorHandle for RH {
            type Token = RT;
            fn token(&self) -> Self::Token {
                self.0
            }
        }
        #[derive(Clone)]
        struct RDH(Rc<Cell<usize>>);
        impl DirtyHandle for RDH {
            fn mark_dirty(&self) {
                self.0.set(self.0.get() + 1);
            }
        }
        struct RE;
        impl EngineTrait for RE {
            type AnchorHandle = RH;
            type DirtyHandle = RDH;
            fn mount<I: AnchorInner<Self> + 'static>(_inner: I) -> Anchor<I::Output, Self> {
                unreachable!()
            }
        }

        struct RCtx {
            var_voa: VarVOA<u32, RE>,
            dirty_count: Rc<Cell<usize>>,
            polls: HashMap<RT, Poll>,
            set_on_token: Option<(RT, u32)>,
        }
        impl UpdateContext for RCtx {
            type Engine = RE;
            fn get<'out, 'slf, O: 'static>(&'slf self, _anchor: &Anchor<O, Self::Engine>) -> &'out O
            where
                'slf: 'out,
            {
                panic!("unexpected get")
            }
            fn request<O: 'static>(
                &mut self,
                anchor: &Anchor<O, Self::Engine>,
                _necessary: bool,
            ) -> Poll {
                let _ = self.var_voa.get();
                if let Some((tok, next_val)) = self.set_on_token {
                    if anchor.token() == tok {
                        self.set_on_token = None;
                        self.var_voa.set(next_val);
                    }
                }
                match self.polls.get(&anchor.token()) {
                    Some(Poll::Updated) => Poll::Updated,
                    Some(Poll::Unchanged) => Poll::Unchanged,
                    Some(Poll::Pending) => Poll::Pending,
                    Some(Poll::PendingInvalidToken) => Poll::PendingInvalidToken,
                    None => Poll::Unchanged,
                }
            }
            fn unrequest<O: 'static>(&mut self, _anchor: &Anchor<O, Self::Engine>) {
                let _ = self.var_voa.get();
            }
            fn dirty_handle(&mut self) -> <Self::Engine as EngineTrait>::DirtyHandle {
                RDH(self.dirty_count.clone())
            }
        }

        let old_anchor: Anchor<u32, RE> = Anchor::new_from_expert(RH(RT(1)));
        let bad_anchor: Anchor<u32, RE> = Anchor::new_from_expert(RH(RT(2)));

        let shared = Rc::new(RefCell::new(super::VarEAShared::<u32, RE> {
            dirty_handle: None,
            dirty_handle_owner_id: None,
            val: Rc::new(ValOrAnchor::Anchor(bad_anchor)),
            output_stale: true,
            pending_dirty: false,
        }));
        let var_voa = VarVOA::<u32, RE> {
            inner: shared.clone(),
            anchor: Rc::new(RefCell::new(Some(Anchor::new_from_expert(RH(RT(99)))))),
        };
        let mut inner = super::VarEitherAnchor::<u32, RE> {
            inner: shared.clone(),
            val: Rc::new(ValOrAnchor::Anchor(old_anchor.clone())),
            active_requested_anchor: Some(old_anchor),
        };

        let mut ctx = RCtx {
            var_voa: var_voa.clone(),
            dirty_count: Rc::new(Cell::new(0)),
            polls: HashMap::from([(RT(2), Poll::PendingInvalidToken), (RT(1), Poll::Unchanged)]),
            set_on_token: Some((RT(2), 777)),
        };

        // Anchor(old) -> Anchor(bad) where bad returns PendingInvalidToken AND triggers concurrent set(777):
        // - no BorrowMutError;
        // - concurrent set(777) must NOT be overwritten by rollback to old_anchor;
        // - output_stale remains true so next poll consumes Val(777).
        let poll = <super::VarEitherAnchor<u32, RE> as AnchorInner<RE>>::poll_updated(&mut inner, &mut ctx);
        assert_eq!(poll, Poll::Unchanged);
        assert!(shared.borrow().output_stale);
        match &*shared.borrow().val {
            ValOrAnchor::Val(v) => assert_eq!(*v, 777),
            ValOrAnchor::Anchor(_) => panic!("concurrent set(777) lost on PendingInvalidToken rollback"),
        }

        let poll2 = <super::VarEitherAnchor<u32, RE> as AnchorInner<RE>>::poll_updated(&mut inner, &mut ctx);
        assert_eq!(poll2, Poll::Updated);
        assert!(!shared.borrow().output_stale);
    }

    #[test]
    fn b8_var_either_pending_anchor_then_concurrent_val_does_not_leak_necessary_child() {
        use crate::singlethread::{Engine, ObservedState, Var};

        // 1) Val(10) -> Anchor(slow_a): slow_a 首轮 Pending 并重入 voa.set(777)
        {
            let mut engine = Engine::new();
            let voa = VarVOA::new(10u32);
            let voa_watch = voa.watch();
            engine.mark_observed(&voa_watch);
            assert_eq!(engine.get(&voa_watch), 10);

            let slow_trigger = Var::new(0u32);
            let voa_for_slow = voa.clone();
            let slow_a = slow_trigger.watch().map(move |v| {
                if *v == 1 {
                    voa_for_slow.set(777);
                }
                *v
            });
            // 先稳态一次，使 slow_a Ready 且 Unnecessary
            assert_eq!(engine.get(&slow_a), 0);
            assert_eq!(engine.check_observed(&slow_a), ObservedState::Unnecessary);

            // 让 slow_a 处于 Needed/Pending 状态，再切 voa 到 slow_a
            slow_trigger.set(1);
            voa.set(slow_a.clone());

            assert_eq!(engine.get(&voa_watch), 777);
            assert_eq!(
                engine.check_observed(&slow_a),
                ObservedState::Unnecessary,
                "Val -> Anchor(Pending) 后并发切回 Val(777) 不得泄漏 slow_a 为 Necessary"
            );
        }

        // 2) Anchor(old_a) -> Anchor(slow_a): slow_a 首轮 Pending 并重入 voa.set(777)
        {
            let mut engine = Engine::new();
            let old_var = Var::new(10u32);
            let old_a = old_var.watch();
            let voa = VarVOA::new(old_a.clone());
            let voa_watch = voa.watch();
            engine.mark_observed(&voa_watch);
            assert_eq!(engine.get(&voa_watch), 10);
            assert_eq!(engine.check_observed(&old_a), ObservedState::Necessary);

            let slow_trigger = Var::new(0u32);
            let voa_for_slow = voa.clone();
            let slow_a = slow_trigger.watch().map(move |v| {
                if *v == 1 {
                    voa_for_slow.set(777);
                }
                *v
            });
            assert_eq!(engine.get(&slow_a), 0);
            assert_eq!(engine.check_observed(&slow_a), ObservedState::Unnecessary);

            slow_trigger.set(1);
            voa.set(slow_a.clone());

            assert_eq!(engine.get(&voa_watch), 777);
            assert_eq!(
                engine.check_observed(&old_a),
                ObservedState::Unnecessary,
                "old_a 必须变为 Unnecessary 且无二次 unrequest"
            );
            assert_eq!(
                engine.check_observed(&slow_a),
                ObservedState::Unnecessary,
                "Anchor(old) -> Anchor(Pending) 后并发切回 Val(777) 不得泄漏 slow_a 为 Necessary"
            );
        }
    }
}
