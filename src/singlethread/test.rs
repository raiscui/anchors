use std::cell::RefCell;

use emg_common::Vector;

use crate::singlethread::{Anchor, Engine, MultiAnchor, Var};
thread_local! {
    pub static ENGINE: RefCell<Engine> = RefCell::new(Engine::new());
}

thread_local! {
    static G_ANIMA_RUNNING_STATE: Var<Vector<Anchor<bool>>> = Var::new(Vector::new());
}

fn global_anima_running_add(running: Anchor<bool>) {
    G_ANIMA_RUNNING_STATE.with(|sv| {
        let mut v = (*sv.get()).clone();

        v.push_back(running);
        sv.set(v);
    });
}

fn global_anima_running_build(_engine: &mut Engine) -> Anchor<bool> {
    let watch: Anchor<Vector<bool>> = G_ANIMA_RUNNING_STATE.with(|am| am.watch().into());
    let running: Anchor<bool> = watch.map(|list: &Vector<bool>| list.contains(&true));
    // e.mark_observed(&running);

    running
}

#[test]
fn test_observed_call() {
    let mut engine = Engine::new();

    let g = global_anima_running_build(&mut engine);

    let cat_count = Var::new(1);
    let dog_count = Var::new(1);
    let fish_count = Var::new(1);
    let total_mammals = (&cat_count.watch(), &dog_count.watch()).map(|cats, dogs| cats + dogs);
    let total_animals = (&total_mammals, &fish_count.watch()).map(|mammals, fish| mammals + fish);
    let mammal_callback = total_mammals.map(|total_mammals| {
        println!("mammals updated: {:?}", total_mammals);
        false
    });
    let animal_callback = total_animals.map(|total_animals| {
        println!("animals updated: {:?}", total_animals);
        false
    });

    global_anima_running_add(mammal_callback);
    global_anima_running_add(animal_callback);

    println!("running? {}", engine.get(&g));
    fish_count.set(2);
    println!("running? {}", engine.get(&g));
}

#[test]
fn test_mark_observed() {
    let mut engine = Engine::new();
    let anchor1 = Var::new(1);
    let anchor2 = Var::new(2);
    // let anchor3 = Var::new(anchor1.get() + anchor2.get());
    let anchor3 = (&anchor1.watch(), &anchor2.watch()).map(|a, b| a + b);
    {
        let dirty_marks = engine.dirty_marks.borrow();
        assert_eq!(dirty_marks.len(), 0);
    }

    engine.mark_observed(&anchor3);
    engine.stabilize();

    assert_eq!(engine.dirty_marks.borrow().len(), 0);
}

#[test]
fn update_dirty_marks_should_not_drop_vec_capacity() {
    ////////////////////////////////////////////////////////////////////////////////
    // 回归测试：锁定 dirty_marks 的 scratch 复用策略
    //
    // 背景：
    // - 旧实现使用 `mem::take(&mut dirty_marks)` 会把 dirty_marks 替换成全新 Vec(容量=0)；
    // - 在高频 set/dirty 场景下,这会导致 dirty_marks 每轮都重新扩容,在 pprof 中放大为
    //   `alloc::raw_vec::RawVecInner::finish_grow` 热点。
    //
    // 期望：
    // - `update_dirty_marks()` 消费队列后,dirty_marks 的 capacity 应保留,避免下一轮 push 再分配。
    ////////////////////////////////////////////////////////////////////////////////
    let mut engine = Engine::new();

    // 用一个稳定 token 反复填充 dirty_marks,只为了撑大 capacity。
    let v = Var::new(1u32);
    let watch = v.watch();
    let token = watch.token();

    {
        // 先把容量拉大,确保能观察到“是否被重置为 0”。
        let mut marks = engine.dirty_marks.borrow_mut();
        marks.reserve(1024);
        let cap_before = marks.capacity();
        marks.extend(std::iter::repeat(token).take(512));
        drop(marks);

        // 只跑 update_dirty_marks: 它会 drain 本轮 dirty_marks,并把节点入队,但不会 stabilize。
        engine.update_dirty_marks();

        // dirty_marks 作为“可继续 push 的共享队列”,应当保持容量,不能退化回 0。
        let marks_after = engine.dirty_marks.borrow();
        assert_eq!(marks_after.len(), 0);
        assert!(
            marks_after.capacity() >= cap_before,
            "dirty_marks capacity 被意外丢弃: before={cap_before} after={}",
            marks_after.capacity()
        );
    }
}

#[test]
fn stabilize_consumes_dirty_marks_created_during_stabilize() {
    ////////////////////////////////////////////////////////////////////////////////
    // 回归测试：锁定“方案A”的关键语义
    //
    // 现象：
    // - 某些 Anchor 在 poll_updated 期间会调用外部 `Var::set`（例如 CSS shaper 写入 layout.w/h）。
    // - 这些 set 只会把 dirty_marks 追加进队列；如果 stabilize 只跑一轮，
    //   那么本次 `Engine::get()` 可能返回“中间态”（需要下一次 get 才能看到最终值）。
    //
    // 期望：
    // - `Engine::stabilize()` 需要在同一次 get 内继续吃掉 stabilize 期间新增的 dirty_marks，
    //   直到收敛，从而返回最终值。
    ////////////////////////////////////////////////////////////////////////////////
    let mut engine = Engine::new();

    // 1) 被写入的目标 Var（模拟 layout.w/h）
    let width = Var::new(0usize);

    // 2) 触发器 Var：当它变为 true 时，在 map 闭包里写入 width
    let trigger = Var::new(false);

    // 3) 触发器 Anchor：在 stabilize 期间执行 side-effect（写入 width）
    let trigger_anchor = trigger.watch().map({
        let width = width.clone();
        move |flag: &bool| {
            if *flag {
                width.set(1);
            }
            // 返回值本身不重要；我们只用它来保证该 Anchor 会被计算。
            0usize
        }
    });

    // 4) 输出 Anchor：读取 width 的值（我们断言第二次 get 就应当看到 1）
    let out = (&width.watch(), &trigger_anchor).map(|w, _| *w);

    // 首次 get：建立 dirty_handle（否则 set 不会 mark_dirty）
    assert_eq!(engine.get(&out), 0);

    // 第二次 get：在 stabilize 期间会触发 width.set(1)，并要求同一次 get 内收敛到 1
    trigger.set(true);
    assert_eq!(engine.get(&out), 1);
}

