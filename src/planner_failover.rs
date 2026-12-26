use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const FAILURE_THRESHOLD: u8 = 3;
const COOLDOWN: Duration = Duration::from_secs(600);

pub(crate) struct PlannerFailover {
    inner: Mutex<Inner>,
}

struct Inner {
    failures: u8,
    open_until: Option<Instant>,
    half_open: bool,
    generation: u64,
}

pub(crate) enum PlannerRoute {
    Planner(PlannerLease),
    Executor,
}

pub(crate) struct PlannerLease {
    owner: Arc<PlannerFailover>,
    probe: bool,
    generation: u64,
    finished: bool,
}

impl Default for PlannerFailover {
    fn default() -> Self {
        Self { inner: Mutex::new(Inner { failures: 0, open_until: None, half_open: false, generation: 0 }) }
    }
}

impl PlannerFailover {
    pub(crate) fn acquire(owner: &Arc<Self>, now: Instant) -> PlannerRoute {
        let mut inner = owner.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.half_open || inner.open_until.map(|until| now < until).unwrap_or(false) {
            return PlannerRoute::Executor;
        }
        let probe = inner.open_until.is_some();
        if probe {
            inner.half_open = true;
            inner.generation = inner.generation.wrapping_add(1);
        }
        PlannerRoute::Planner(PlannerLease {
            owner: Arc::clone(owner), probe, generation: inner.generation, finished: false,
        })
    }
}

impl PlannerLease {
    pub(crate) fn success(mut self) {
        let mut inner = self.owner.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.generation == self.generation {
            inner.failures = 0;
            if self.probe {
                inner.open_until = None;
                inner.half_open = false;
                inner.generation = inner.generation.wrapping_add(1);
            }
        }
        self.finished = true;
    }

    pub(crate) fn failure(mut self, now: Instant) {
        let mut inner = self.owner.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.generation == self.generation {
            inner.failures = inner.failures.saturating_add(1);
            if self.probe || inner.failures >= FAILURE_THRESHOLD {
                inner.open_until = Some(now + COOLDOWN);
                inner.half_open = false;
                inner.generation = inner.generation.wrapping_add(1);
            }
        }
        self.finished = true;
    }
}

impl Drop for PlannerLease {
    fn drop(&mut self) {
        if self.probe && !self.finished {
            let mut inner = self.owner.inner.lock().unwrap_or_else(|e| e.into_inner());
            if inner.generation == self.generation {
                inner.half_open = false;
                inner.generation = inner.generation.wrapping_add(1);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn planner(route: PlannerRoute) -> PlannerLease {
        match route { PlannerRoute::Planner(lease) => lease, PlannerRoute::Executor => panic!("expected planner route") }
    }

    #[test]
    fn planner_failover_opens_on_third_failure_and_probes_at_cooldown() {
        let state = Arc::new(PlannerFailover::default());
        let start = Instant::now();
        for i in 0..3 {
            planner(PlannerFailover::acquire(&state, start)).failure(start + Duration::from_secs(i));
        }
        assert!(matches!(PlannerFailover::acquire(&state, start + Duration::from_secs(601)), PlannerRoute::Executor));
        let probe = PlannerFailover::acquire(&state, start + Duration::from_secs(602));
        assert!(matches!(PlannerFailover::acquire(&state, start + Duration::from_secs(602)), PlannerRoute::Executor));
        planner(probe).success();
        assert!(matches!(PlannerFailover::acquire(&state, start + Duration::from_secs(603)), PlannerRoute::Planner(_)));
    }

    #[test]
    fn planner_failover_success_resets_streak_and_dropped_probe_releases_slot() {
        let state = Arc::new(PlannerFailover::default());
        let start = Instant::now();
        planner(PlannerFailover::acquire(&state, start)).failure(start);
        planner(PlannerFailover::acquire(&state, start + Duration::from_secs(1))).success();
        for i in 0..2 {
            planner(PlannerFailover::acquire(&state, start + Duration::from_secs(2 + i))).failure(start + Duration::from_secs(2 + i));
        }
        assert!(matches!(PlannerFailover::acquire(&state, start + Duration::from_secs(10)), PlannerRoute::Planner(_)));

        planner(PlannerFailover::acquire(&state, start + Duration::from_secs(10))).failure(start + Duration::from_secs(10));
        assert!(matches!(PlannerFailover::acquire(&state, start + Duration::from_secs(609)), PlannerRoute::Executor));
        let probe = PlannerFailover::acquire(&state, start + Duration::from_secs(610));
        drop(probe);
        let retry = PlannerFailover::acquire(&state, start + Duration::from_secs(610));
        assert!(matches!(PlannerFailover::acquire(&state, start + Duration::from_secs(610)), PlannerRoute::Executor));
        planner(retry).success();
    }

    #[test]
    fn planner_failover_ignores_stale_results_across_circuit_generations() {
        let state = Arc::new(PlannerFailover::default());
        let start = Instant::now();
        let late_success = planner(PlannerFailover::acquire(&state, start));
        let late_failure = planner(PlannerFailover::acquire(&state, start));
        for _ in 0..3 {
            planner(PlannerFailover::acquire(&state, start)).failure(start);
        }
        late_success.success();
        assert!(matches!(PlannerFailover::acquire(&state, start + Duration::from_secs(1)), PlannerRoute::Executor));
        planner(PlannerFailover::acquire(&state, start + Duration::from_secs(600))).success();
        late_failure.failure(start + Duration::from_secs(601));
        for _ in 0..2 {
            planner(PlannerFailover::acquire(&state, start + Duration::from_secs(602))).failure(start + Duration::from_secs(602));
        }
        assert!(matches!(PlannerFailover::acquire(&state, start + Duration::from_secs(603)), PlannerRoute::Planner(_)));
    }

    #[test]
    fn planner_failover_admits_one_concurrent_probe() {
        let state = Arc::new(PlannerFailover::default());
        let start = Instant::now();
        for _ in 0..3 { planner(PlannerFailover::acquire(&state, start)).failure(start); }
        let barrier = Arc::new(std::sync::Barrier::new(9));
        let threads: Vec<_> = (0..8).map(|_| {
            let state = Arc::clone(&state);
            let barrier = Arc::clone(&barrier);
            std::thread::spawn(move || {
                barrier.wait();
                let route = PlannerFailover::acquire(&state, start + Duration::from_secs(600));
                barrier.wait();
                route
            })
        }).collect();
        barrier.wait(); barrier.wait();
        let routes: Vec<_> = threads.into_iter().map(|t| t.join().unwrap()).collect();
        assert_eq!(routes.iter().filter(|r| matches!(r, PlannerRoute::Planner(_))).count(), 1);
    }

    #[test]
    fn planner_failover_failed_probe_reopens_for_ten_minutes() {
        let state = Arc::new(PlannerFailover::default());
        let start = Instant::now();
        for i in 0..3 {
            planner(PlannerFailover::acquire(&state, start)).failure(start + Duration::from_secs(i));
        }
        let probe_at = start + Duration::from_secs(620);
        planner(PlannerFailover::acquire(&state, probe_at)).failure(probe_at);
        assert!(matches!(PlannerFailover::acquire(&state, probe_at + Duration::from_secs(599)), PlannerRoute::Executor));
        assert!(matches!(PlannerFailover::acquire(&state, probe_at + Duration::from_secs(600)), PlannerRoute::Planner(_)));
    }
}
