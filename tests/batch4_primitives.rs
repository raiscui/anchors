use std::cell::Cell;
use std::rc::Rc;

use anchors::collections::{KeyedDictVar, KeyedSelectorHub};
use anchors::dict;
use anchors::expert::{MultiAnchor, ValOrAnchor, VarVOA};
use anchors::im_rc::vector;
use anchors::singlethread::{
    Engine, KeyedMemo, ObservedState, PollClock, Var, waiting_stats_snapshot,
};
use emg_hasher::indexmap::IndexMap;

#[test]
fn select_key_index_slice_cutoff_and_bounds() {
    let mut engine = Engine::new();

    // 1) Dict::select_key
    let d_var = Var::new(dict!(1u64 => 10u64, 2u64 => 20u64));
    let sel_1 = d_var.watch().select_key(1u64);
    let sel_missing = d_var.watch().select_key(99u64);

    let sel_1_evals = Rc::new(Cell::new(0usize));
    let sel_1_evals_c = sel_1_evals.clone();
    let derived_1 = sel_1.map(move |v| {
        sel_1_evals_c.set(sel_1_evals_c.get() + 1);
        v.unwrap_or(0) * 2
    });
    let missing_evals = Rc::new(Cell::new(0usize));
    let missing_evals_c = missing_evals.clone();
    let derived_missing = sel_missing.map(move |v| {
        missing_evals_c.set(missing_evals_c.get() + 1);
        v.unwrap_or(0)
    });

    assert_eq!(engine.get(&derived_1), 20);
    assert_eq!(engine.get(&derived_missing), 0);
    assert_eq!(sel_1_evals.get(), 1);
    assert_eq!(missing_evals.get(), 1);

    // Mutate unrelated key 2 -> 200: select_key(1) and select_key(99) cut off via PartialEq.
    d_var.set(dict!(1u64 => 10u64, 2u64 => 200u64));
    assert_eq!(engine.get(&derived_1), 20);
    assert_eq!(engine.get(&derived_missing), 0);
    assert_eq!(sel_1_evals.get(), 1);
    assert_eq!(missing_evals.get(), 1);

    // Mutate key 1 and insert key 99
    d_var.set(dict!(1u64 => 15u64, 2u64 => 200u64, 99u64 => 5u64));
    assert_eq!(engine.get(&derived_1), 30);
    assert_eq!(engine.get(&derived_missing), 5);
    assert_eq!(sel_1_evals.get(), 2);
    assert_eq!(missing_evals.get(), 2);

    // Remove key 1 -> None
    d_var.set(dict!(2u64 => 200u64, 99u64 => 5u64));
    assert_eq!(engine.get(&derived_1), 0);
    assert_eq!(sel_1_evals.get(), 3);

    // 2) Vector::select_index & select_slice
    let v_var = Var::new(vector![10u32, 20, 30, 40, 50]);
    let idx_1 = v_var.watch().select_index(1);
    let slice_1_3 = v_var.watch().select_slice(1..3);
    let slice_oob = v_var.watch().select_slice(3..100);

    let idx_evals = Rc::new(Cell::new(0usize));
    let idx_evals_c = idx_evals.clone();
    let d_idx = idx_1.map(move |x| {
        idx_evals_c.set(idx_evals_c.get() + 1);
        x.unwrap_or(0)
    });

    let slice_evals = Rc::new(Cell::new(0usize));
    let slice_evals_c = slice_evals.clone();
    let d_slice = slice_1_3.map(move |xs| {
        slice_evals_c.set(slice_evals_c.get() + 1);
        xs.iter().copied().sum::<u32>()
    });

    assert_eq!(engine.get(&d_idx), 20);
    assert_eq!(engine.get(&d_slice), 50);
    assert_eq!(engine.get(&slice_oob), vector![40, 50]);
    assert_eq!(idx_evals.get(), 1);
    assert_eq!(slice_evals.get(), 1);

    // Change index 0 and index 4 only: idx_1 and slice_1_3 cut off!
    v_var.set(vector![99u32, 20, 30, 40, 999]);
    assert_eq!(engine.get(&d_idx), 20);
    assert_eq!(engine.get(&d_slice), 50);
    assert_eq!(engine.get(&slice_oob), vector![40, 999]);
    assert_eq!(idx_evals.get(), 1);
    assert_eq!(slice_evals.get(), 1);

    // Change index 2 -> 300: idx_1 stays cutoff, slice_1_3 updates
    v_var.set(vector![99u32, 20, 300, 40, 999]);
    assert_eq!(engine.get(&d_idx), 20);
    assert_eq!(engine.get(&d_slice), 320);
    assert_eq!(idx_evals.get(), 1);
    assert_eq!(slice_evals.get(), 2);

    // Shrink vector to len=1: idx_1 -> None, slice_1_3 -> empty
    v_var.set(vector![99u32]);
    assert_eq!(engine.get(&d_idx), 0);
    assert_eq!(engine.get(&d_slice), 0);
    assert_eq!(engine.get(&slice_oob), vector![]);
}