#[test]
fn peek_value_respects_ready() {
    let mut engine = Engine::new();
    let (anchor_watch, anchor_setter) = {
        let var = crate::expert::Var::new(1i32);
        (var.watch(), var)
    };
    let derived = anchor_watch.map(|v| v + 1);

    // 首次 get 驱动计算，随后可直接 peek。
    assert_eq!(engine.get(&derived), 2);
    assert_eq!(engine.peek_value(&derived), Some(2));

    // set 后：在 stabilize 之前 peek 必须返回 None（避免读到过期缓存）。
    anchor_setter.set(5);
    assert!(engine.peek_value(&derived).is_none());

    // stabilize 后再次读取，peek 与 get 保持一致。
    assert_eq!(engine.get(&derived), 6);
    assert_eq!(engine.peek_value(&derived), Some(6));
}

#[test]
fn is_token_alive_reflects_drop_and_remove() {
    ////////////////////////////////////////////////////////////////////////////////
    // NOTE:
    // - `AnchorToken(NodeKey)` 是弱引用：handle_count 归零后会触发 free/remove；
    // - 上层（emg_element）会用 `engine.is_token_alive(token)` 过滤 backfill/patch 中的 stale token；
    // - 该测试用于锁定 `is_token_alive` 的语义：drop 后应变为 false。
    ////////////////////////////////////////////////////////////////////////////////
    let engine = Engine::new();

    let var = Var::new(1i32);
    let watch = var.watch();
    let token = watch.token();

    // 节点仍被 handle 持有时应为 alive。
    assert!(
        engine.is_token_alive(token),
        "节点仍被 handle 持有时应为 alive"
    );

    // drop 掉最后一个 handle（Var 自身 + watch 克隆）后，token 应当失效（anchor 置空/进入 free list）。
    drop(watch);
    drop(var);
    assert!(
        !engine.is_token_alive(token),
        "handle_count 归零并 free/remove 后应为 not alive"
    );
}

#[test]
fn test_cutoff_simple_observed() {
    let mut engine = Engine::new();
    let (v, v_setter) = {
        let var = crate::expert::Var::new(100i32);
        (var.watch(), var)
    };
    let mut old_val = 0i32;
    let post_cutoff = v
        .cutoff(move |new_val| {
            if (old_val - *new_val).abs() < 50 {
                false
            } else {
                old_val = *new_val;
                true
            }
        })
        .map(|v| *v + 10);
    engine.mark_observed(&post_cutoff);
    assert_eq!(engine.get(&post_cutoff), 110);
    v_setter.set(125);
    assert_eq!(engine.get(&post_cutoff), 110);
    v_setter.set(151);
    assert_eq!(engine.get(&post_cutoff), 161);
    v_setter.set(125);
    assert_eq!(engine.get(&post_cutoff), 161);
}

#[test]
fn test_cutoff_simple_unobserved() {
    let mut engine = Engine::new();
    let (v, v_setter) = {
        let var = crate::expert::Var::new(100i32);
        (var.watch(), var)
    };
    let mut old_val = 0i32;
    let post_cutoff = v
        .cutoff(move |new_val| {
            if (old_val - *new_val).abs() < 50 {
                false
            } else {
                old_val = *new_val;
                true
            }
        })
        .map(|v| *v + 10);
    assert_eq!(engine.get(&post_cutoff), 110);
    v_setter.set(125);
    assert_eq!(engine.get(&post_cutoff), 110);
    v_setter.set(151);
    assert_eq!(engine.get(&post_cutoff), 161);
    v_setter.set(125);
    assert_eq!(engine.get(&post_cutoff), 161);
}

#[test]
fn test_refmap_simple() {
    #[derive(PartialEq, Debug)]
    struct NoClone(usize);

    let mut engine = Engine::new();
    let (v, _) = {
        let var = crate::expert::Var::new((NoClone(1), NoClone(2)));
        (var.watch(), var)
    };
    let a = v.refmap(|(a, _)| a);
    let b = v.refmap(|(_, b)| b);
    let a_correct = a.map(|a| a == &NoClone(1));
    let b_correct = b.map(|b| b == &NoClone(2));
    assert!(engine.get(&a_correct));
    assert!(engine.get(&b_correct));
}

#[test]
fn test_split_simple() {
    let mut engine = Engine::new();
    let (v, _) = {
        let var = crate::expert::Var::new((1usize, 2usize, 3usize));
        (var.watch(), var)
    };
    let (a, b, c) = v.split();
    assert_eq!(engine.get(&a), 1);
    assert_eq!(engine.get(&b), 2);
    assert_eq!(engine.get(&c), 3);
}

