use std::hint::black_box;

use anchors::collections::{Dict, KeyedDictVar};
use anchors::expert::ValOrAnchor;
use anchors::singlethread::{Anchor, Engine, KeyedMemo, PollClock, Var};
use criterion::{BenchmarkId, Criterion, criterion_group, criterion_main};

fn bench_dict_selector_single_key(c: &mut Criterion) {
    let mut group = c.benchmark_group("batch4_dict_selector_single_key");

    const TOTAL_KEYS: u64 = 200;
    const SUB_KEYS: u64 = 50;

    group.bench_function(BenchmarkId::new("baseline_dict_map", SUB_KEYS), |b| {
        let mut engine = Engine::new();
        let mut init = Dict::new();
        for k in 0..TOTAL_KEYS {
            init.insert(k, k);
        }
        let d_var = Var::new(init.clone());
        let d_watch = d_var.watch();
        let subs: Vec<Anchor<u64>> = (0..SUB_KEYS)
            .map(|k| d_watch.map(move |d| d.get(&k).copied().unwrap_or(0) + 1))
            .collect();
        for s in &subs {
            engine.mark_observed(s);
        }
        engine.stabilize();

        let mut step = 0u64;
        b.iter(|| {
            step += 1;
            let mut next = init.clone();
            next.insert(0, step);
            d_var.set(next);
            engine.stabilize();
            black_box(engine.get(&subs[0]));
        });
    });

    group.bench_function(BenchmarkId::new("select_key_cutoff", SUB_KEYS), |b| {
        let mut engine = Engine::new();
        let mut init = Dict::new();
        for k in 0..TOTAL_KEYS {
            init.insert(k, k);
        }
        let d_var = Var::new(init.clone());
        let d_watch = d_var.watch();
        let subs: Vec<Anchor<u64>> = (0..SUB_KEYS)
            .map(|k| d_watch.select_key(k).map(|v| v.unwrap_or(0) + 1))
            .collect();
        for s in &subs {
            engine.mark_observed(s);
        }
        engine.stabilize();

        let mut step = 0u64;
        b.iter(|| {
            step += 1;
            let mut next = init.clone();
            next.insert(0, step);
            d_var.set(next);
            engine.stabilize();
            black_box(engine.get(&subs[0]));
        });
    });

    group.bench_function(BenchmarkId::new("keyed_dict_var", SUB_KEYS), |b| {
        let mut engine = Engine::new();
        let mut init = Dict::new();
        for k in 0..TOTAL_KEYS {
            init.insert(k, k);
        }
        let kd = KeyedDictVar::new(init.clone());
        let subs: Vec<Anchor<u64>> = (0..SUB_KEYS)
            .map(|k| kd.watch_key(k).map(|v| v.unwrap_or(0) + 1))
            .collect();
        for s in &subs {
            engine.mark_observed(s);
        }
        engine.stabilize();

        let mut step = 0u64;
        b.iter(|| {
            step += 1;
            let mut next = init.clone();
            next.insert(0, step);
            kd.set_if_changed(next);
            engine.stabilize();
            black_box(engine.get(&subs[0]));
        });
    });

    group.finish();
}

fn bench_poll_clock_idle_ticks(c: &mut Criterion) {
    let mut group = c.benchmark_group("batch4_poll_clock_idle_ticks");

    group.bench_function("baseline_var_set_unobserved_100_ticks", |b| {
        let mut engine = Engine::new();
        let v = Var::new(0u64);
        let derived = v.watch().map(|x| *x + 1).map(|x| *x * 2);
        black_box(engine.get(&derived));
        let mut step = 0u64;
        b.iter(|| {
            for _ in 0..100 {
                step += 1;
                v.set(step);
                engine.stabilize();
            }
            black_box(engine.get(&derived));
        });
    });

    group.bench_function("poll_clock_unobserved_100_ticks", |b| {
        let mut engine = Engine::new();
        let mut counter = 0u64;
        let ptr = &mut counter as *mut u64;
        let clock = PollClock::new(0u64, move || {
            // SAFETY: counter outlives bench closure
            unsafe { *ptr }
        });
        let derived = clock.watch().map(|x| *x + 1).map(|x| *x * 2);
        black_box(engine.get(&derived));
        b.iter(|| {
            for _ in 0..100 {
                counter += 1;
                clock.tick();
                engine.stabilize();
            }
            black_box(engine.get(&derived));
        });
    });

    group.finish();
}

