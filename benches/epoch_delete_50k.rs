use anchors::singlethread::{Anchor, Engine, Var};
use criterion::{BatchSize, Criterion, Throughput, criterion_group, criterion_main};
use std::hint::black_box;

const ANCHOR_COUNT: usize = 50_000;

fn bench_epoch_delete_50k(c: &mut Criterion) {
    let mut group = c.benchmark_group("epoch_delete_50k");
    group.throughput(Throughput::Elements(ANCHOR_COUNT as u64));
    group.sample_size(10);

    group.bench_function("retire_and_flush_50k", |bencher| {
        bencher.iter_batched(
            || {
                let engine = Engine::new();
                let mut items: Vec<(Var<u64>, Anchor<u64>)> = Vec::with_capacity(ANCHOR_COUNT);
                for i in 0..ANCHOR_COUNT {
                    let var = Var::new(i as u64);
                    let watch = var.watch();
                    items.push((var, watch));
                }
                debug_assert_eq!(engine.metrics_snapshot().active_nodes, ANCHOR_COUNT);
                (engine, items)
            },
            |(engine, items)| {
                let epoch = engine.enter_epoch();
                drop(items);
                drop(epoch);
                black_box(engine.metrics_snapshot().active_nodes);
                engine
            },
            BatchSize::PerIteration,
        );
    });

    group.finish();
}

criterion_group!(epoch_benches, bench_epoch_delete_50k);
criterion_main!(epoch_benches);
