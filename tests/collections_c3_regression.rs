use anchors::collections::dynamic_keyed_vector_collect::DynamicKeyedVectorCollect;
use anchors::collections::vector::VectorCollect;
use anchors::dict;
use anchors::im_rc::{OrdMap, Vector, vector};
use anchors::singlethread::{Anchor, Engine, Var, waiting_stats_snapshot};
use std::cell::Cell;
use std::rc::Rc;

#[test]
fn dkv_shared_child_token_recalculated_in_earlier_gen_updates_all_keys() {
    let mut engine = Engine::new();
    let shared = Var::new(10u32);
    let shared_watch = shared.watch();
    let unrelated = Var::new(0u32);

    let order_var = Var::new(vector![1u32, 2u32]);
    let collected = DynamicKeyedVectorCollect::new_to_anchor(order_var.watch(), move |_| {
        shared_watch.clone()
    });

    assert_eq!(engine.get(&collected), vector![10, 10]);

    // Mutate shared and pull shared_watch in gen G2 while `collected` is unobserved.
    shared.set(99);
    assert_eq!(engine.get(&shared.watch()), 99);

    // Advance engine.generation to G3 via an unrelated stabilize.
    unrelated.set(1);
    assert_eq!(engine.get(&unrelated.watch()), 1);

    // Pull `collected` in gen G3: BOTH key 1 and key 2 must reflect 99!
    assert_eq!(
        engine.get(&collected),
        vector![99, 99],
        "DynamicKeyedVectorCollect: shared child token updated in earlier gen must update all keys"
    );
}

#[test]
fn dkv_duplicate_keys_in_order_recalculated_in_earlier_gen_updates_all_slots() {
    let mut engine = Engine::new();
    let v1 = Var::new(10u32);
    let v1_watch = v1.watch();
    let unrelated = Var::new(0u32);

    let order_var = Var::new(vector![1u32, 1u32]);
    let collected =
        DynamicKeyedVectorCollect::new_to_anchor(order_var.watch(), move |_| v1_watch.clone());

    assert_eq!(engine.get(&collected), vector![10, 10]);

    v1.set(55);
    assert_eq!(engine.get(&v1.watch()), 55);

    unrelated.set(1);
    assert_eq!(engine.get(&unrelated.watch()), 1);

    assert_eq!(
        engine.get(&collected),
        vector![55, 55],
        "DynamicKeyedVectorCollect: duplicate keys in order must all update"
    );
}

#[test]
fn dkv_duplicate_token_one_key_removed_other_survives() {
    let mut engine = Engine::new();
    let shared = Var::new(10u32);
    let shared_watch = shared.watch();
    let other = Var::new(20u32);
    let other_watch = other.watch();

    let order_var = Var::new(vector![1u32, 2u32, 3u32]);
    let collected = DynamicKeyedVectorCollect::new_to_anchor(order_var.watch(), move |k| {
        if *k == 1 || *k == 2 {
            shared_watch.clone()
        } else {
            other_watch.clone()
        }
    });

    assert_eq!(engine.get(&collected), vector![10, 10, 20]);

    // Remove key 2 while key 1 survives with the same shared token
    order_var.set(vector![1u32, 3u32]);
    assert_eq!(engine.get(&collected), vector![10, 20]);

    shared.set(77);
    assert_eq!(engine.get(&collected), vector![77, 20]);
}

#[test]
fn dkv_real_engine_order_flips_across_pending() {
    let mut engine = Engine::new();

    let a = Var::new(10u32);
    let b = Var::new(20u32);
    let c = Var::new(30u32);
    let d_trigger = Var::new(40u32);

    let order_var = Var::new(vector![1u32, 2u32, 3u32]);
    let order_for_flip = order_var.clone();
    let flip_once = Rc::new(Cell::new(false));
    let flip_once_c = flip_once.clone();

    let d_anchor = d_trigger.watch().map(move |v| {
        if !flip_once_c.get() {
            flip_once_c.set(true);
            order_for_flip.set(vector![1u32, 2u32, 3u32]);
        }
        *v
    });

    let wa = a.watch();
    let wb = b.watch();
    let wc = c.watch();
    let collected = DynamicKeyedVectorCollect::new_to_anchor(order_var.watch(), move |k| match *k {
        1 => wa.clone(),
        2 => wb.clone(),
        3 => wc.clone(),
        4 => d_anchor.clone(),
        _ => unreachable!(),
    });
    engine.mark_observed(&collected);
    assert_eq!(engine.get(&collected), vector![10, 20, 30]);

    // Flip [1,2,3] -> [4,2,3] while also mutating b=222; d_anchor triggers flip back to [1,2,3].
    b.set(222);
    d_trigger.set(444);
    order_var.set(vector![4u32, 2u32, 3u32]);
    assert_eq!(engine.get(&collected), vector![10, 222, 30]);
}

