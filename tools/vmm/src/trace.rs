use common::protocol::control::{EvaluationMemory, EvaluationPhase, EvaluationStep};
use opentelemetry::{
    KeyValue,
    trace::{TraceContextExt, TracerProvider},
};
use opentelemetry_appender_tracing::layer::OpenTelemetryTracingBridge;
use opentelemetry_sdk::{
    Resource,
    logs::SdkLoggerProvider,
    trace::{BatchConfigBuilder, BatchSpanProcessor, SdkTracerProvider},
};
use std::{
    io,
    path::Path,
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
};
use tracing::Span;
use tracing_opentelemetry::OpenTelemetrySpanExt;
use tracing_subscriber::{Layer, layer::SubscriberExt};
use tracing_timing::{
    Histogram, TimingLayer,
    group::{ByField, ByName},
};

mod export;
mod metrics;
pub(crate) use metrics::MetricSamples;

pub(crate) struct Trace {
    subscriber: tracing::Dispatch,
    provider: SdkTracerProvider,
    logger: Option<SdkLoggerProvider>,
    metrics: Option<metrics::Metrics>,
    root: Mutex<Option<Span>>,
    named: AtomicBool,
}

impl Trace {
    pub(crate) fn start(
        path: Option<&Path>,
        endpoint: Option<&str>,
        repository: &Path,
        session: [u8; 16],
        node: [u8; 16],
        hostname: &str,
    ) -> io::Result<Self> {
        let resource = Resource::builder_empty()
            .with_service_name("fix")
            .with_attributes([
                KeyValue::new("fix.session", hex::encode(session)),
                KeyValue::new("fix.node", hex::encode(node)),
            ])
            .build();
        let mut builder = SdkTracerProvider::builder()
            .with_max_events_per_span(4096)
            .with_max_links_per_span(4096)
            .with_resource(resource.clone());
        for exporter in [
            endpoint
                .map(|url| export::Exporter::http(url, "traces"))
                .transpose()?,
            path.map(export::Exporter::file).transpose()?,
        ]
        .into_iter()
        .flatten()
        {
            builder = builder.with_span_processor(
                BatchSpanProcessor::builder(exporter)
                    .with_batch_config(
                        BatchConfigBuilder::default()
                            .with_max_queue_size(32768)
                            .build(),
                    )
                    .build(),
            );
        }
        let provider = builder.build();
        let logger = endpoint
            .map(|url| {
                export::Exporter::http(url, "logs").map(|exporter| {
                    SdkLoggerProvider::builder()
                        .with_resource(resource.clone())
                        .with_batch_exporter(exporter)
                        .build()
                })
            })
            .transpose()?;
        let metrics = endpoint
            .map(|url| metrics::Metrics::start(repository, url, hostname))
            .transpose()?;
        let log_layer = logger.as_ref().map(|logger| {
            OpenTelemetryTracingBridge::new(logger).with_filter(
                tracing_subscriber::filter::filter_fn(|metadata| {
                    matches!(metadata.target(), "arca.log" | "fix.diagnostic")
                }),
            )
        });
        let timings = tracing_timing::Builder::default()
            .spans(ByField("operation".into()))
            .events(ByName)
            .no_span_recursion()
            .layer(|| Histogram::new(2).unwrap())
            .with_filter(tracing_subscriber::filter::filter_fn(|metadata| {
                metadata.target() == "fix.scheduler"
            }));
        let subscriber = tracing::Dispatch::new(
            tracing_subscriber::registry()
                .with(timings)
                .with(log_layer)
                .with(
                    tracing_opentelemetry::layer()
                        .with_tracer(provider.tracer("fix.scheduler"))
                        .with_target(true)
                        .with_location(false)
                        .with_threads(false)
                        .with_tracked_inactivity(false),
                ),
        );
        let root = tracing::dispatcher::with_default(&subscriber, || {
            tracing::info_span!(
                target: "fix.scheduler", parent: None, "scheduler",
                operation = "Schedule", node = %hex::encode(node), host.name = hostname,
            )
        });
        Ok(Self {
            subscriber,
            provider,
            logger,
            metrics,
            root: Mutex::new(Some(root)),
            named: AtomicBool::new(false),
        })
    }