#[test]
fn keyed_dict_var_and_selector_hub_diff_prune_and_pull() {
    let mut engine = Engine::new();

    // 1) KeyedDictVar: pull-safe, 0 extra stabilize rounds, weak pruning under churn
    let mut init = anchors::collections::Dict::new();
    for k in 0..100u64 {
        init.insert(k, k * 10);
    }
    let kd = KeyedDictVar::new(init.clone());

    let k10 = kd.watch_key(10);
    let k20 = kd.watch_key(20);
    let k20_evals = Rc::new(Cell::new(0usize));
    let k20_evals_c = k20_evals.clone();
    let d20 = k20.map(move |v| {
        k20_evals_c.set(k20_evals_c.get() + 1);
        v.unwrap_or(0)
    });

    assert_eq!(engine.get(&k10), Some(100));
    assert_eq!(engine.get(&d20), 200);
    assert_eq!(kd.subscribed_len(), 2);

    // Mutate only key 10 via set(): key 20 is untouched and d20 does not recompute!
    let rounds_before = waiting_stats_snapshot().stabilize_rounds;
    let pops_before = waiting_stats_snapshot().recalc_pops;
    let mut next = init.clone();
    next.insert(10, 101);
    assert!(kd.set_if_changed(next.clone()));
    assert!(!kd.set_if_changed(next));

    assert_eq!(engine.get(&k10), Some(101));
    assert_eq!(engine.get(&d20), 200);
    assert_eq!(k20_evals.get(), 1);
    let rounds_after = waiting_stats_snapshot().stabilize_rounds;
    let pops_after = waiting_stats_snapshot().recalc_pops;
    // Exactly 1 stabilize round (index 0) and only 1 recalc_pop (k10 itself)
    assert_eq!(rounds_after[0] - rounds_before[0], 1);
    assert_eq!(rounds_after[1..], rounds_before[1..]);
    assert_eq!(pops_after - pops_before, 1);

    // Drop subscription and churn 500 ephemeral keys: dead weak slots get pruned automatically
    drop(k10);
    assert_eq!(kd.prune_dead(), 1);
    assert_eq!(kd.subscribed_len(), 1);
    for churn_k in 1000..1500u64 {
        let h = kd.watch_key(churn_k);
        drop(h);
    }
    assert!(
        kd.subscribed_len() <= 2,
        "dropped weak handles must be pruned, got {}",
        kd.subscribed_len()
    );

    // 2) KeyedSelectorHub attached to an arbitrary derived Dict anchor
    let src_var = Var::new(dict!(1u64 => "a".to_string(), 2u64 => "b".to_string()));
    let derived_dict = src_var
        .watch()
        .map_mut(anchors::collections::Dict::new(), |out, d| {
            if *out == *d {
                false
            } else {
                *out = d.clone();
                true
            }
        });
    let hub = KeyedSelectorHub::new(derived_dict);
    let sub_1 = hub.watch_key(1);
    let sub_2 = hub.watch_key(2);
    let sub_2_evals = Rc::new(Cell::new(0usize));
    let sub_2_evals_c = sub_2_evals.clone();
    let d_sub_2 = sub_2.map(move |v| {
        sub_2_evals_c.set(sub_2_evals_c.get() + 1);
        v.clone()
    });

    assert!(hub.sync(&mut engine));
    assert_eq!(engine.get(&sub_1), Some("a".to_string()));
    assert_eq!(engine.get(&d_sub_2), Some("b".to_string()));
    assert_eq!(sub_2_evals.get(), 1);

    // Update only key 1 upstream
    src_var.set(dict!(1u64 => "a2".to_string(), 2u64 => "b".to_string()));
    assert!(hub.sync(&mut engine));
    assert_eq!(engine.get(&sub_1), Some("a2".to_string()));
    assert_eq!(engine.get(&d_sub_2), Some("b".to_string()));
    assert_eq!(sub_2_evals.get(), 1);

    // Drop sub_1 and sync removal -> weak slot pruned
    drop(sub_1);
    src_var.set(dict!(2u64 => "b".to_string()));
    assert!(hub.sync(&mut engine));
    assert_eq!(hub.subscribed_len(), 1);
}