#[test]
fn split_should_use_map_not_refmap() {
    ////////////////////////////////////////////////////////////////////////////////
    // NOTE:
    // - split 过去基于 refmap 做字段投影：输出借用自输入；
    // - 在 token 失效/GC 场景里，refmap 的 output() 需要 ctx.get()，容易触发 panic；
    // - 该测试用于锁定行为：split 必须走 map + clone（owned 缓存），以便安全降级。
    ////////////////////////////////////////////////////////////////////////////////
    let mut engine = Engine::new();
    let (v, _) = {
        let var = crate::expert::Var::new((1usize, 2usize));
        (var.watch(), var)
    };
    let (a, b) = v.split();

    // 先驱动一次计算，确保节点都已挂载并可导出依赖图。
    assert_eq!(engine.get(&a), 1);
    assert_eq!(engine.get(&b), 2);

    // 导出的 DOT 标签里会包含 AnchorInner 的 debug name。
    // 这里我们只关心“不能出现 refmap”，避免未来回归到不安全实现。
    let dot = engine.export_dot_from_tokens(&[a.token()]);
    assert!(
        dot.contains("map"),
        "split 派生节点应当包含 map 调试名，dot={dot}"
    );
    assert!(
        !dot.contains("refmap"),
        "split 派生节点不应再包含 refmap，dot={dot}"
    );
}

#[test]
fn test_map_simple() {
    let mut engine = Engine::new();
    let (v1, _v1_setter) = {
        let var = crate::expert::Var::new(1usize);
        (var.watch(), var)
    };
    let (v2, _v2_setter) = {
        let var = crate::expert::Var::new(123usize);
        (var.watch(), var)
    };
    let _a2 = v1.map(|num1| {
        println!("a: adding to {:?}", num1);
        *num1
    });
    let a = MultiAnchor::map((&v1, &v2), |num1, num2| num1 + num2);

    let b = MultiAnchor::map((&v1, &a, &v2), |num1, num2, num3| num1 + num2 + num3);
    engine.mark_observed(&b);
    engine.stabilize();
    assert_eq!(engine.get(&b), 248);
}

#[test]
fn test_then_simple() {
    let mut engine = Engine::new();
    let (v1, v1_setter) = {
        let var = crate::expert::Var::new(true);
        (var.watch(), var)
    };
    let (v2, _v2_setter) = {
        let var = crate::expert::Var::new(10usize);
        (var.watch(), var)
    };
    let (v3, _v3_setter) = {
        let var = crate::expert::Var::new(20usize);
        (var.watch(), var)
    };
    let a = v1.then(move |val| if *val { v2.clone() } else { v3.clone() });
    engine.mark_observed(&a);
    engine.stabilize();
    assert_eq!(engine.get(&a), 10);

    v1_setter.set(false);
    engine.stabilize();
    assert_eq!(engine.get(&a), 20);
}

#[test]
fn test_observed_marking() {
    use crate::singlethread::ObservedState;

    let mut engine = Engine::new();
    let (v1, _v1_setter) = {
        let var = crate::expert::Var::new(1usize);
        (var.watch(), var)
    };
    let a = v1.map(|num1| *num1 + 1);
    let b = a.map(|num1| *num1 + 2);
    let c = b.map(|num1| *num1 + 3);
    engine.mark_observed(&a);
    engine.mark_observed(&c);

    assert_eq!(ObservedState::Unnecessary, engine.check_observed(&v1));
    assert_eq!(ObservedState::Observed, engine.check_observed(&a));
    assert_eq!(ObservedState::Unnecessary, engine.check_observed(&b));
    assert_eq!(ObservedState::Observed, engine.check_observed(&c));

    engine.stabilize();

    assert_eq!(ObservedState::Necessary, engine.check_observed(&v1));
    assert_eq!(ObservedState::Observed, engine.check_observed(&a));
    assert_eq!(ObservedState::Necessary, engine.check_observed(&b));
    assert_eq!(ObservedState::Observed, engine.check_observed(&c));

    engine.mark_unobserved(&c);

    assert_eq!(ObservedState::Necessary, engine.check_observed(&v1));
    assert_eq!(ObservedState::Observed, engine.check_observed(&a));
    assert_eq!(ObservedState::Unnecessary, engine.check_observed(&b));
    assert_eq!(ObservedState::Unnecessary, engine.check_observed(&c));

    engine.mark_unobserved(&a);

    assert_eq!(ObservedState::Unnecessary, engine.check_observed(&v1));
    assert_eq!(ObservedState::Unnecessary, engine.check_observed(&a));
    assert_eq!(ObservedState::Unnecessary, engine.check_observed(&b));
    assert_eq!(ObservedState::Unnecessary, engine.check_observed(&c));
}

#[test]
fn test_mark_unobserved_then_mutate_recomputes_on_reobserve_and_get() {
    use crate::singlethread::{Engine, Var};
    let mut engine = Engine::new();
    let setter = Var::new(1_i32);
    let a = setter.watch().map(|x| *x + 1);
    let b = a.map(|x| *x * 10);

    engine.mark_observed(&b);
    assert_eq!(engine.get(&b), 20);

    // Unobserve severs child->parent clean_parents links; node must still mark itself
    // dirty/Needed so mutations while unobserved take effect on re-observe or pull get.
    engine.mark_unobserved(&b);
    setter.set(5);
    engine.mark_observed(&b);
    assert_eq!(engine.get(&b), 60);

    engine.mark_unobserved(&b);
    setter.set(9);
    assert_eq!(engine.get(&b), 100);
}

#[test]
fn test_garbage_collection_wont_panic() {
    let mut engine = Engine::new();
    let (v1, _v1_setter) = {
        let var = crate::expert::Var::new(1usize);
        (var.watch(), var)
    };
    engine.get(&v1);
    std::mem::drop(v1);
    engine.stabilize();
}