    pub(crate) fn metric_samples(&self) -> Option<MetricSamples> {
        self.metrics.as_ref().map(|metrics| metrics.samples.clone())
    }

    pub(crate) fn root(&self) -> Span {
        self.root.lock().unwrap().clone().unwrap_or_else(Span::none)
    }

    pub(crate) fn subscriber(&self) -> tracing::Dispatch {
        self.subscriber.clone()
    }

    pub(crate) fn command(&self, command: &str, invocation: Option<&str>, request: u64) {
        let fallback = format!("fix {}", truncate(command, 64));
        let invocation = truncate(invocation.unwrap_or(&fallback), 512).to_owned();
        let root = self.root();
        if !self.named.swap(true, Ordering::Relaxed) {
            root.set_attribute("command", invocation.clone());
        }
        root.context().span().add_event(
            "Command",
            vec![
                KeyValue::new("command", invocation),
                KeyValue::new("request", otlp_int(request)),
            ],
        );
    }

    pub(crate) fn arca_log(&self, vcpu: usize, level: log::Level, target: &str, message: &str) {
        let timestamp_ns = otlp_int(crate::profiling::clock());
        let arca_target = truncate(target, 128);
        let message = truncate(message, 512);
        tracing::dispatcher::with_default(&self.subscriber, || {
            let _root = Span::current().is_none().then(|| self.root().entered());
            macro_rules! event {
                ($level:ident) => {
                    tracing::event!(
                        name: "arca_log", target: "arca.log", tracing::Level::$level,
                        timestamp_ns, vcpu = vcpu as i64, arca_target, message,
                    )
                };
            }
            match level {
                log::Level::Error => event!(ERROR),
                log::Level::Warn => event!(WARN),
                log::Level::Info => event!(INFO),
                log::Level::Debug => event!(DEBUG),
                log::Level::Trace => event!(TRACE),
            }
        });
    }

    pub(crate) fn evaluation(&self, step: &EvaluationStep) {
        let timestamp_ns = otlp_int(crate::profiling::clock());
        tracing::dispatcher::with_default(&self.subscriber, || {
            let _root = Span::current().is_none().then(|| self.root().entered());
            let node = step.node.map(hex::encode);
            let sequence = otlp_int(step.sequence);
            macro_rules! event {
                ($phase:literal $(, $($fields:tt)*)?) => {
                    tracing::event!(
                        name: $phase, target: "fix.scheduler", tracing::Level::INFO,
                        { $($($fields)*)? }
                    )
                };
            }
            match &step.phase {
                EvaluationPhase::Log(message) => tracing::event!(
                    name: "fix_log", target: "fix.diagnostic", tracing::Level::INFO,
                    timestamp_ns, sequence, node = node.as_deref(), message = truncate(message, 512),
                ),
                EvaluationPhase::Started => event!("started"),
                EvaluationPhase::ScheduleStarted { root, .. } => event!(
                    "schedule_started",
                    root = root.map(|(id, _)| hex::encode(id)).as_deref(),
                    root_operation = root.map(|(_, op)| op.to_string()).as_deref(),
                ),
                EvaluationPhase::ScheduleTiming {
                    prepare_ns,
                    queued_ns,
                    running_ns,
                } => {
                    event!(
                        "schedule_timing",
                        prepare_ns = otlp_int(*prepare_ns),
                        queued_ns = otlp_int(*queued_ns),
                        running_ns = running_ns.map(otlp_int),
                    )
                }
                EvaluationPhase::Finished {
                    elapsed_ns,
                    outcome,
                    bytes,
                } => {
                    event!("finished", elapsed_ns = otlp_int(*elapsed_ns), outcome = %outcome, bytes = bytes.map(otlp_int),)
                }
                EvaluationPhase::Progress { completed, total } => {
                    event!(
                        "progress",
                        completed = otlp_int(*completed),
                        total = otlp_int(*total),
                    )
                }
                EvaluationPhase::Memory(EvaluationMemory::Pending { requested }) => {
                    event!("pending", requested = otlp_int(*requested),)
                }
                EvaluationPhase::Memory(EvaluationMemory::Admitted { reserved, used }) => {
                    event!(
                        "admitted",
                        reserved = otlp_int(*reserved),
                        used = otlp_int(*used),
                    )
                }
            }
        });
    }
    pub(crate) fn finish(&self) {
        let Some(root) = self.root.lock().unwrap().take() else {
            return;
        };
        let timings = self
            .subscriber
            .downcast_ref::<TimingLayer<ByField, ByName>>()
            .unwrap();
        timings.force_synchronize();
        tracing::dispatcher::with_default(&self.subscriber, || {
            let _root = root.enter();
            timings.with_histograms(|groups| {
                for (operation, events) in groups {
                    for (event, histogram) in events {
                        let samples = histogram.len();
                        if samples != 0 {
                            tracing::info!(
                                target: "fix.timing",
                                operation = operation.as_str(), event = *event, samples = otlp_int(samples),
                                p50_ns = otlp_int(histogram.value_at_quantile(0.50)),
                                p95_ns = otlp_int(histogram.value_at_quantile(0.95)),
                                max_ns = otlp_int(histogram.max()),
                            );
                        }
                    }
                }
            });
        });
        root.context().span().end();
        drop(root);
        if let Err(error) = self.provider.shutdown() {
            log::warn!("could not flush OTLP traces: {error}");
        }
        if let Some(logger) = &self.logger
            && let Err(error) = logger.shutdown()
        {
            log::warn!("could not flush OTLP logs: {error}");
        }
        if let Some(metrics) = &self.metrics {
            metrics.finish();
        }
    }
}