#[test]
fn poll_clock_pull_observed_and_idle_tick_zero_sample() {
    let mut engine = Engine::new();

    let counter = Rc::new(Cell::new(0u64));
    let sample_calls = Rc::new(Cell::new(0usize));

    let counter_c = counter.clone();
    let sample_calls_c = sample_calls.clone();
    let clock = PollClock::new(0u64, move || {
        sample_calls_c.set(sample_calls_c.get() + 1);
        counter_c.get()
    });

    // Unwatched ticks must do 0 sampler invocations
    clock.tick();
    clock.tick();
    assert_eq!(sample_calls.get(), 0);

    let w = clock.watch();
    let left = w.map(|x| *x + 1);
    let right = w.map(|x| *x + 2);
    let derived = (&left, &right).map(|a, b| *a + *b);

    // First pull: clock was ticked before watch, so poll_updated runs sample() once
    assert_eq!(engine.get(&derived), 3);
    assert_eq!(sample_calls.get(), 1);
    assert_eq!(engine.check_observed(&derived), ObservedState::Unnecessary);

    // Unobserved idle ticks + unrelated engine.stabilize(): 0 sampler invocations, 0 recalc_pops!
    let unrelated = Var::new(1u64);
    let unrelated_obs = unrelated.watch().map(|x| *x);
    engine.mark_observed(&unrelated_obs);
    engine.stabilize();

    counter.set(10);
    let pops_before = waiting_stats_snapshot().recalc_pops;
    for _ in 0..50 {
        clock.tick();
        engine.stabilize();
    }
    let pops_after = waiting_stats_snapshot().recalc_pops;
    assert_eq!(
        sample_calls.get(),
        1,
        "Unnecessary 节点空闲 tick 不得触发 sampler"
    );
    assert_eq!(
        pops_after, pops_before,
        "Unnecessary 节点空闲 tick 不得入队产生 recalc_pops"
    );

    // Pure pull `engine.get(&derived)` sees the Ready->Needed transition and samples ONCE!
    assert_eq!(engine.get(&derived), 23); // (10 + 1) + (10 + 2)
    assert_eq!(sample_calls.get(), 2);

    // Now mark_observed(&derived) + tick() + stabilize() pushes update normally
    engine.mark_observed(&derived);
    engine.stabilize();

    counter.set(20);
    clock.tick();
    engine.stabilize();
    assert_eq!(sample_calls.get(), 3);
    assert_eq!(engine.get(&derived), 43); // (20 + 1) + (20 + 2)
    assert_eq!(engine.check_observed(&w), ObservedState::Necessary);

    counter.set(30);
    clock.tick();
    engine.stabilize();
    assert_eq!(sample_calls.get(), 4);
    assert_eq!(engine.get(&derived), 63); // (30 + 1) + (30 + 2)

    // Manual PollClock test (pull + observed)
    let manual = PollClock::manual(5u32);
    let m_derived = manual.watch().map(|x| *x * 3);
    assert_eq!(engine.get(&m_derived), 15);

    let m_pops_before = waiting_stats_snapshot().recalc_pops;
    manual.advance(7);
    manual.advance(9);
    engine.stabilize();
    assert_eq!(waiting_stats_snapshot().recalc_pops, m_pops_before);
    assert_eq!(engine.get(&m_derived), 27);

    engine.mark_observed(&m_derived);
    engine.stabilize();
    manual.advance(11);
    engine.stabilize();
    assert_eq!(engine.get(&m_derived), 33);
}