#[test]
fn test_readme_example() {
    // example
    use crate::singlethread::{Engine, MultiAnchor, Var};
    let mut engine = Engine::new();

    // create a couple `Var`s
    let (my_name, my_name_updater) = {
        let var = Var::new("Bob".to_string());
        (var.watch(), var)
    };
    let (my_unread, my_unread_updater) = {
        let var = Var::new(999usize);
        (var.watch(), var)
    };

    // `my_name` is a `Var`, our first type of `Anchor`. we can pull an `Anchor`'s value out with our `engine`:
    assert_eq!(&engine.get(&my_name), "Bob");
    assert_eq!(engine.get(&my_unread), 999);

    // we can create a new `Anchor` from another one using `map`. The function won't actually run until absolutely necessary.
    // also feel free to clone an `Anchor` — the clones will all refer to the same inner state
    let my_greeting = my_name.clone().map(|name| {
        println!("calculating name!");
        format!("Hello, {}!", name)
    });
    assert_eq!(engine.get(&my_greeting), "Hello, Bob!"); // prints "calculating name!"

    // we can update a `Var` with its updater. values are cached unless one of its dependencies changes
    assert_eq!(engine.get(&my_greeting), "Hello, Bob!"); // doesn't print anything
    my_name_updater.set("Robo".to_string());
    assert_eq!(engine.get(&my_greeting), "Hello, Robo!"); // prints "calculating name!"

    // a `map` can take values from multiple `Anchor`s. just use tuples:
    let header = (&my_greeting, &my_unread)
        .map(|greeting, unread| format!("{} You have {} new messages.", greeting, unread));
    assert_eq!(
        engine.get(&header),
        "Hello, Robo! You have 999 new messages."
    );

    // just like a future, you can dynamically decide which `Anchor` to use with `then`:
    let (insulting_name, _) = {
        let var = Var::new("Lazybum".to_string());
        (var.watch(), var)
    };
    let dynamic_name = my_unread.then(move |unread| {
        // only use the user's real name if the have less than 100 messages in their inbox
        if *unread < 100 {
            my_name.clone()
        } else {
            insulting_name.clone()
        }
    });
    assert_eq!(engine.get(&dynamic_name), "Lazybum");
    my_unread_updater.set(50);
    assert_eq!(engine.get(&dynamic_name), "Robo");
}

// ────────────────────────────────────────────────────────────────────────────
// S2: stale-anchor UB 最小复现(布局无关靶子, 供 Miri 擒获)
//
// 模拟真实崩溃场景的链形态(for_each_state insert_middle):
// - 链 1(paint 形态): Either 由开关驱动切换 — "有 builder"分支每次 poll 重建
//   MapMut 双输入链(paint_ctx_sa 形态), 切换时旧 either_anchor 被 unrequest+drop
//   (级联 free 旧链); "无 builder"分支回落常量 anchor。
// - 链 2(layout 形态): 4 输入 Map(to_layout_override 形态), 输入同批 churn。
// - 每轮 set 全部输入 + get 两条链(推 stabilize, 触发挂起/唤醒时序)。
// ────────────────────────────────────────────────────────────────────────────
#[test]
fn s2_either_churn_repro() {
    use crate::expert::ValOrAnchor;

    let mut engine = Engine::new();

    // —— 链 1 输入 ——
    let (builder_on_var, builder_on_setter) = {
        let v = Var::new(false);
        (v.watch(), v)
    };
    let (ws_var, ws_setter) = {
        let v = Var::new(0u64);
        (v.watch(), v)
    };
    // "父级 painter"常量(无 builder 时的回落)
    let incoming = crate::expert::Anchor::constant(7u64);

    // either 闭包: 每次切换构造全新 MapMut 链(模拟 paint_ctx_sa 的重建)
    let ws_for_chain = ws_var.clone();
    let inc_for_none = incoming.clone();
    let painter_sa = builder_on_var.either(move |on| {
        if *on {
            ValOrAnchor::Anchor(
                (&incoming, &ws_for_chain).map_mut(0u64, |out, _painter, ws| {
                    let next = *ws + 1;
                    let changed = *out != next;
                    *out = next;
                    changed
                }),
            )
        } else {
            ValOrAnchor::Anchor(inc_for_none.clone())
        }
    });

    // —— 链 2(layout 形态: 4 输入 Map)——
    let (a_var, a_setter) = {
        let v = Var::new(0.0f32);
        (v.watch(), v)
    };
    let (b_var, b_setter) = {
        let v = Var::new(0.0f32);
        (v.watch(), v)
    };
    let (c_var, c_setter) = {
        let v = Var::new((0.0f32, 0.0f32));
        (v.watch(), v)
    };
    let (d_var, d_setter) = {
        let v = Var::new(0u64);
        (v.watch(), v)
    };
    let layout_sa =
        (&a_var, &b_var, &c_var, &d_var).map(|a, b, c, d| a + b + c.0 + c.1 + *d as f32);

    // —— 子层(跨节点引用, 还原崩溃栈形态): N 个并发子 MapMut, painter 输入 = 同一个父 Either ——
    // 真实链路: 每个列表 item 的 paint_ctx_sa 都引用父 local_painter_sa; 子 poll 时
    // get(父 Either) -> Either::output -> get(either_anchor) 正是崩溃路径。
    const CHILD_N: usize = 20;
    let child_ws_vars: Vec<_> = (0..CHILD_N)
        .map(|k| {
            let v = Var::new(k as u64);
            (v.watch(), v)
        })
        .collect();
    let child_maps: Vec<_> = child_ws_vars
        .iter()
        .map(|(ws, _setter)| {
            (&painter_sa, ws).map_mut(0u64, |out, parent_painter, child_ws| {
                let next = *parent_painter + *child_ws;
                let changed = *out != next;
                *out = next;
                changed
            })
        })
        .collect();

    // —— churn: 交替切换 + 全输入变化 + 读取(推 stabilize)——
    let rounds = emg_debug_env::raw("S2_ROUNDS")
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(600);
    let mut last_painter = 0u64;
    let mut last_layout = 0.0f32;
    let mut last_child = 0u64;
    for i in 0..rounds {
        builder_on_setter.set(i % 2 == 0);
        ws_setter.set(i as u64);
        for (k, (_ws, setter)) in child_ws_vars.iter().enumerate() {
            setter.set(i as u64 * 3 + k as u64);
        }
        a_setter.set(i as f32 * 0.1);
        b_setter.set(i as f32 * 0.2);
        c_setter.set((i as f32 * 0.3, i as f32 * 0.4));
        d_setter.set(i as u64);
        last_painter = engine.get(&painter_sa);
        last_layout = engine.get(&layout_sa);
        last_child = engine.get(&child_maps[CHILD_N - 1]);
    }
    // 防优化: 输出参与断言
    assert!(last_painter > 0, "last_painter={last_painter}");
    assert!(last_layout > 0.0, "last_layout={last_layout}");
    assert!(last_child > 0, "last_child={last_child}");
}

