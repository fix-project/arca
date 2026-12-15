pub(super) struct Execution {
    start: u64,
    active: u64,
}

impl Execution {
    pub(super) fn start() -> Option<Self> {
        kernel::host::trace_enabled().then(|| Self {
            start: kernel::tsc::read().as_nanos() as u64,
            active: 0,
        })
    }

    pub(super) fn add_active(&mut self, start: u64) {
        self.active += (kernel::tsc::read().as_nanos() as u64).saturating_sub(start);
    }
}

impl Drop for Execution {
    fn drop(&mut self) {
        use core::sync::atomic::Ordering::Relaxed;
        if let Some(counters) = kernel::host::os::evaluation_counters() {
            let elapsed = (kernel::tsc::read().as_nanos() as u64).saturating_sub(self.start);
            counters.trace_arca_intervals.fetch_add(1, Relaxed);
            counters.trace_arca_ns.fetch_add(self.active, Relaxed);
            counters
                .trace_fix_ns
                .fetch_add(elapsed.saturating_sub(self.active), Relaxed);
        }
    }
}