#[test]
fn then_voa_inline_val_zero_constant_mount_and_branch_switching() {
    let mut engine = Engine::new();

    let sel = Var::new(0u32);
    let branch_a = Var::new(100u32);
    let branch_b = Var::new(200u32);
    let extra = Var::new(1u32);

    let sel_w = sel.watch();
    let branch_a_w = branch_a.watch();
    let branch_b_w = branch_b.watch();

    let base_nodes = engine.metrics_snapshot().active_nodes;
    let node = sel_w.then_voa({
        let branch_a_w = branch_a_w.clone();
        let branch_b_w = branch_b_w.clone();
        move |s: &u32| match *s {
            0 => ValOrAnchor::Val(10),
            1 => ValOrAnchor::Val(10),
            2 => ValOrAnchor::Val(20),
            3 => ValOrAnchor::Anchor(branch_a_w.clone()),
            4 => ValOrAnchor::Anchor(branch_b_w.clone()),
            _ => ValOrAnchor::Val(30),
        }
    });

    // Only 1 node (ThenVoa) mounted, 0 Constant nodes mounted for Val!
    assert_eq!(engine.metrics_snapshot().active_nodes, base_nodes + 1);

    let downstream_evals = Rc::new(Cell::new(0usize));
    let downstream_evals_c = downstream_evals.clone();
    let downstream = node.map(move |v| {
        downstream_evals_c.set(downstream_evals_c.get() + 1);
        *v + 1
    });
    engine.mark_observed(&downstream);

    assert_eq!(engine.get(&downstream), 11);
    assert_eq!(downstream_evals.get(), 1);
    let active_after_val = engine.metrics_snapshot().active_nodes;

    // Val(10) -> Val(10): equal Val, no extra node and downstream does not re-eval
    sel.set(1);
    assert_eq!(engine.get(&downstream), 11);
    assert_eq!(downstream_evals.get(), 1);
    assert_eq!(engine.metrics_snapshot().active_nodes, active_after_val);

    // Val(10) -> Val(20): updated inline without mounting Constant
    sel.set(2);
    assert_eq!(engine.get(&downstream), 21);
    assert_eq!(downstream_evals.get(), 2);
    assert_eq!(engine.metrics_snapshot().active_nodes, active_after_val);

    // Val(20) -> Anchor(branch_a): branch_a becomes Necessary
    sel.set(3);
    assert_eq!(engine.get(&downstream), 101);
    assert_eq!(downstream_evals.get(), 3);
    assert_eq!(engine.check_observed(&branch_a_w), ObservedState::Necessary);
    assert_eq!(
        engine.check_observed(&branch_b_w),
        ObservedState::Unnecessary
    );

    // Anchor(branch_a) -> Anchor(branch_b): branch_a is unrequested -> Unnecessary!
    sel.set(4);
    assert_eq!(engine.get(&downstream), 201);
    assert_eq!(downstream_evals.get(), 4);
    assert_eq!(
        engine.check_observed(&branch_a_w),
        ObservedState::Unnecessary
    );
    assert_eq!(engine.check_observed(&branch_b_w), ObservedState::Necessary);

    // Anchor(branch_b) -> Val(30): branch_b is unrequested -> Unnecessary!
    sel.set(5);
    assert_eq!(engine.get(&downstream), 31);
    assert_eq!(downstream_evals.get(), 5);
    assert_eq!(
        engine.check_observed(&branch_b_w),
        ObservedState::Unnecessary
    );

    // MultiAnchor::then_voa
    let multi = (&sel.watch(), &extra.watch()).then_voa(move |s, e| {
        if *s == 5 {
            ValOrAnchor::Val(*e * 7)
        } else {
            ValOrAnchor::Anchor(branch_a_w.clone())
        }
    });
    assert_eq!(engine.get(&multi), 7);
    extra.set(3);
    assert_eq!(engine.get(&multi), 21);
}