// ─────────────────────────────────────────────────────────────────────────────
// R 战役(级联 Drop 递归迭代化)回归:
// - 旧实现: 释放一条长链时, AnchorHandle::drop → free → NodeStore::remove →
//   原地 drop anchor 对象 → 字段析构同步触发下游 handle 归零 → 递归 remove —
//   栈深线性于链长, 8MB 主线程栈在万级链长必爆。
// - 新实现: anchor 对象入 pending_anchor_drops 队列, 最外层 drain 循环逐个
//   析构 — 栈深 O(1)。本测试在**主测试线程**(默认 2MB 栈)上构造 5 万层链,
//   旧实现必爆栈, 新实现必须正常完成。
// ─────────────────────────────────────────────────────────────────────────────
#[test]
fn deep_anchor_chain_drop_should_not_recurse_overflow() {
    const CHAIN_LEN: usize = 50_000;

    // 先初始化引擎(DEFAULT_MOUNTER 由 Engine::new() 设置)。
    let mut engine = Engine::new();

    // 构造 CHAIN_LEN 层链: 每层 map 在上一层输出上 +1。
    let root: Anchor<u64> = Var::new(1u64).watch();
    let mut cur = root;
    for _ in 0..CHAIN_LEN {
        cur = cur.map(|v: &u64| v.wrapping_add(1));
    }
    // 消费一次, 确保链已实例化且值正确。
    let value = engine.get(&cur);
    assert_eq!(value, CHAIN_LEN as u64 + 1, "链末端值 = 初值1 + 每层+1");
    // drop 整条链: 释放 cur 后, 上游全部 handle 归零。
    // 旧实现在此处(或 drop 完成的级联中)栈溢出; 新实现必须正常返回。
    drop(cur);
}

#[test]
fn b1_mark_dirty0_diamond_dag_linear_visits_and_notifies_all_edges() {
    use crate::expert::{AnchorHandle, AnchorInner, OutputContext, Poll, UpdateContext};
    use std::cell::Cell;
    use std::collections::HashMap;
    use std::rc::Rc;

    struct DiamondJoin {
        left: Anchor<u64>,
        right: Anchor<u64>,
        val: u64,
        stale: bool,
        dirty_calls: Rc<Cell<usize>>,
        dirty_edges: Rc<RefCell<HashMap<crate::singlethread::AnchorToken, usize>>>,
    }

    impl AnchorInner<Engine> for DiamondJoin {
        type Output = u64;

        fn dirty(&mut self, edge: &<crate::singlethread::AnchorHandle as AnchorHandle>::Token) {
            self.dirty_calls.set(self.dirty_calls.get() + 1);
            *self.dirty_edges.borrow_mut().entry(*edge).or_insert(0) += 1;
            self.stale = true;
        }

        fn poll_updated<G: UpdateContext<Engine = Engine>>(&mut self, ctx: &mut G) -> Poll {
            if !self.stale {
                return Poll::Unchanged;
            }
            let pl = ctx.request(&self.left, true);
            let pr = ctx.request(&self.right, true);
            if pl.is_waiting() || pr.is_waiting() {
                return Poll::Pending;
            }
            self.stale = false;
            let next = ctx.get(&self.left).wrapping_add(*ctx.get(&self.right));
            if next != self.val {
                self.val = next;
                Poll::Updated
            } else {
                Poll::Unchanged
            }
        }

        fn output<'slf, 'out, G: OutputContext<'out, Engine = Engine>>(
            &'slf self,
            _ctx: &mut G,
        ) -> &'out Self::Output
        where
            'slf: 'out,
        {
            &self.val
        }
    }

    const LAYERS: usize = 20; // 2^20 = 1,048,576 条路径，但只有 61 个节点、80 条边
    for observed in [true, false] {
        let mut engine = Engine::new();
        let root = Var::new(1u64);
        let mut cur = root.watch();
        let dirty_calls = Rc::new(Cell::new(0));
        let dirty_edges = Rc::new(RefCell::new(HashMap::new()));
        let mut expected_edges = Vec::new();

        for _ in 0..LAYERS {
            let left = cur.map(|x| x.wrapping_add(1));
            let right = cur.map(|x| x.wrapping_add(2));
            expected_edges.push(left.token());
            expected_edges.push(right.token());
            cur = <Engine as crate::expert::Engine>::mount(DiamondJoin {
                left,
                right,
                val: 0,
                stale: true,
                dirty_calls: dirty_calls.clone(),
                dirty_edges: dirty_edges.clone(),
            });
        }

        if observed {
            engine.mark_observed(&cur);
        }
        let v1 = engine.get(&cur);
        assert!(v1 > 0);

        dirty_calls.set(0);
        dirty_edges.borrow_mut().clear();

        // 触发一次 root 变更：
        // - 若 B1 未修复（Observed 下反复递归已 Pending 父节点），这里将走 2^20 次以上遍历/爆栈；
        // - 修复后：
        //   - Observed 下在 `update_dirty_marks()` 阶段即完成全图 O(V+E) 传播，40 条入边各收到 1 次 dirty；
        //   - Unnecessary 下 `update_dirty_marks()` 将直接父边入队（不向上递归），随后 `get(&cur)` 收敛后
        //     40 条入边同样各收到恰好 1 次 dirty。
        root.set(2);
        engine.update_dirty_marks();

        if observed {
            assert_eq!(
                dirty_calls.get(),
                LAYERS * 2,
                "observed={observed}: 菱形 DAG 下每条入边应恰好收到 1 次 dirty"
            );
            let edges_map = dirty_edges.borrow();
            for tok in &expected_edges {
                assert_eq!(
                    edges_map.get(tok).copied(),
                    Some(1),
                    "observed={observed}: 入边 {tok:?} 必须收到恰好 1 次 dirty"
                );
            }
        }

        let v2 = engine.get(&cur);
        assert_ne!(v2, v1);

        if !observed {
            assert_eq!(
                dirty_calls.get(),
                LAYERS * 2,
                "observed={observed}: 菱形 DAG 收敛后每条入边应恰好收到 1 次 dirty"
            );
            let edges_map = dirty_edges.borrow();
            for tok in &expected_edges {
                assert_eq!(
                    edges_map.get(tok).copied(),
                    Some(1),
                    "observed={observed}: 入边 {tok:?} 必须收到恰好 1 次 dirty"
                );
            }
        }
    }
}

