use std::time::{Duration, Instant};

use super::wall_meter;
use crate::bundle::PreprocessPhase;
use crate::config::PreprocessClock;
use crate::preprocess::meter::{PreprocessMeter, UNITS_PER_MS};

#[test]
fn deterministic_marks_read_charged_work_and_configured_clamps() {
    let mut meter = PreprocessMeter::new(PreprocessClock::Deterministic {
        configured_wall_ms: Some(7_000),
    });
    let budget = meter.clock.limit(Duration::from_millis(20_000), None);
    assert_eq!(budget, Duration::from_millis(7_000));
    let mark = meter.begin(PreprocessPhase::Equivalence, budget);
    let per_ms = UNITS_PER_MS;
    meter.charge(2 * per_ms);
    assert_eq!(meter.elapsed_ms(mark), 2);
    meter.finish_phase(mark);
    let trace = meter.into_trace().expect("deterministic mode traces");
    assert_eq!(trace.total_units, 2 * per_ms);
    assert_eq!(trace.phases[0].budget_units, 7_000 * per_ms);
    assert_eq!(trace.phases[0].spent_units, 2 * per_ms);
    assert!(!trace.phases[0].wall_capped);
}

#[test]
fn a_deterministic_phase_reads_its_work_however_long_its_wall() {
    let mut meter = PreprocessMeter::new(PreprocessClock::Deterministic {
        configured_wall_ms: None,
    });
    let nominal = Duration::from_millis(1);
    let past = Instant::now()
        .checked_sub(Duration::from_secs(1))
        .unwrap_or_else(Instant::now);
    assert_eq!(
        meter.clock.limit(nominal, Some(past)),
        nominal,
        "deterministic budget ignores a past wall deadline",
    );
    let mark = meter.begin(PreprocessPhase::Dve, nominal);
    meter.charge(UNITS_PER_MS / 2);
    assert_eq!(meter.elapsed(mark), Duration::ZERO, "half a ms of work");
    meter.charge(UNITS_PER_MS / 2);
    assert_eq!(
        meter.elapsed(mark),
        Duration::from_millis(1),
        "one ms of work"
    );
    assert_eq!(meter.phase_stop(past, nominal), None, "no wall stop");
    assert_eq!(
        wall_meter().phase_stop(past, nominal),
        past.checked_add(nominal),
        "wall clock stops at started + nominal",
    );
    meter.finish_phase(mark);

    let trace = meter.into_trace().expect("deterministic mode traces");
    assert!(!trace.phases[0].wall_capped);
    assert!(!trace.backstop_reached);
}

#[test]
fn wall_clock_keeps_remaining_deadline_clamps_and_no_decision_trace() {
    let meter = wall_meter();
    let past = Instant::now() - Duration::from_secs(1);
    assert_eq!(
        meter.clock.limit(Duration::from_secs(5), Some(past)),
        Duration::ZERO,
    );
    assert!(meter.into_trace().is_none());
}

#[test]
fn a_passed_backstop_spends_every_deterministic_allowance() {
    let past = Instant::now() - Duration::from_secs(1);
    let mut meter = PreprocessMeter::new(PreprocessClock::Deterministic {
        configured_wall_ms: None,
    })
    .with_backstop(Some(past));
    let budget = meter.clock.limit(Duration::from_secs(5), None);
    assert_eq!(
        budget,
        Duration::from_secs(5),
        "work allowances ignore the wall"
    );
    let mark = meter.begin(PreprocessPhase::Backbone, budget);
    assert!(meter.elapsed(mark) >= budget);
    assert_eq!(meter.wall_stop(None), Some(past));
    meter.finish_phase(mark);
    let trace = meter.into_trace().expect("deterministic mode traces");
    assert!(trace.backstop_reached);
    assert!(trace.phases[0].wall_capped);
}

#[test]
fn a_backstop_not_yet_reached_leaves_charged_work_the_only_reading() {
    let later = Instant::now() + Duration::from_secs(3_600);
    let mut meter = PreprocessMeter::new(PreprocessClock::Deterministic {
        configured_wall_ms: None,
    })
    .with_backstop(Some(later));
    let mark = meter.begin(PreprocessPhase::Backbone, Duration::from_secs(5));
    meter.charge(2 * UNITS_PER_MS);
    assert_eq!(meter.elapsed_ms(mark), 2);
    let sooner = Instant::now() + Duration::from_secs(60);
    assert_eq!(
        meter.wall_stop(Some(later + Duration::from_secs(1))),
        Some(later)
    );
    assert_eq!(
        meter.wall_stop(Some(sooner)),
        Some(sooner),
        "the phase's wall cap"
    );
    assert!(
        !meter
            .into_trace()
            .expect("deterministic mode traces")
            .backstop_reached
    );
}
