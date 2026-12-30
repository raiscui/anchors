//! then_dedupe 单入参去重行为验证：
//! - 相同输入值应复用旧输出 Anchor（token 不变，避免高度回填）。
//! - 输入值变更时应切换新输出 Anchor（token 改变）。

use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use anchors::singlethread::{Anchor, Engine, Var};

#[test]
fn reuse_on_same_input() {
    let mut engine = Engine::new();
    let source = Var::new(1u32);

    // then_dedupe: 输入未变时复用旧 Anchor，避免频繁切换 token。
    let call_cnt = Arc::new(AtomicUsize::new(0));
    let call_cnt_closure = call_cnt.clone();
    let out = source.watch().then_dedupe(move |v| {
        call_cnt_closure.fetch_add(1, Ordering::SeqCst);
        Anchor::constant(*v + 10)
    });

    assert_eq!(engine.get(&out), 11);
    assert_eq!(call_cnt.load(Ordering::SeqCst), 1, "首次应调用一次闭包");

    // 同值更新，不应再次执行闭包（应复用旧输出 Anchor）。
    source.set(1);
    assert_eq!(engine.get(&out), 11);
    assert_eq!(
        call_cnt.load(Ordering::SeqCst),
        1,
        "相同输入应复用旧输出 Anchor，不应重复调用闭包"
    );

    // 不同值更新，应重新执行闭包并生成新输出 Anchor。
    source.set(2);
    assert_eq!(engine.get(&out), 12);
    assert_eq!(
        call_cnt.load(Ordering::SeqCst),
        2,
        "输入变化时应重新执行闭包生成新输出 Anchor"
    );
}

#[test]
fn reuse_on_same_input_two_args() {
    let mut engine = Engine::new();
    let a = Var::new(1u32);
    let b = Var::new(10u32);

    let call_cnt = Arc::new(AtomicUsize::new(0));
    let call_cnt_closure = call_cnt.clone();
    let out = a.watch().then_dedupe2(&b.watch(), move |x, y| {
        call_cnt_closure.fetch_add(1, Ordering::SeqCst);
        Anchor::constant(*x + *y)
    });

    assert_eq!(engine.get(&out), 11);
    assert_eq!(call_cnt.load(Ordering::SeqCst), 1);

    // 同值更新，不应触发闭包。
    a.set(1);
    b.set(10);
    assert_eq!(engine.get(&out), 11);
    assert_eq!(call_cnt.load(Ordering::SeqCst), 1);

    // 变更其中一个输入，应触发闭包。
    b.set(20);
    assert_eq!(engine.get(&out), 21);
    assert_eq!(call_cnt.load(Ordering::SeqCst), 2);
}

#[test]
fn reuse_on_same_input_three_args() {
    let mut engine = Engine::new();
    let a = Var::new(1u32);
    let b = Var::new(2u32);
    let c = Var::new(3u32);

    let call_cnt = Arc::new(AtomicUsize::new(0));
    let call_cnt_closure = call_cnt.clone();
    let out = a
        .watch()
        .then_dedupe3(&b.watch(), &c.watch(), move |x, y, z| {
            call_cnt_closure.fetch_add(1, Ordering::SeqCst);
            Anchor::constant(*x + *y + *z)
        });

    assert_eq!(engine.get(&out), 6);
    assert_eq!(call_cnt.load(Ordering::SeqCst), 1);

    // 同值更新，不应触发闭包。
    b.set(2);
    c.set(3);
    assert_eq!(engine.get(&out), 6);
    assert_eq!(call_cnt.load(Ordering::SeqCst), 1);

    // 修改任一输入，应触发闭包。
    c.set(4);
    assert_eq!(engine.get(&out), 7);
    assert_eq!(call_cnt.load(Ordering::SeqCst), 2);
}