#[test]
fn dkv_real_engine_100_items_waiting_stats_check() {
    let mut engine = Engine::new();
    let vars: Vec<Var<u32>> = (0..100u32).map(Var::new).collect();
    let watches: Vec<_> = vars.iter().map(Var::watch).collect();
    let order_var = Var::new((0..100u32).collect::<Vector<u32>>());
    let collected = DynamicKeyedVectorCollect::new_to_anchor(order_var.watch(), move |k| {
        watches[*k as usize].clone()
    });
    engine.mark_observed(&collected);
    assert_eq!(engine.get(&collected).len(), 100);

    let before = waiting_stats_snapshot();
    vars[37].set(3700);
    let out = engine.get(&collected);
    let after = waiting_stats_snapshot();

    assert_eq!(out[37], 3700);
    let total_reqs =
        (after.req_updated - before.req_updated) + (after.req_unchanged - before.req_unchanged);
    assert!(
        total_reqs <= 4,
        "100-item single-element change must stay O(1), got total_reqs={total_reqs}"
    );
}

#[test]
fn ord_map_shared_child_token_recalculated_in_earlier_gen_updates_all_keys() {
    let mut engine = Engine::new();
    let shared = Var::new(10u32);
    let unrelated = Var::new(0u32);
    let dict_var = Var::new(dict!(1usize => shared.watch(), 2usize => shared.watch()));
    let collected: Anchor<OrdMap<usize, u32>> = dict_var.watch().into();

    assert_eq!(engine.get(&collected), dict!(1usize => 10, 2usize => 10));

    shared.set(99);
    assert_eq!(engine.get(&shared.watch()), 99);

    unrelated.set(1);
    assert_eq!(engine.get(&unrelated.watch()), 1);

    assert_eq!(
        engine.get(&collected),
        dict!(1usize => 99, 2usize => 99),
        "OrdMapCollectStream: shared child token updated in earlier gen must update all keys"
    );
}

#[test]
fn ord_map_shared_token_remove_replace_and_unchanged() {
    let mut engine = Engine::new();
    let shared = Var::new(10u32);
    let other = Var::new(20u32);

    let dict_var = Var::new(dict!(1usize => shared.watch(), 2usize => shared.watch()));
    let collected: Anchor<OrdMap<usize, u32>> = dict_var.watch().into();
    let poll_count = Rc::new(Cell::new(0u32));
    let poll_count_c = poll_count.clone();
    let downstream = collected.map(move |m| {
        poll_count_c.set(poll_count_c.get() + 1);
        m.clone()
    });
    engine.mark_observed(&downstream);
    assert_eq!(engine.get(&downstream), dict!(1usize => 10, 2usize => 10));
    assert_eq!(poll_count.get(), 1);

    // Replace key 2 with `other`, key 1 keeps `shared`
    dict_var.set(dict!(1usize => shared.watch(), 2usize => other.watch()));
    assert_eq!(engine.get(&downstream), dict!(1usize => 10, 2usize => 20));
    assert_eq!(poll_count.get(), 2);

    // Mutate `shared` -> key 1 still updates
    shared.set(15);
    assert_eq!(engine.get(&downstream), dict!(1usize => 15, 2usize => 20));
    assert_eq!(poll_count.get(), 3);

    // Dirty child updates to equal (cutoff/map returns Unchanged) -> OrdMapCollectStream returns Poll::Unchanged
    let parity_src = Var::new(2u32);
    let parity = parity_src.watch().map(|v| *v % 2);
    let dict2_var = Var::new(dict!(1usize => parity));
    let col2: Anchor<OrdMap<usize, u32>> = dict2_var.watch().into();
    let col2_count = Rc::new(Cell::new(0u32));
    let col2_count_c = col2_count.clone();
    let col2_down = col2.map(move |m| {
        col2_count_c.set(col2_count_c.get() + 1);
        m.len()
    });
    engine.mark_observed(&col2_down);
    assert_eq!(engine.get(&col2_down), 1);
    assert_eq!(col2_count.get(), 1);

    parity_src.set(4); // 2 -> 4, parity stays 0 => Map emits Poll::Unchanged
    assert_eq!(engine.get(&col2_down), 1);
    assert_eq!(
        col2_count.get(),
        1,
        "OrdMapCollectStream must return Poll::Unchanged when dirty child is Poll::Unchanged"
    );
}

