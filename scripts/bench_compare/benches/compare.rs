//! Same-host comparison: snubber's admission and gateway next to the
//! primitives an application would otherwise reach for.
//!
//! ONE harness, ONE host, ONE methodology (criterion, release): every
//! number below was measured in THIS process, so the comparison holds even
//! where the APIs promise different things. The shapes are analogues, not
//! twins -- a mutex SERIALIZES, a semaphore COUNTS, a bulkhead bounds the
//! LIVE work and the slot travels with the transaction. Read the table as
//! "what does this primitive cost", never as "these are the same thing".
//!
//! Run: `cargo bench --manifest-path scripts/bench_compare/Cargo.toml`
//! (the numbers land in `scripts/bench_compare/target/criterion`).

use criterion::{black_box, criterion_group, criterion_main, Criterion};
use snubber::{gateway, BenignExits, SnubberNode};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Barrier, Mutex};
use std::time::Duration;

fn fast() -> Criterion {
    Criterion::default()
        .warm_up_time(Duration::from_millis(800))
        .measurement_time(Duration::from_secs(2))
        .sample_size(50)
}

/// The admission shape: take a permit, do the work, give it back.
fn bench_admission(c: &mut Criterion) {
    let mut g = c.benchmark_group("admission_uncontended");

    // snubber: the LOCK-FREE fast path (minted coordinates, no rate
    // limiter, no overbooking policy) -- one compare-exchange on the
    // packed admission word, no mutex.
    g.bench_function("snubber_node_enter_auto", |b| {
        let node = SnubberNode::builder("compare/snubber")
            .max_in_flight(65536)
            .build();
        b.iter(|| {
            let guard = node.enter_auto(|| {}).expect("admitted");
            black_box(guard.commit());
        });
    });

    // snubber: the EXPLICIT-EPOCH entry (a wire epoch must pass the epoch
    // gate), so the ENTRY stays on the locked path -- the same shape the
    // supervisor uses for a real child.
    g.bench_function("snubber_node_enter_epoch", |b| {
        let node = SnubberNode::builder("compare/snubber_epoch")
            .max_in_flight(65536)
            .build();
        let mut seq = 1u64;
        b.iter(|| {
            seq = seq.wrapping_add(1);
            let guard = node.enter(black_box(seq), black_box(1), || {}).expect("admitted");
            black_box(guard.commit());
        });
    });

    // The TICKET: the HTTP perimeter's primitive. One compare-exchange
    // claims the slot, and the SUCCESS settle is lock-free -- no mutex,
    // no allocation, no rollback body.
    g.bench_function("snubber_slot_ticket_admit_commit", |b| {
        let node = SnubberNode::builder("compare/slot_ticket")
            .max_in_flight(65536)
            .build();
        b.iter(|| {
            let ticket = node.admit_slot().expect("admitted");
            ticket.commit();
        });
    });

    // The same ticket, ended the way a CLIENT disconnect ends it: a
    // DECLARED benign exit (no mutex, no record, no streak). The node
    // carries the policy, because a bare Drop cannot call a method.
    g.bench_function("snubber_slot_ticket_admit_benign_drop", |b| {
        let node = SnubberNode::builder("compare/slot_ticket_benign")
            .max_in_flight(65536)
            .benign_exits(BenignExits::ClientSide)
            .build();
        b.iter(|| {
            let ticket = node.admit_slot().expect("admitted");
            drop(ticket);
        });
    });

    // The same ticket through the ASYNC entry: the future plus the executor
    // hop -- EXACTLY what the tokio row below measures, so the two rows are
    // a fight between two async futures in one measurement, not a sync
    // primitive next to an async one.
    //
    // The bulkhead is roomy, so the first poll ADMITS (a READY poll): this
    // is the ticket's admission cost, not the queue's. The parking shape
    // (park / wake / admit) is a row of the crate's own harness.
    g.bench_function("snubber_slot_ticket_admit_async", |b| {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime");
        let node = SnubberNode::builder("compare/slot_ticket_async")
            .max_in_flight(65536)
            .build();
        b.iter(|| {
            runtime.block_on(async {
                let ticket = node.admit_slot_async().await.expect("admitted");
                ticket.commit();
            });
        });
    });

    // The floor: ONE atomic counter, no policy, no guard, no rollback.
    g.bench_function("atomic_counter_cas", |b| {
        let counter = AtomicUsize::new(0);
        b.iter(|| {
            let previous = counter.fetch_add(1, Ordering::Relaxed);
            black_box(previous);
            counter.fetch_sub(1, Ordering::Relaxed);
        });
    });

    // The mutex everyone reaches for first.
    g.bench_function("std_mutex_lock_unlock", |b| {
        let lock = Mutex::new(0u32);
        b.iter(|| {
            let mut guard = lock.lock().expect("not poisoned");
            *guard += 1;
            black_box(*guard);
        });
    });

    // The same mutex without the poisoning bookkeeping.
    g.bench_function("parking_lot_mutex_lock_unlock", |b| {
        let lock = parking_lot::Mutex::new(0u32);
        b.iter(|| {
            let mut guard = lock.lock();
            *guard += 1;
            black_box(*guard);
        });
    });

    // tokio's admission primitive. The number INCLUDES the future and the
    // executor hop -- that is what the API costs an application.
    g.bench_function("tokio_semaphore_acquire", |b| {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime");
        let semaphore = Arc::new(tokio::sync::Semaphore::new(1024));
        b.iter(|| {
            runtime.block_on(async {
                let permit = semaphore.acquire().await.expect("permit");
                black_box(permit);
            });
        });
    });

    g.finish();
}