#[test]
fn b1_unnecessary_parent_edge_queues_immediate_parent_without_recursing_above() {
    let mut engine = Engine::new();
    let root = Var::new(1u64);
    let mid = root.watch().map(|v| *v + 10);
    let top = mid.map(|v| *v * 2);

    assert_eq!(engine.get(&top), 22);

    root.set(2);
    engine.update_dirty_marks();

    // skip_self=false 从 root 触发：root(Unnecessary, Ready) 标 Needed 并向直接父边 mid 传播；
    // mid(Unnecessary) 经 parent edge 到达，应直接入队 Pending（不再向上把 top 标 Needed）。
    engine.graph.with(|g| {
        let root_node = g.get(root.watch().token()).unwrap();
        let mid_node = g.get(mid.token()).unwrap();
        let top_node = g.get(top.token()).unwrap();
        assert_eq!(crate::singlethread::graph2::recalc_state(root_node), crate::singlethread::graph2::RecalcState::Pending);
        assert_eq!(crate::singlethread::graph2::recalc_state(mid_node), crate::singlethread::graph2::RecalcState::Pending);
        assert_eq!(crate::singlethread::graph2::recalc_state(top_node), crate::singlethread::graph2::RecalcState::Ready);
    });

    assert_eq!(engine.get(&top), 24);
}

#[test]
fn b5_pending_free_does_not_force_stabilize_convergence_spin() {
    let mut engine = Engine::new();
    let ready_var = Var::new(42u32);
    let ready = ready_var.watch();
    assert_eq!(engine.get(&ready), 42);

    // 构造一个被标记为 recalcing=true 的节点并 drop，使其留在 pending_free 队列中。
    let pinned_var = Var::new(99u32);
    let pinned_watch = pinned_var.watch();
    let pinned_token = pinned_watch.token();
    engine.graph.with(|g| {
        let n = g.get(pinned_token).unwrap();
        n.recalcing.set(true);
    });
    drop(pinned_watch);
    drop(pinned_var);

    // B5: pending_free 非空时不应阻塞 fast_path_ready_value / has_pending_work。
    assert!(!engine.has_pending_work());
    assert_eq!(engine.fast_path_ready_value(&ready), Some(42));

    let before = crate::singlethread::waiting_stats_snapshot();
    assert_eq!(engine.get(&ready), 42);
    engine.stabilize();
    let after = crate::singlethread::waiting_stats_snapshot();

    // stabilize 只应执行 1 轮（index 0 +1），不应跑满 8 轮（index 7/8 不应增加）。
    assert_eq!(
        after.stabilize_rounds[0] - before.stabilize_rounds[0],
        1,
        "pending_free 非空时 stabilize 应在 1 轮内收敛"
    );
    assert_eq!(after.stabilize_rounds[7], before.stabilize_rounds[7]);
    assert_eq!(after.stabilize_rounds[8], before.stabilize_rounds[8]);

    // 清理 pinned 节点的 recalcing 标记以便正常回收。
    unsafe { pinned_token.ptr.lookup_unchecked() }
        .recalcing
        .set(false);
    engine.stabilize();
    assert_eq!(engine.slotmap_gc_stats().pending_free, 0);
}