fn check_then_voa_input_alias(switch_to_anchor: bool) {
    let mut engine = Engine::new();
    let source = Var::new(0u32);
    let source_watch = source.watch();
    let scale = Var::new(10u32).watch();
    let separate = Var::new(100u32);
    let separate_watch = separate.watch();
    let combined = (&scale, &source_watch).then_voa({
        let source_watch = source_watch.clone();
        let separate_watch = separate_watch.clone();
        move |scale, source| match *source {
            0 | 1 | 5 | 6 => ValOrAnchor::Anchor(source_watch.clone()),
            2 if switch_to_anchor => ValOrAnchor::Anchor(separate_watch.clone()),
            4 => ValOrAnchor::Anchor(separate_watch.clone()),
            value => ValOrAnchor::Val(value * scale),
        }
    });
    engine.mark_observed(&combined);
    assert_eq!(engine.get(&combined), 0);
    source.set(1);
    assert_eq!(engine.get(&combined), 1);
    source.set(2);
    assert_eq!(
        engine.get(&combined),
        if switch_to_anchor { 100 } else { 20 }
    );
    source.set(3);
    assert_eq!(engine.get(&combined), 30);
    assert_eq!(
        engine.check_observed(&source_watch),
        ObservedState::Necessary
    );
    assert_eq!(
        engine.check_observed(&separate_watch),
        ObservedState::Unnecessary
    );

    separate.set(101);
    source.set(4);
    assert_eq!(engine.get(&combined), 101);
    assert_eq!(
        engine.check_observed(&separate_watch),
        ObservedState::Necessary
    );
    source.set(5);
    assert_eq!(engine.get(&combined), 5);
    assert_eq!(
        engine.check_observed(&separate_watch),
        ObservedState::Unnecessary
    );
    source.set(6);
    assert_eq!(engine.get(&combined), 6);
}

#[test]
fn then_voa_keeps_input_alias_when_switching_to_value() {
    check_then_voa_input_alias(false);
}

#[test]
fn then_voa_keeps_input_alias_when_switching_to_another_anchor() {
    check_then_voa_input_alias(true);
}

#[test]
fn var_and_var_voa_set_if_changed_noop_and_preserves_default_set() {
    let mut engine = Engine::new();
    let base = engine.metrics_snapshot().active_nodes;

    // 1) Lazy Var: equal set_if_changed does NOT mount!
    let v_lazy = Var::new(42u32);
    assert!(!v_lazy.set_if_changed(42));
    assert_eq!(engine.metrics_snapshot().active_nodes, base);

    // 2) Watched Var: equal set_if_changed does NOT mark dirty or re-eval downstream
    let v = Var::new(10u32);
    let evals = Rc::new(Cell::new(0usize));
    let evals_c = evals.clone();
    let mapped = v.watch().map(move |x| {
        evals_c.set(evals_c.get() + 1);
        *x + 1
    });
    engine.mark_observed(&mapped);
    assert_eq!(engine.get(&mapped), 11);
    assert_eq!(evals.get(), 1);

    let pops_before = waiting_stats_snapshot().recalc_pops;
    assert!(!v.set_if_changed(10));
    engine.stabilize();
    assert_eq!(waiting_stats_snapshot().recalc_pops, pops_before);
    assert_eq!(evals.get(), 1);

    // Changed value returns true and triggers update
    assert!(v.set_if_changed(20));
    assert_eq!(engine.get(&mapped), 21);
    assert_eq!(evals.get(), 2);

    // Default Var::set still marks dirty on equal value (unchanged semantics)
    let pops_before_set = waiting_stats_snapshot().recalc_pops;
    v.set(20);
    engine.stabilize();
    assert!(waiting_stats_snapshot().recalc_pops > pops_before_set);

    // 3) VarVOA::set_if_changed
    let voa_lazy = VarVOA::<u32, Engine>::new(5u32);
    let nodes_before_voa = engine.metrics_snapshot().active_nodes;
    assert!(!voa_lazy.set_if_changed(5u32));
    assert_eq!(engine.metrics_snapshot().active_nodes, nodes_before_voa);

    let a_child = Var::new(7u32);
    let a_child_w = a_child.watch();
    let voa = VarVOA::<u32, Engine>::new(5u32);
    let voa_w = voa.watch();
    assert_eq!(engine.get(&voa_w), 5);

    let voa_pops = waiting_stats_snapshot().recalc_pops;
    assert!(!voa.set_if_changed(5u32));
    engine.stabilize();
    assert_eq!(waiting_stats_snapshot().recalc_pops, voa_pops);

    assert!(voa.set_if_changed(a_child_w.clone()));
    assert_eq!(engine.get(&voa_w), 7);
    let voa_pops2 = waiting_stats_snapshot().recalc_pops;
    assert!(!voa.set_if_changed(a_child_w));
    engine.stabilize();
    assert_eq!(waiting_stats_snapshot().recalc_pops, voa_pops2);
}