#[test]
fn then_dedupe1_keeps_subscription_when_returning_same_output_anchor() {
    let mut engine = Engine::new();
    let selector = Var::new(1u32);
    let shared_out = Var::new(100u32);
    let shared_watch = shared_out.watch();

    let out = selector.watch().then_dedupe({
        let shared_watch = shared_watch.clone();
        move |_v| shared_watch.clone()
    });
    engine.mark_observed(&out);

    assert_eq!(engine.get(&out), 100);

    // 输入变更导致 f 重新执行，但返回的是同一个输出 Anchor；不得对其 unrequest。
    selector.set(2);
    assert_eq!(engine.get(&out), 100);

    // 共享输出 Anchor 随后变更，downstream 必须继续收到更新。
    shared_out.set(200);
    assert_eq!(engine.get(&out), 200);
}

#[test]
fn then_dedupe_multi_keeps_subscription_when_returning_same_output_anchor() {
    let mut engine = Engine::new();
    let a = Var::new(1u32);
    let b = Var::new(10u32);
    let shared_out = Var::new(100u32);
    let alt_out = Var::new(999u32);
    let shared_watch = shared_out.watch();
    let alt_watch = alt_out.watch();

    let out = a.watch().then_dedupe2(&b.watch(), {
        let shared_watch = shared_watch.clone();
        let alt_watch = alt_watch.clone();
        move |x, _y| {
            if *x < 10 {
                shared_watch.clone()
            } else {
                alt_watch.clone()
            }
        }
    });
    engine.mark_observed(&out);

    assert_eq!(engine.get(&out), 100);

    // 输入变更（a: 1 -> 2），但返回同一 shared_watch；不得 unrequest shared_watch。
    a.set(2);
    assert_eq!(engine.get(&out), 100);

    shared_out.set(250);
    assert_eq!(engine.get(&out), 250);

    // 输入变更切换到 alt_watch，此时应 unrequest shared_watch 并追踪 alt_watch。
    a.set(10);
    assert_eq!(engine.get(&out), 999);
    alt_out.set(1000);
    assert_eq!(engine.get(&out), 1000);
}

#[test]
fn then_dedupe_123_and_a_b_a_switches() {
    let mut engine = Engine::new();
    let sel = Var::new(1u32);
    let a = Var::new(100u32);
    let b = Var::new(200u32);
    let a_w = a.watch();
    let b_w = b.watch();

    let out1 = sel.watch().then_dedupe({
        let a_w = a_w.clone();
        let b_w = b_w.clone();
        move |s| match *s {
            1 | 2 | 3 => a_w.clone(),
            _ => b_w.clone(),
        }
    });
    engine.mark_observed(&out1);

    assert_eq!(engine.get(&out1), 100);
    sel.set(2);
    assert_eq!(engine.get(&out1), 100);
    sel.set(3);
    assert_eq!(engine.get(&out1), 100);
    a.set(101);
    assert_eq!(engine.get(&out1), 101);

    // Switch A -> B -> A
    sel.set(4);
    assert_eq!(engine.get(&out1), 200);
    sel.set(1);
    assert_eq!(engine.get(&out1), 101);
    a.set(102);
    assert_eq!(engine.get(&out1), 102);

    // Multi-arg ThenDedupe (2 args)
    let m1 = Var::new(1u32);
    let m2 = Var::new(1u32);
    let out2 = m1.watch().then_dedupe2(&m2.watch(), {
        let a_w = a_w.clone();
        let b_w = b_w.clone();
        move |x, y| match (*x, *y) {
            (1, 1) | (2, 1) | (3, 1) => a_w.clone(),
            _ => b_w.clone(),
        }
    });
    engine.mark_observed(&out2);
    assert_eq!(engine.get(&out2), 102);
    m1.set(2);
    assert_eq!(engine.get(&out2), 102);
    m1.set(3);
    assert_eq!(engine.get(&out2), 102);
    a.set(103);
    assert_eq!(engine.get(&out2), 103);
    m1.set(4);
    assert_eq!(engine.get(&out2), 200);
    m1.set(1);
    assert_eq!(engine.get(&out2), 103);
    a.set(104);
    assert_eq!(engine.get(&out2), 104);
}