#[test]
fn b1_unnecessary_chain_mid_stabilize_observe_unobserve_and_necessary_false() {
    use crate::expert::{AnchorHandle, AnchorInner, Engine as EngineTrait, OutputContext, Poll, UpdateContext};

    // 1) Var -> Unnecessary_A -> Unnecessary_B -> Necessary_C (via Then switching mid-stabilize + engine.get(&B))
    let mut engine = Engine::new();
    let v = Var::new(1u64);
    let a = v.watch().map(|x| *x + 1);
    let b = a.map(|x| *x * 10);
    let alt = Anchor::constant(999u64);
    let sel = Var::new(false);

    let c = sel.watch().then({
        let b = b.clone();
        let alt = alt.clone();
        move |s| if *s { b.clone() } else { alt.clone() }
    });
    engine.mark_observed(&c);

    assert_eq!(engine.get(&b), 20);
    assert_eq!(engine.get(&c), 999);

    v.set(2);
    sel.set(true);
    assert_eq!(engine.get(&c), 30, "v then sel: B observed mid-stabilize");

    v.set(3);
    sel.set(false);
    assert_eq!(engine.get(&c), 999, "sel unobserved mid-stabilize");
    assert_eq!(engine.get(&b), 40, "pulling B directly via engine.get after unobserve");

    sel.set(true);
    v.set(4);
    assert_eq!(engine.get(&c), 50, "sel then v: B observed mid-stabilize");

    // 2) Var -> Unnecessary_A -> Unnecessary_B -> Observed_C (necessary = false)
    struct WeakParent {
        child: Anchor<u64>,
        val: u64,
        stale: bool,
    }
    impl AnchorInner<Engine> for WeakParent {
        type Output = u64;
        fn dirty(&mut self, _edge: &<crate::singlethread::AnchorHandle as AnchorHandle>::Token) {
            self.stale = true;
        }
        fn poll_updated<G: UpdateContext<Engine = Engine>>(&mut self, ctx: &mut G) -> Poll {
            if !self.stale {
                return Poll::Unchanged;
            }
            let p = ctx.request(&self.child, false);
            if p.is_waiting() {
                return Poll::Pending;
            }
            self.stale = false;
            let next = *ctx.get(&self.child) + 5;
            if next != self.val {
                self.val = next;
                Poll::Updated
            } else {
                Poll::Unchanged
            }
        }
        fn output<'slf, 'out, G: OutputContext<'out, Engine = Engine>>(
            &'slf self,
            _ctx: &mut G,
        ) -> &'out Self::Output
        where
            'slf: 'out,
        {
            &self.val
        }
    }

    let mut engine2 = Engine::new();
    let v2 = Var::new(1u64);
    let a2 = v2.watch().map(|x| *x + 1);
    let b2 = a2.map(|x| *x * 10);
    let c2 = <Engine as EngineTrait>::mount(WeakParent {
        child: b2,
        val: 0,
        stale: true,
    });
    engine2.mark_observed(&c2);
    assert_eq!(engine2.get(&c2), 25);

    v2.set(2);
    assert_eq!(engine2.get(&c2), 35);

    v2.set(3);
    assert_eq!(engine2.get(&c2), 45);
}

#[test]
fn b2_cascading_drop_inside_retry_pending_free_and_flush_retired() {
    use crate::expert::{AnchorHandle, AnchorInner, Engine as EngineTrait, OutputContext, Poll, UpdateContext};
    use std::rc::Rc;

    struct HolderAnchor {
        _held: Option<Anchor<u64>>,
        val: u64,
        on_drop: Option<Box<dyn FnMut()>>,
    }
    impl Drop for HolderAnchor {
        fn drop(&mut self) {
            if let Some(mut f) = self.on_drop.take() {
                f();
            }
        }
    }
    impl AnchorInner<Engine> for HolderAnchor {
        type Output = u64;
        fn dirty(&mut self, _edge: &<crate::singlethread::AnchorHandle as AnchorHandle>::Token) {}
        fn poll_updated<G: UpdateContext<Engine = Engine>>(&mut self, _ctx: &mut G) -> Poll {
            Poll::Updated
        }
        fn output<'slf, 'out, G: OutputContext<'out, Engine = Engine>>(
            &'slf self,
            _ctx: &mut G,
        ) -> &'out Self::Output
        where
            'slf: 'out,
        {
            &self.val
        }
    }

    // Subcase A: P starts in pending_free (recalcing=true -> gc_skipped), unblocks,
    // retry_pending_free frees P, which drops child C (recalcing=true -> enqueue_free_retry).
    let mut engine = Engine::new();
    let c_var = Var::new(7u64);
    let c_watch = c_var.watch();
    let c_token = c_watch.token();
    drop(c_var);

    let p = <Engine as EngineTrait>::mount(HolderAnchor {
        _held: Some(c_watch),
        val: 1,
        on_drop: None,
    });
    let p_token = p.token();

    unsafe { p_token.ptr.lookup_unchecked() }.recalcing.set(true);
    unsafe { c_token.ptr.lookup_unchecked() }.recalcing.set(true);
    drop(p);
    assert_eq!(engine.slotmap_gc_stats().pending_free, 1);
    assert_eq!(engine.slotmap_gc_stats().gc_skipped, 1);

    unsafe { p_token.ptr.lookup_unchecked() }.recalcing.set(false);
    engine.stabilize();
    let gc1 = engine.slotmap_gc_stats();
    assert_eq!(gc1.pending_free, 1, "级联 drop 的子锚 C 应进入 pending_free");
    assert_eq!(engine.metrics_snapshot().active_nodes, 1);

    unsafe { c_token.ptr.lookup_unchecked() }.recalcing.set(false);
    engine.stabilize();
    let gc2 = engine.slotmap_gc_stats();
    assert_eq!(gc2.pending_free, 0);
    assert_eq!(engine.metrics_snapshot().active_nodes, 0);

    // Subcase B: flush_retired frees P2, whose Drop enters nested epoch & drops D (retire_free -> flush_retired),
    // and drops C2 (recalcing=true -> enqueue_free_retry).
    let c2_var = Var::new(11u64);
    let c2_watch = c2_var.watch();
    let c2_token = c2_watch.token();
    drop(c2_var);

    let d_var = Var::new(22u64);
    let d_watch = d_var.watch();
    drop(d_var);

    let engine_rc = Rc::new(RefCell::new(engine));
    let d_slot = Rc::new(RefCell::new(Some(d_watch)));
    let engine_for_drop = engine_rc.clone();
    let d_for_drop = d_slot.clone();

    let p2 = <Engine as EngineTrait>::mount(HolderAnchor {
        _held: Some(c2_watch),
        val: 2,
        on_drop: Some(Box::new(move || {
            let epoch_inner = engine_for_drop.borrow().enter_epoch();
            drop(d_for_drop.borrow_mut().take());
            drop(epoch_inner);
        })),
    });

    unsafe { c2_token.ptr.lookup_unchecked() }.recalcing.set(true);
    let epoch_outer = engine_rc.borrow().enter_epoch();
    drop(p2);
    assert_eq!(engine_rc.borrow().slotmap_gc_stats().retired_free, 1);
    drop(epoch_outer);

    let gc3 = engine_rc.borrow().slotmap_gc_stats();
    assert_eq!(gc3.retired_free, 0);
    assert_eq!(gc3.pending_free, 1);
    assert_eq!(engine_rc.borrow().metrics_snapshot().active_nodes, 1);

    unsafe { c2_token.ptr.lookup_unchecked() }.recalcing.set(false);
    engine_rc.borrow_mut().stabilize();
    assert_eq!(engine_rc.borrow().slotmap_gc_stats().pending_free, 0);
    assert_eq!(engine_rc.borrow().metrics_snapshot().active_nodes, 0);
}