/// The channel shape: one bounded queue, a producer and a consumer.
fn bench_channel(c: &mut Criterion) {
    let mut g = c.benchmark_group("channel_uncontended");

    g.bench_function("snubber_gateway_roundtrip", |b| {
        let (tx, rx) = gateway::<u8>(1);
        b.iter(|| {
            tx.send(black_box(1)).expect("send");
            black_box(rx.try_recv());
        });
    });

    g.bench_function("crossbeam_bounded_roundtrip", |b| {
        let (tx, rx) = crossbeam_channel::bounded::<u8>(1024);
        b.iter(|| {
            tx.send(black_box(1)).expect("send");
            black_box(rx.try_recv());
        });
    });

    g.bench_function("flume_bounded_roundtrip", |b| {
        let (tx, rx) = flume::bounded::<u8>(1024);
        b.iter(|| {
            tx.send(black_box(1)).expect("send");
            black_box(rx.try_recv());
        });
    });

    g.bench_function("std_mpsc_sync_channel_roundtrip", |b| {
        let (tx, rx) = mpsc::sync_channel::<u8>(1024);
        b.iter(|| {
            tx.send(black_box(1)).expect("send");
            black_box(rx.try_recv());
        });
    });

    g.finish();
}

/// Six threads, one shape: take a permit, do the work, give it back.
fn bench_contended(c: &mut Criterion) {
    let mut g = c.benchmark_group("contended_6_threads");
    let concurrency = 6usize;

    {
        let node = Arc::new(
            SnubberNode::builder("compare/contended")
                .max_in_flight(65536)
                .build(),
        );
        g.bench_function("snubber_node_enter_auto_threads_6", |b| {
            let node = Arc::clone(&node);
            b.iter_custom(|iters| {
                let per_thread = (iters as usize / concurrency).max(1);
                let barrier = Arc::new(Barrier::new(concurrency + 1));
                let mut handles = Vec::with_capacity(concurrency);
                for _ in 0..concurrency {
                    let n = Arc::clone(&node);
                    let br = Arc::clone(&barrier);
                    handles.push(std::thread::spawn(move || {
                        br.wait();
                        for _ in 0..per_thread {
                            let guard = n.enter_auto(|| {}).expect("admitted");
                            black_box(guard.commit());
                        }
                    }));
                }
                let start = std::time::Instant::now();
                barrier.wait();
                for handle in handles {
                    handle.join().expect("worker panicked");
                }
                start.elapsed()
            });
        });
    }

    {
        // The TICKET under the same six threads: what does the shared
        // AtomicU64 of the HTTP perimeter cost when several Tokio workers
        // hit it at once? The occupancy is SHARED with the guard's book, so
        // this row is directly comparable with the guard's contended row.
        let node = Arc::new(
            SnubberNode::builder("compare/contended_ticket")
                .max_in_flight(65536)
                .build(),
        );
        g.bench_function("snubber_slot_ticket_threads_6", |b| {
            let node = Arc::clone(&node);
            b.iter_custom(|iters| {
                let per_thread = (iters as usize / concurrency).max(1);
                let barrier = Arc::new(Barrier::new(concurrency + 1));
                let mut handles = Vec::with_capacity(concurrency);
                for _ in 0..concurrency {
                    let n = Arc::clone(&node);
                    let br = Arc::clone(&barrier);
                    handles.push(std::thread::spawn(move || {
                        br.wait();
                        for _ in 0..per_thread {
                            let ticket = n.admit_slot().expect("admitted");
                            ticket.commit();
                        }
                    }));
                }
                let start = std::time::Instant::now();
                barrier.wait();
                for handle in handles {
                    handle.join().expect("worker panicked");
                }
                start.elapsed()
            });
        });
    }

    {
        let lock = Arc::new(parking_lot::Mutex::new(0u32));
        g.bench_function("parking_lot_mutex_threads_6", |b| {
            let lock = Arc::clone(&lock);
            b.iter_custom(|iters| {
                let per_thread = (iters as usize / concurrency).max(1);
                let barrier = Arc::new(Barrier::new(concurrency + 1));
                let mut handles = Vec::with_capacity(concurrency);
                for _ in 0..concurrency {
                    let l = Arc::clone(&lock);
                    let br = Arc::clone(&barrier);
                    handles.push(std::thread::spawn(move || {
                        br.wait();
                        for _ in 0..per_thread {
                            let mut guard = l.lock();
                            *guard += 1;
                            black_box(*guard);
                        }
                    }));
                }
                let start = std::time::Instant::now();
                barrier.wait();
                for handle in handles {
                    handle.join().expect("worker panicked");
                }
                start.elapsed()
            });
        });
    }

    {
        let counter = Arc::new(AtomicUsize::new(0));
        g.bench_function("atomic_counter_threads_6", |b| {
            let counter = Arc::clone(&counter);
            b.iter_custom(|iters| {
                let per_thread = (iters as usize / concurrency).max(1);
                let barrier = Arc::new(Barrier::new(concurrency + 1));
                let mut handles = Vec::with_capacity(concurrency);
                for _ in 0..concurrency {
                    let c = Arc::clone(&counter);
                    let br = Arc::clone(&barrier);
                    handles.push(std::thread::spawn(move || {
                        br.wait();
                        for _ in 0..per_thread {
                            let previous = c.fetch_add(1, Ordering::Relaxed);
                            black_box(previous);
                            c.fetch_sub(1, Ordering::Relaxed);
                        }
                    }));
                }
                let start = std::time::Instant::now();
                barrier.wait();
                for handle in handles {
                    handle.join().expect("worker panicked");
                }
                start.elapsed()
            });
        });
    }

    {
        g.bench_function("crossbeam_bounded_threads_6", |b| {
            b.iter_custom(|iters| {
                let (tx, rx) = crossbeam_channel::bounded::<u64>(65536);
                let per_thread = (iters as usize / concurrency).max(1);
                let barrier = Arc::new(Barrier::new(concurrency + 1));
                let draining = Arc::new(AtomicBool::new(true));
                let flag = Arc::clone(&draining);
                let drain = std::thread::spawn(move || {
                    while flag.load(Ordering::Relaxed) {
                        if rx.try_recv().is_err() {
                            std::thread::yield_now();
                        }
                    }
                });
                let mut handles = Vec::with_capacity(concurrency);
                for _ in 0..concurrency {
                    let t = tx.clone();
                    let br = Arc::clone(&barrier);
                    handles.push(std::thread::spawn(move || {
                        br.wait();
                        for index in 0..per_thread {
                            t.send(index as u64).expect("send");
                        }
                    }));
                }
                let start = std::time::Instant::now();
                barrier.wait();
                for handle in handles {
                    handle.join().expect("worker panicked");
                }
                let elapsed = start.elapsed();
                draining.store(false, Ordering::Relaxed);
                drain.join().expect("drain panicked");
                elapsed
            });
        });
    }

    g.finish();
}

criterion_group!(
    name = compare;
    config = fast();
    targets = bench_admission, bench_channel, bench_contended
);
criterion_main!(compare);