impl Drop for Trace {
    fn drop(&mut self) {
        self.finish();
    }
}

pub(super) fn otlp_int(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

pub(super) fn truncate(text: &str, limit: usize) -> &str {
    &text[..text.floor_char_boundary(limit)]
}

#[cfg(test)]
mod tests {
    use super::*;
    use common::protocol::control::{EvaluationOperation, EvaluationOutcome, EvaluationTask};
    use serde_json::Value;
    use std::collections::BTreeMap;

    #[test]
    fn scheduler_trace_distinguishes_owned_work_from_reused_work() {
        use crate::scheduler_spans::SchedulerSpans;
        use common::protocol::control::{
            ActiveEvaluation, AdviceEvent, EvaluationIdentity, EvaluationState,
        };

        let path = std::env::temp_dir().join(format!(
            "fix-dependency-trace-{}.json",
            hex::encode(crate::service::identity().unwrap())
        ));
        let node = [2; 16];
        let trace = Trace::start(
            Some(&path),
            None,
            Path::new("/test-repo"),
            [1; 16],
            node,
            "test-host",
        )
        .unwrap();
        let mut scheduler = SchedulerSpans::default();
        scheduler.set_subscriber(trace.subscriber(), trace.root());
        scheduler.hostname(node, "test-host");
        let evaluation = |id| EvaluationIdentity {
            node,
            id: [id; 32],
            operation: EvaluationOperation::Evaluate,
        };
        let owner = evaluation(3);
        let waiter = evaluation(4);
        for (sequence, evaluation) in [(0, owner), (1, waiter)] {
            scheduler.step(
                node,
                &EvaluationStep {
                    node: None,
                    sequence,
                    location: Vec::new(),
                    task: EvaluationTask {
                        id: [5; 32],
                        operation: Some(EvaluationOperation::Schedule),
                        ..EvaluationTask::default()
                    },
                    phase: EvaluationPhase::ScheduleStarted {
                        root: Some((evaluation.id, evaluation.operation)),
                        command: None,
                    },
                    cause: None,
                    parents: Vec::new(),
                },
                true,
            );
        }
        let child = EvaluationIdentity {
            node,
            id: [6; 32],
            operation: EvaluationOperation::Load,
        };
        let mut task = EvaluationTask {
            id: child.id,
            operation: Some(child.operation),
            ..EvaluationTask::default()
        };
        scheduler.activity(
            child,
            1,
            Some(ActiveEvaluation {
                node,
                location: Vec::new(),
                task: task.clone(),
                elapsed_ns: 0,
                state: EvaluationState::Running,
                parents: vec![owner],
                progress: None,
                anonymous: true,
                memory: None,
            }),
            Some(owner),
            true,
            64,
        );
        task.issued_advice.push(AdviceEvent {
            timestamp_ns: 0,
            target: waiter.id,
            key: b"test".to_vec(),
            payload: b"learned".to_vec(),
        });
        scheduler.step(
            node,
            &EvaluationStep {
                node: Some(node),
                sequence: 0,
                location: Vec::new(),
                task,
                phase: EvaluationPhase::Finished {
                    elapsed_ns: 1,
                    outcome: EvaluationOutcome::Completed,
                    bytes: None,
                },
                cause: Some(owner),
                parents: Vec::new(),
            },
            false,
        );
        scheduler.activity(child, 2, None, None, true, 64);
        scheduler.dependency(waiter, child);
        scheduler.close();
        drop(trace);

        let file = std::fs::read_to_string(&path).unwrap();
        std::fs::remove_file(path).unwrap();
        let batches: Vec<Value> = file
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let spans: Vec<_> = batches
            .iter()
            .flat_map(|batch| batch["resourceSpans"].as_array().unwrap())
            .flat_map(|resource| resource["scopeSpans"].as_array().unwrap())
            .flat_map(|scope| scope["spans"].as_array().unwrap())
            .collect();
        let find = |id: [u8; 32]| {
            let name = hex::encode(id);
            spans
                .iter()
                .copied()
                .find(|span| {
                    span["attributes"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|attribute| {
                            attribute["key"] == "fix.name"
                                && attribute["value"]["stringValue"] == name
                        })
                })
                .unwrap()
        };
        let (owner, waiter, child) = (find(owner.id), find(waiter.id), find(child.id));
        assert_eq!(child["parentSpanId"], owner["spanId"]);
        let relationships: std::collections::BTreeSet<_> = waiter["links"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|link| link["spanId"] == child["spanId"])
            .flat_map(|link| link["attributes"].as_array().unwrap())
            .filter(|attribute| attribute["key"] == "relationship")
            .filter_map(|attribute| attribute["value"]["stringValue"].as_str())
            .collect();
        assert_eq!(
            relationships,
            ["advisor", "dependency"].into_iter().collect()
        );
    }

    #[test]
    fn sends_otlp_signals_to_the_configured_receiver() {
        use common::protocol::control::{MachineProgress, RuntimeStats};
        use std::{
            io::{BufRead, BufReader, Read, Write},
            net::TcpListener,
            time::Duration,
        };

        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let trace = Trace::start(
            None,
            Some(&endpoint),
            Path::new("/test-repo"),
            [1; 16],
            [2; 16],
            "test-host",
        )
        .unwrap();
        let receiver = std::thread::spawn(move || {
            let mut payloads = BTreeMap::new();
            while payloads.len() < 3 {
                let (mut connection, _) = listener.accept().unwrap();
                connection
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                let mut reader = BufReader::new(&mut connection);
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let [method, path, _] = line.split_whitespace().collect::<Vec<_>>()[..] else {
                    panic!("invalid HTTP request: {line}");
                };
                assert_eq!(method, "POST");
                let path = path.to_owned();
                let mut size = 0;
                loop {
                    line.clear();
                    assert_ne!(reader.read_line(&mut line).unwrap(), 0);
                    if line.trim().is_empty() {
                        break;
                    }
                    if let Some((name, value)) = line.split_once(':')
                        && name.eq_ignore_ascii_case("content-length")
                    {
                        size = value.trim().parse().unwrap();
                    }
                }
                let mut body = vec![0; size];
                reader.read_exact(&mut body).unwrap();
                connection.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}").unwrap();
                payloads.insert(path, serde_json::from_slice::<Value>(&body).unwrap());
            }
            payloads
        });
        trace.command("eval", Some("fix eval 42u64"), 1);
        trace.arca_log(0, log::Level::Info, "probe", "collector log");
        let node = MachineProgress {
            node: Some([2; 16]),
            runtime: Some(RuntimeStats {
                memory_total: 65536,
                memory_reserved: 32768,
                memory_reserved_used: 8192,
                memory_unreserved_used: 4096,
                ..RuntimeStats::default()
            }),
            ..MachineProgress::default()
        };
        let alias = MachineProgress {
            location: vec!["alias".into()],
            ..node.clone()
        };
        trace.metric_samples().unwrap().update(&[alias, node]);
        drop(trace);
        let payloads = receiver.join().unwrap();
        let span = payloads["/v1/traces"]["resourceSpans"][0]["scopeSpans"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|scope| scope["spans"].as_array().unwrap())
            .find(|span| span["name"] == "scheduler")
            .unwrap();
        assert!(
            span["events"]
                .as_array()
                .unwrap()
                .iter()
                .any(|event| event["name"] == "Command")
        );
        let log = &payloads["/v1/logs"]["resourceLogs"][0]["scopeLogs"][0]["logRecords"][0];
        assert_eq!(log["body"]["stringValue"], "collector log");
        let scopes = payloads["/v1/metrics"]["resourceMetrics"][0]["scopeMetrics"]
            .as_array()
            .unwrap();
        assert!(scopes.iter().any(|scope| {
            scope["scope"]["name"] == "fix.coupon_collector"
                && scope["metrics"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|metric| metric["name"] == "fix.coupons.collected")
        }));
        let arca = scopes
            .iter()
            .find(|scope| scope["scope"]["name"] == "arca")
            .unwrap();
        let memory = arca["metrics"]
            .as_array()
            .unwrap()
            .iter()
            .find(|metric| metric["name"] == "fix.memory")
            .unwrap();
        let points = memory["gauge"]["dataPoints"].as_array().unwrap();
        assert_eq!(points.len(), 4);
        assert!(points.iter().all(|point| {
            point["attributes"]
                .as_array()
                .unwrap()
                .iter()
                .any(|attr| attr["key"] == "fix.node" && attr["value"]["stringValue"] == "local")
        }));
        assert_eq!(
            points
                .iter()
                .map(|point| point["asInt"].as_str().unwrap().parse::<u64>().unwrap())
                .sum::<u64>(),
            65536
        );
    }

    #[test]
    fn routes_diagnostics_and_scheduler_events() {
        let path = std::env::temp_dir().join(format!(
            "arca-trace-{}.json",
            hex::encode(crate::service::identity().unwrap())
        ));
        let trace = Trace::start(
            Some(&path),
            None,
            Path::new("/test-repo"),
            [1; 16],
            [2; 16],
            "test-host",
        )
        .unwrap();
        let message = "x".repeat(511);
        trace.arca_log(3, log::Level::Warn, "arca::kernel", &format!("{message}é"));
        trace.evaluation(&EvaluationStep {
            cause: None,
            node: Some([2; 16]),
            sequence: 17,
            parents: Vec::new(),
            location: Vec::new(),
            task: EvaluationTask {
                id: [4; 32],
                operation: Some(EvaluationOperation::Apply),
                title: "compile".into(),
                ..EvaluationTask::default()
            },
            phase: EvaluationPhase::Finished {
                elapsed_ns: 123,
                outcome: EvaluationOutcome::Completed,
                bytes: None,
            },
        });
        trace.evaluation(&EvaluationStep {
            cause: None,
            node: Some([2; 16]),
            sequence: 18,
            parents: Vec::new(),
            location: Vec::new(),
            task: EvaluationTask::default(),
            phase: EvaluationPhase::Log("guest diagnostic".into()),
        });
        drop(trace);

        let data = std::fs::read_to_string(&path).unwrap();
        std::fs::remove_file(path).unwrap();
        let batches: Vec<Value> = data
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let root = batches
            .iter()
            .flat_map(|batch| batch["resourceSpans"][0]["scopeSpans"].as_array().unwrap())
            .flat_map(|scope| scope["spans"].as_array().unwrap())
            .find(|span| span["name"] == "scheduler")
            .unwrap();
        let event = |name: &str| {
            root["events"]
                .as_array()
                .unwrap()
                .iter()
                .find(|event| event["name"] == name)
                .unwrap()
        };
        let has = |event: &Value, key: &str, value: Value| {
            event["attributes"]
                .as_array()
                .unwrap()
                .iter()
                .any(|attr| attr["key"] == key && attr["value"] == value)
        };
        let log = event(&message);
        assert!(has(
            log,
            "target",
            serde_json::json!({"stringValue":"arca.log"})
        ));
        assert!(has(log, "level", serde_json::json!({"stringValue":"WARN"})));
        assert!(has(log, "vcpu", serde_json::json!({"intValue":"3"})));
        let step = event("finished");
        assert!(has(
            step,
            "elapsed_ns",
            serde_json::json!({"intValue":"123"})
        ));
        assert!(has(
            event("guest diagnostic"),
            "target",
            serde_json::json!({"stringValue":"fix.diagnostic"})
        ));
    }
}