#[test]
fn vector_collect_and_stream_shared_child_token_recalculated_in_earlier_gen() {
    let mut engine = Engine::new();
    let shared = Var::new(10u32);
    let unrelated = Var::new(0u32);

    let vc = VectorCollect::new_to_anchor(vector![shared.watch(), shared.watch()]);
    let vec_var = Var::new(vector![shared.watch(), shared.watch()]);
    let vcs: Anchor<Vector<u32>> = vec_var.watch().into();
    let dict_var = Var::new(dict!(1usize => shared.watch(), 2usize => shared.watch()));
    let dvcs: Anchor<Vector<u32>> = dict_var.watch().into();

    assert_eq!(engine.get(&vc), vector![10, 10]);
    assert_eq!(engine.get(&vcs), vector![10, 10]);
    assert_eq!(engine.get(&dvcs), vector![10, 10]);

    shared.set(88);
    assert_eq!(engine.get(&shared.watch()), 88);

    unrelated.set(1);
    assert_eq!(engine.get(&unrelated.watch()), 1);

    assert_eq!(
        engine.get(&vc),
        vector![88, 88],
        "VectorCollect: shared child token updated in earlier gen must update all indices"
    );
    assert_eq!(
        engine.get(&vcs),
        vector![88, 88],
        "VectorCollectStream: shared child token updated in earlier gen must update all indices"
    );
    assert_eq!(
        engine.get(&dvcs),
        vector![88, 88],
        "DictValuesCollectStream: shared child token updated in earlier gen must update all indices"
    );
}

#[test]
fn from_anchor_dict_and_vector_unrequest_removed_items_allowing_gc() {
    let mut engine = Engine::new();

    let a = Var::new(1u32);
    let b = Var::new(2u32);
    let b_watch = b.watch();

    let dict_var = Var::new(dict!(1usize => a.watch(), 2usize => b_watch.clone()));
    let from_dict_map: Anchor<OrdMap<usize, u32>> = dict_var.watch().into();
    let from_dict_vec: Anchor<Vector<u32>> = dict_var.watch().into();

    let vec_var = Var::new(vector![a.watch(), b_watch]);
    let from_vec: Anchor<Vector<u32>> = vec_var.watch().into();

    engine.mark_observed(&from_dict_map);
    engine.mark_observed(&from_dict_vec);
    engine.mark_observed(&from_vec);

    assert_eq!(engine.get(&from_dict_map), dict!(1usize => 1, 2usize => 2));
    assert_eq!(engine.get(&from_dict_vec), vector![1, 2]);
    assert_eq!(engine.get(&from_vec), vector![1, 2]);

    let active_with_b = engine.metrics_snapshot().active_nodes;

    dict_var.set(dict!(1usize => a.watch()));
    vec_var.set(vector![a.watch()]);
    drop(b);
    engine.stabilize();

    assert_eq!(engine.get(&from_dict_map), dict!(1usize => 1));
    assert_eq!(engine.get(&from_dict_vec), vector![1]);
    assert_eq!(engine.get(&from_vec), vector![1]);

    let active_after_drop_b = engine.metrics_snapshot().active_nodes;
    assert!(
        active_after_drop_b < active_with_b,
        "removed item's node must be unrequested and GC'd (before={active_with_b}, after={active_after_drop_b})"
    );
}
