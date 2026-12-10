//! memory_trend.rs — the leak detector as the caller sees it.
//!
//! Tripwire for the public trend contract (`src/memory.rs`): a plateau is
//! not a fall, a fall breaks the window unless a noise floor says
//! otherwise, and the trip mark can be given as a rate.

use snubber::{LeakClassification, MemoryTrend, MemoryVerdict};

#[test]
fn a_plateau_keeps_the_leak_verdict() {
    // RSS moves in allocator steps: an equal sample is not a fall.
    let mut trend: MemoryTrend<4> = MemoryTrend::new(0, 0, 3, 500);
    for sample in [100u64, 102, 102, 104] {
        trend.sample(sample);
    }
    let report = trend.verdict();
    assert_eq!(report.level, MemoryVerdict::Ok, "the level stays silent");
    assert_eq!(
        report.trend,
        LeakClassification::Rising {
            growth_kb: 4,
            rate_kb_sec: Some(2),
        },
        "the plateau did not clear the window"
    );
    assert!(report.is_leaking());
    assert!(report.is_pressured(), "a leak refuses admissions");
}

#[test]
fn a_fall_still_breaks_the_window() {
    let mut trend: MemoryTrend<4> = MemoryTrend::new(0, 0, 3, 500);
    for sample in [100u64, 102, 90, 104] {
        trend.sample(sample);
    }
    assert_eq!(
        trend.verdict().trend,
        LeakClassification::Sawtooth,
        "a fall is not noise by default"
    );
    assert!(!trend.verdict().is_leaking());
}

#[test]
fn a_flat_window_is_stable() {
    let mut trend: MemoryTrend<3> = MemoryTrend::new(0, 0, 3, 500);
    for sample in [100u64, 100, 100] {
        trend.sample(sample);
    }
    let report = trend.verdict();
    assert_eq!(
        report.trend,
        LeakClassification::Stable { growth_kb: 0 },
        "a flat working set grew nothing"
    );
    assert!(!report.is_leaking());
    assert!(!report.is_pressured());
}

#[test]
fn the_noise_floor_tolerates_a_small_dip() {
    let mut trend: MemoryTrend<4> = MemoryTrend::new(0, 0, 3, 500).with_noise_kb(50);
    assert_eq!(trend.noise_kb(), 50);
    for sample in [100u64, 200, 180, 240] {
        trend.sample(sample);
    }
    assert_eq!(
        trend.verdict().trend,
        LeakClassification::Rising {
            growth_kb: 140,
            rate_kb_sec: Some(93),
        },
        "the 20 KiB dip is inside the 50 KiB noise floor"
    );

    // The same dip without a floor breaks the window.
    let mut strict: MemoryTrend<4> = MemoryTrend::new(0, 0, 3, 500);
    for sample in [100u64, 200, 180, 240] {
        strict.sample(sample);
    }
    assert_eq!(strict.verdict().trend, LeakClassification::Sawtooth);
}

#[test]
fn the_rate_trip_names_a_leak_in_kib_per_second() {
    // 64 KiB/s over a 4-sample window at 500 ms: 96 KiB of growth.
    let mut trend: MemoryTrend<4> = MemoryTrend::with_rate_trip(0, 0, 64, 500);
    assert_eq!(trend.trip_kb(), 96);
    for sample in [100u64, 140, 180, 220] {
        trend.sample(sample);
    }
    assert_eq!(
        trend.verdict().trend,
        LeakClassification::Rising {
            growth_kb: 120,
            rate_kb_sec: Some(80),
        },
        "120 KiB over 1.5 s is 80 KiB/s"
    );

    // One third of the mark is not a leak.
    let mut calm: MemoryTrend<4> = MemoryTrend::with_rate_trip(0, 0, 64, 500);
    for sample in [100u64, 110, 120, 130] {
        calm.sample(sample);
    }
    assert_eq!(
        calm.verdict().trend,
        LeakClassification::Stable { growth_kb: 30 },
        "30 KiB over 1.5 s is under 64 KiB/s"
    );
}