#[test]
fn keyed_memo_nested_mount_and_eviction() {
    let mut engine = Engine::new();
    let memo: Rc<KeyedMemo<&'static str, u32>> = Rc::new(KeyedMemo::new());
    assert!(memo.is_empty());
    assert_eq!(memo.len(), 0);

    let mounts = Rc::new(Cell::new(0usize));
    let memo_nested = memo.clone();
    let mounts_c = mounts.clone();

    // Nested get_or_mount inside mount() closure must NOT panic with BorrowMutError
    let outer = memo.get_or_mount("outer", move || {
        mounts_c.set(mounts_c.get() + 1);
        let inner = memo_nested.get_or_mount("inner", || {
            mounts_c.set(mounts_c.get() + 1);
            Var::new(21u32).watch()
        });
        inner.map(|x| *x * 2)
    });

    assert_eq!(mounts.get(), 2);
    assert_eq!(memo.len(), 2);
    assert_eq!(engine.get(&outer), 42);

    // Hit returns identical token without calling mount() again
    let outer_hit = memo.get_or_mount("outer", || {
        mounts.set(mounts.get() + 1);
        Var::new(999u32).watch()
    });
    assert_eq!(mounts.get(), 2);
    assert_eq!(outer_hit.token(), outer.token());
    assert_eq!(
        memo.get(&"inner").unwrap().token(),
        memo.get(&"inner").unwrap().token()
    );

    assert!(memo.remove(&"inner").is_some());
    assert_eq!(memo.len(), 1);
    memo.retain(|k, _| *k == "outer");
    assert_eq!(memo.len(), 1);
    memo.clear();
    assert!(memo.is_empty());
}

#[test]
fn set_debug_label_dot_and_dead_token_guard() {
    let mut engine = Engine::new();
    let v = Var::new(1u32);
    let a = v.watch().map(|x| *x + 1);
    assert_eq!(engine.get(&a), 2);

    engine.set_debug_label(&a, "counter_plus_one");
    assert_eq!(engine.debug_label(&a).as_deref(), Some("counter_plus_one"));

    let dot = engine.export_dot_from_tokens(&[a.token()]);
    assert!(dot.contains("counter_plus_one"));

    let mut names: IndexMap<anchors::singlethread::AnchorToken, String> = IndexMap::default();
    names.insert(a.token(), "explicit_dot_name".to_string());
    let dot_named = engine.export_dot_from_tokens_with_names(&[a.token()], &names);
    assert!(dot_named.contains("explicit_dot_name"));
    assert!(!dot_named.contains("counter_plus_one"));

    let dead = std::mem::ManuallyDrop::new(unsafe { std::ptr::read(&a) });
    drop(a);
    assert!(!engine.is_token_alive(dead.token()));
    engine.set_debug_label(&dead, "ghost_label");
    assert_eq!(engine.debug_label(&dead), None);
}

#[test]
fn then_voa_recovers_when_input_changes_after_dead_anchor_fallback() {
    let mut engine = Engine::new();
    let sel = Var::new(0u32);
    let dead_src = Var::new(99u32);
    let dead_anchor = dead_src.watch();
    let dead_clone = std::mem::ManuallyDrop::new(unsafe { std::ptr::read(&dead_anchor) });
    drop(dead_anchor);
    drop(dead_src);
    assert!(!engine.is_token_alive(dead_clone.token()));

    let voa = sel.watch().then_voa(move |s| match *s {
        0 => ValOrAnchor::Val(10u32),
        1 => ValOrAnchor::Anchor((*dead_clone).clone()),
        _ => ValOrAnchor::Val(20u32),
    });

    assert_eq!(engine.get(&voa), 10);

    // Switching Val(10) -> Anchor(dead) degrades cleanly to prior Val(10).
    sel.set(1);
    assert_eq!(engine.get(&voa), 10);

    // Switching valid input `sel` to 2 -> Val(20) must recover instead of staying wedged in degraded_on_invalid.
    sel.set(2);
    assert_eq!(engine.get(&voa), 20);
}