fn bench_then_voa_val_branch(c: &mut Criterion) {
    let mut group = c.benchmark_group("batch4_then_voa_val");

    group.bench_function("baseline_then_constant", |b| {
        let mut engine = Engine::new();
        let v = Var::new(0u64);
        let out = v.watch().then(|x| Anchor::constant(*x * 2));
        black_box(engine.get(&out));
        let mut step = 0u64;
        b.iter(|| {
            step += 1;
            v.set(step);
            black_box(engine.get(&out));
        });
    });

    group.bench_function("then_voa_inline_val", |b| {
        let mut engine = Engine::new();
        let v = Var::new(0u64);
        let out = v.watch().then_voa(|x| ValOrAnchor::Val(*x * 2));
        black_box(engine.get(&out));
        let mut step = 0u64;
        b.iter(|| {
            step += 1;
            v.set(step);
            black_box(engine.get(&out));
        });
    });

    group.finish();
}

fn bench_set_if_changed_noop(c: &mut Criterion) {
    let mut group = c.benchmark_group("batch4_set_if_changed_noop");

    group.bench_function("baseline_var_set_same", |b| {
        let mut engine = Engine::new();
        let v = Var::new(42u64);
        let out = v.watch().map(|x| *x + 1).map(|x| *x * 2);
        black_box(engine.get(&out));
        b.iter(|| {
            v.set(42);
            black_box(engine.get(&out));
        });
    });

    group.bench_function("var_set_if_changed_same", |b| {
        let mut engine = Engine::new();
        let v = Var::new(42u64);
        let out = v.watch().map(|x| *x + 1).map(|x| *x * 2);
        black_box(engine.get(&out));
        b.iter(|| {
            black_box(v.set_if_changed(42));
            black_box(engine.get(&out));
        });
    });

    group.finish();
}

fn bench_keyed_memo_hit(c: &mut Criterion) {
    let mut group = c.benchmark_group("batch4_keyed_memo");

    group.bench_function("baseline_remount", |b| {
        let mut engine = Engine::new();
        let v = Var::new(10u64);
        let vw = v.watch();
        b.iter(|| {
            let m = vw.map(|x| *x + 1);
            black_box(engine.get(&m));
        });
    });

    group.bench_function("keyed_memo_hit", |b| {
        let mut engine = Engine::new();
        let v = Var::new(10u64);
        let vw = v.watch();
        let memo: KeyedMemo<u64, u64> = KeyedMemo::new();
        let m = memo.get_or_mount(1, || vw.map(|x| *x + 1));
        black_box(engine.get(&m));
        b.iter(|| {
            let hit = memo.get_or_mount(1, || vw.map(|x| *x + 1));
            black_box(engine.get(&hit));
        });
    });

    group.finish();
}

fn bench_debug_label_dot(c: &mut Criterion) {
    let mut group = c.benchmark_group("batch4_debug_label_dot");

    group.bench_function("unset_label_dot", |b| {
        let mut engine = Engine::new();
        let v = Var::new(1u64);
        let out = v.watch().map(|x| *x + 1).map(|x| *x * 2);
        black_box(engine.get(&out));
        let roots = [out.token()];
        b.iter(|| {
            black_box(engine.export_dot_from_tokens(&roots));
        });
    });

    group.bench_function("labeled_dot", |b| {
        let mut engine = Engine::new();
        let v = Var::new(1u64);
        let mid = v.watch().map(|x| *x + 1);
        let out = mid.map(|x| *x * 2);
        engine.set_debug_label(&mid, "mid_node");
        engine.set_debug_label(&out, "out_node");
        black_box(engine.get(&out));
        let roots = [out.token()];
        b.iter(|| {
            black_box(engine.export_dot_from_tokens(&roots));
        });
    });

    group.finish();
}

criterion_group!(
    batch4_ab_benches,
    bench_dict_selector_single_key,
    bench_poll_clock_idle_ticks,
    bench_then_voa_val_branch,
    bench_set_if_changed_noop,
    bench_keyed_memo_hit,
    bench_debug_label_dot,
);
criterion_main!(batch4_ab_benches);