#[test]
fn e_self_drop_during_poll_updated_increments_gc_skipped_and_reclaims() {
    use crate::expert::{AnchorHandle, AnchorInner, Engine as EngineTrait, OutputContext, Poll, UpdateContext};
    use std::rc::Rc;

    struct SelfDroppingAnchor {
        self_slot: Rc<RefCell<Option<Anchor<u64>>>>,
        val: u64,
        stale: bool,
        emit_updated: bool,
    }
    impl AnchorInner<Engine> for SelfDroppingAnchor {
        type Output = u64;
        fn dirty(&mut self, _edge: &<crate::singlethread::AnchorHandle as AnchorHandle>::Token) {
            self.stale = true;
        }
        fn poll_updated<G: UpdateContext<Engine = Engine>>(&mut self, _ctx: &mut G) -> Poll {
            if !self.stale {
                return Poll::Unchanged;
            }
            self.stale = false;
            let dropped = self.self_slot.borrow_mut().take();
            drop(dropped);
            self.val += 1;
            if self.emit_updated {
                Poll::Updated
            } else {
                Poll::Unchanged
            }
        }
        fn output<'slf, 'out, G: OutputContext<'out, Engine = Engine>>(
            &'slf self,
            _ctx: &mut G,
        ) -> &'out Self::Output
        where
            'slf: 'out,
        {
            &self.val
        }
    }

    for emit_updated in [true, false] {
        let mut engine = Engine::new();
        let slot: Rc<RefCell<Option<Anchor<u64>>>> = Rc::new(RefCell::new(None));
        let a = <Engine as EngineTrait>::mount(SelfDroppingAnchor {
            self_slot: slot.clone(),
            val: 10,
            stale: true,
            emit_updated,
        });
        engine.mark_observed(&a);
        *slot.borrow_mut() = Some(a);

        let gc_before = engine.slotmap_gc_stats();
        engine.stabilize();
        let gc_after = engine.slotmap_gc_stats();
        assert!(
            gc_after.gc_skipped > gc_before.gc_skipped,
            "emit_updated={emit_updated}: poll_updated 内自释放应递增 gc_skipped"
        );
        assert_eq!(gc_after.pending_free, 0);
        assert_eq!(engine.metrics_snapshot().active_nodes, 0);
    }
}

#[test]
fn debug_label_surfaces_in_node_info_dot_and_cleans_on_drop() {
    use emg_hasher::indexmap::IndexMap;

    let mut engine = Engine::new();
    let v = Var::new(10u32);
    let mapped = v.watch().map(|x| *x + 1);
    assert_eq!(engine.get(&mapped), 11);

    engine.set_debug_label(&mapped, "custom_mapped_node");
    assert_eq!(
        engine.debug_label(&mapped).as_deref(),
        Some("custom_mapped_node")
    );
    assert_eq!(engine.graph.debug_labels_len(), 1);

    // 1) Node::debug_info_text() 应包含自定义标签
    let info_text = engine
        .graph
        .with(|g| g.get(mapped.token()).unwrap().debug_info_text());
    assert!(
        info_text.contains("custom_mapped_node"),
        "debug_info_text 应包含自定义标签: {info_text}"
    );

    // 2) export_dot_from_tokens 应包含自定义标签
    let dot = engine.export_dot_from_tokens(&[mapped.token()]);
    assert!(
        dot.contains("custom_mapped_node"),
        "DOT 应包含自定义标签: {dot}"
    );

    // 3) export_dot_from_tokens_with_names 中调用方 names 优先级更高
    let mut names: IndexMap<crate::singlethread::AnchorToken, String> = IndexMap::default();
    names.insert(mapped.token(), "caller_override_name".to_string());
    let dot_named = engine.export_dot_from_tokens_with_names(&[mapped.token()], &names);
    assert!(dot_named.contains("caller_override_name"));
    assert!(!dot_named.contains("custom_mapped_node"));

    // 4) 节点 drop 回收后，NodeStore::remove 清理 debug_labels，且对死 token 设标签不泄漏
    let dead_anchor = std::mem::ManuallyDrop::new(unsafe { std::ptr::read(&mapped) });
    drop(mapped);
    assert!(!engine.is_token_alive(dead_anchor.token()));
    assert_eq!(engine.graph.debug_labels_len(), 0);
    engine.set_debug_label(&dead_anchor, "should_not_leak");
    assert_eq!(engine.debug_label(&dead_anchor), None);
    assert_eq!(engine.graph.debug_labels_len(), 0);
}
