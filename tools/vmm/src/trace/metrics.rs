use common::protocol::control::{MachineProgress, RuntimeStats};
use opentelemetry::{KeyValue, metrics::MeterProvider};
use opentelemetry_sdk::{
    Resource,
    metrics::{PeriodicReader, SdkMeterProvider},
};
use std::{
    collections::BTreeMap,
    hash::{DefaultHasher, Hash, Hasher},
    io,
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

type Samples = Vec<(KeyValue, RuntimeStats)>;

#[derive(Clone, Default)]
pub(crate) struct MetricSamples(Arc<Mutex<Samples>>);

impl MetricSamples {
    pub(crate) fn update(&self, machines: &[MachineProgress]) {
        if let Ok(mut samples) = self.0.try_lock() {
            samples.clear();
            let mut nodes = BTreeMap::<_, MachineProgress>::new();
            for machine in machines {
                if let Some(node) = machine.node
                    && machine.runtime.is_some()
                {
                    nodes
                        .entry(node)
                        .and_modify(|entry| entry.merge(machine))
                        .or_insert_with(|| machine.clone());
                }
            }
            samples.extend(nodes.into_values().filter_map(|machine| {
                let location = if machine.location.is_empty() {
                    "local".to_owned()
                } else {
                    machine.location.join("!")
                };
                Some((KeyValue::new("fix.node", location), machine.runtime?))
            }));
        }
    }
}

pub(super) struct Metrics {
    provider: SdkMeterProvider,
    pub(super) samples: MetricSamples,
}

impl Metrics {
    pub(super) fn start(repository: &Path, endpoint: &str, hostname: &str) -> io::Result<Self> {
        let reader = PeriodicReader::builder(super::export::Exporter::http(endpoint, "metrics")?)
            .with_interval(Duration::from_secs(2))
            .build();
        let mut identity = DefaultHasher::new();
        repository.hash(&mut identity);
        if !hostname.is_empty() {
            let mut padded = [0u8; 256];
            let bytes = hostname.as_bytes();
            let len = bytes.len().min(padded.len());
            padded[..len].copy_from_slice(&bytes[..len]);
            padded.hash(&mut identity);
        }
        let repository_name = repository
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("Fix");
        let resource = Resource::builder_empty()
            .with_service_name("fix")
            .with_attributes([
                KeyValue::new("fix.repository", repository_name.to_owned()),
                KeyValue::new("fix.repository.id", format!("{:016x}", identity.finish())),
            ])
            .build();
        let provider = SdkMeterProvider::builder()
            .with_resource(resource)
            .with_reader(reader)
            .build();
        let scheduler = provider.meter("fix.scheduler");
        let arca = provider.meter("arca");
        let collector = provider.meter("fix.coupon_collector");
        let samples = MetricSamples::default();

        scheduler
            .u64_observable_gauge("fix.workers")
            .with_unit("{worker}")
            .with_description("Scheduler workers by state")
            .with_callback({
                let samples = samples.clone();
                move |observer| {
                    for (node, stats) in samples.0.lock().unwrap().iter() {
                        let busy = stats.busy_workers.min(stats.workers);
                        for (state, value) in [("busy", busy), ("idle", stats.workers - busy)] {
                            observer.observe(value, &[node.clone(), KeyValue::new("state", state)]);
                        }
                    }
                }
            })
            .build();
        scheduler
            .u64_observable_gauge("fix.tasks.queued")
            .with_unit("{task}")
            .with_description("Runnable work waiting for a worker or admission")
            .with_callback({
                let samples = samples.clone();
                move |observer| {
                    for (node, stats) in samples.0.lock().unwrap().iter() {
                        observer.observe(stats.queued, std::slice::from_ref(node));
                    }
                }
            })
            .build();
        scheduler
            .u64_observable_counter("fix.tasks.completed")
            .with_unit("{task}")
            .with_description("Completed application executions")
            .with_callback({
                let samples = samples.clone();
                move |observer| {
                    for (node, stats) in samples.0.lock().unwrap().iter() {
                        observer.observe(stats.completed, std::slice::from_ref(node));
                    }
                }
            })
            .build();
        arca.u64_observable_gauge("fix.memory")
            .with_unit("By")
            .with_description("Memory capacity partitioned by admission and use")
            .with_callback({
                let samples = samples.clone();
                move |observer| {
                    for (node, stats) in samples.0.lock().unwrap().iter() {
                        let available = stats
                            .memory_total
                            .saturating_sub(stats.memory_reserved)
                            .saturating_sub(stats.memory_unreserved_used);
                        for (state, value) in [
                            ("application", stats.memory_reserved_used),
                            (
                                "reserved",
                                stats
                                    .memory_reserved
                                    .saturating_sub(stats.memory_reserved_used),
                            ),
                            ("unreserved", stats.memory_unreserved_used),
                            ("available", available),
                        ] {
                            observer.observe(value, &[node.clone(), KeyValue::new("state", state)]);
                        }
                    }
                }
            })
            .build();
        arca.f64_observable_counter("fix.cpu.time")
            .with_unit("s")
            .with_description("Runtime CPU time by mode")
            .with_callback({
                let samples = samples.clone();
                move |observer| {
                    for (node, stats) in samples.0.lock().unwrap().iter() {
                        if let Some(total) = stats.cpu_ns {
                            let observe = |mode, value| {
                                observer.observe(
                                    value as f64 / 1e9,
                                    &[node.clone(), KeyValue::new("cpu.mode", mode)],
                                );
                            };
                            if let Some(system) = stats.system_cpu_ns {
                                let system = system.min(total);
                                observe("user", total - system);
                                observe("system", system);
                            } else {
                                observe("unknown", total);
                            }
                        }
                    }
                }
            })
            .build();
        collector
            .u64_observable_counter("fix.coupons.collected")
            .with_unit("{coupon}")
            .with_description("Coupons collected by the runtime")
            .with_callback({
                let samples = samples.clone();
                move |observer| {
                    for (node, stats) in samples.0.lock().unwrap().iter() {
                        observer.observe(stats.coupons_collected, std::slice::from_ref(node));
                    }
                }
            })
            .build();

        Ok(Self { provider, samples })
    }

    pub(super) fn finish(&self) {
        if let Err(error) = self.provider.shutdown() {
            log::warn!("could not flush OTLP metrics: {error}");
        }
    }
}
