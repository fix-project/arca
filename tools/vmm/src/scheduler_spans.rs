#[cfg(feature = "tracing")]
use crate::trace::{otlp_int, truncate};
#[cfg(feature = "tracing")]
use common::protocol::control::EvaluationTask;
use common::protocol::control::{
    ActiveEvaluation, EvaluationIdentity, EvaluationMemory, EvaluationOperation, EvaluationPhase,
    EvaluationState, EvaluationStep,
};
#[cfg(feature = "tracing")]
use opentelemetry::trace::{SpanContext, SpanId, TraceContextExt};
use std::{
    collections::{BTreeMap, BTreeSet},
    time::Instant,
};
#[cfg(feature = "tracing")]
use tracing::{Dispatch, Span, field};
#[cfg(feature = "tracing")]
use tracing_opentelemetry::OpenTelemetrySpanExt;
#[cfg(not(feature = "tracing"))]
type Span = ();
#[cfg(feature = "tracing")]
use tracing_subscriber::Registry;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Key {
    node: [u8; 16],
    task: [u8; 32],
    operation: Option<EvaluationOperation>,
    request: Option<u64>,
}

impl Key {
    fn task(row: &ActiveEvaluation) -> Self {
        Self {
            node: row.node,
            task: row.task.id,
            operation: row.task.operation,
            request: None,
        }
    }
}

impl From<EvaluationIdentity> for Key {
    fn from(id: EvaluationIdentity) -> Self {
        Self {
            node: id.node,
            task: id.id,
            operation: Some(id.operation),
            request: None,
        }
    }
}

struct ActiveSpan {
    #[cfg(feature = "tracing")]
    span: Span,
    #[cfg(feature = "tracing")]
    owner: Option<Span>,
    #[cfg(feature = "tracing")]
    native_started: bool,
    #[cfg(feature = "tracing")]
    remote_attempts: BTreeSet<[u8; 16]>,
    row: ActiveEvaluation,
    updated: Instant,
    graph: bool,
    #[cfg(feature = "tracing")]
    evaluation: Option<EvaluationIdentity>,
}

impl ActiveSpan {
    fn finish(&self) {
        #[cfg(feature = "tracing")]
        self.span.context().span().end();
    }

    fn update(&mut self, mut row: ActiveEvaluation, _hostname: Option<&str>) {
        if row.task.title.is_empty() {
            row.task.title.clone_from(&self.row.task.title);
        }
        if row.task.name.is_empty() {
            row.task.name.clone_from(&self.row.task.name);
        }
        if row.task.callable.is_none() {
            row.task.callable.clone_from(&self.row.task.callable);
        }
        self.updated = Instant::now();
        #[cfg(feature = "tracing")]
        if !self.span.is_disabled() {
            if !self.native_started && entered_arca(&row) {
                self.span
                    .context()
                    .span()
                    .add_event("Arca function started", Vec::new());
                self.native_started = true;
            }
            record_advice(&self.span, &row.task, Some(&self.row.task));
            if self.row.node != row.node {
                self.span.record("node", hex::encode(row.node));
                self.span
                    .set_attribute("host.name", _hostname.unwrap_or_default().to_owned());
                self.span.context().span().add_event(
                    "Placement changed",
                    vec![
                        opentelemetry::KeyValue::new("source.node", hex::encode(self.row.node)),
                        opentelemetry::KeyValue::new("node", hex::encode(row.node)),
                        opentelemetry::KeyValue::new(
                            "host.name",
                            _hostname.unwrap_or_default().to_owned(),
                        ),
                    ],
                );
            }
            if self.row.state != row.state {
                let event = match row.state {
                    EvaluationState::Pending => "Queued",
                    EvaluationState::Running => "Running",
                    EvaluationState::Blocked => "Blocked",
                };
                self.span.context().span().add_event(event, Vec::new());
            }
            if self.row.task.name != row.task.name {
                self.span.record("label", row.task.name.as_str());
            }
            if self.row.task.title != row.task.title
                || self.row.task.name != row.task.name
                || self.row.task.callable != row.task.callable
            {
                self.span.context().span().update_name(span_name(&row.task));
            }
            if self.row.progress != row.progress {
                record_progress(&self.span, row.progress);
            }
            if self.row.memory != row.memory {
                record_memory(&self.span, row.memory);
            }
        }
        self.row = row;
    }

    fn elapsed(&self) -> u64 {
        self.row
            .elapsed_ns
            .saturating_add(self.updated.elapsed().as_nanos() as u64)
    }
}

#[cfg(feature = "tracing")]
fn span_name(task: &EvaluationTask) -> String {
    let title = common::progress::display_task_title(task);
    if !title.is_empty() {
        return truncate(&title, 160).to_owned();
    }
    let full = hex::encode(task.id);
    let mut name = common::progress::display_task_name(task);
    if name == full {
        name = short_name(&full);
    }
    task.operation
        .filter(|operation| *operation != EvaluationOperation::Schedule)
        .map_or_else(|| name.clone(), |operation| format!("{operation} {name}"))
}

#[cfg(feature = "tracing")]
fn short_name(full: &str) -> String {
    format!("{}.{}", &full[..8], &full[62..])
}

#[cfg(feature = "tracing")]
fn entered_arca(row: &ActiveEvaluation) -> bool {
    row.task.operation == Some(EvaluationOperation::Apply)
        && matches!(row.memory, Some(EvaluationMemory::Admitted { .. }))
}

#[cfg(feature = "tracing")]
fn advice_text(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(text) if !text.chars().any(char::is_control) => text.to_owned(),
        _ => format!("0x{}", hex::encode(bytes)),
    }
}

#[cfg(feature = "tracing")]
fn record_advice(span: &Span, task: &EvaluationTask, previous: Option<&EvaluationTask>) {
    for (key, value) in &task.advice {
        if previous.is_some_and(|previous| previous.advice.get(key) == Some(value)) {
            continue;
        }
        span.set_attribute(
            format!("fix.advice.{}", advice_text(key)),
            advice_text(&value.payload),
        );
    }
}

#[cfg(feature = "tracing")]
fn record_progress(span: &Span, progress: Option<(u64, u64)>) {
    if let Some((completed, total)) = progress {
        span.record("progress.completed", otlp_int(completed));
        span.record("progress.total", otlp_int(total));
    }
}

#[cfg(feature = "tracing")]
fn record_memory(span: &Span, memory: Option<EvaluationMemory>) {
    match memory {
        Some(EvaluationMemory::Pending { requested }) => {
            span.record("memory.requested_bytes", otlp_int(requested));
        }
        Some(EvaluationMemory::Admitted { reserved, used }) => {
            span.record("memory.reserved_bytes", otlp_int(reserved));
            span.record("memory.used_bytes", otlp_int(used));
        }
        None => {}
    }
}

pub(super) struct SchedulerSpans {
    #[cfg(feature = "tracing")]
    subscriber: Dispatch,
    #[cfg(feature = "tracing")]
    root: Span,
    #[cfg(feature = "tracing")]
    summary: BTreeMap<EvaluationOperation, (u64, u64)>,
    #[cfg(feature = "tracing")]
    requests: BTreeMap<EvaluationIdentity, BTreeSet<Key>>,
    #[cfg(feature = "tracing")]
    placements: BTreeMap<Key, Key>,
    #[cfg(feature = "tracing")]
    hostnames: BTreeMap<[u8; 16], String>,
    #[cfg(feature = "tracing")]
    evaluation_requests: BTreeMap<Key, EvaluationIdentity>,
    #[cfg(feature = "tracing")]
    completed: BTreeMap<Key, (SpanContext, SpanId)>,
    #[cfg(feature = "tracing")]
    links: BTreeSet<([u8; 8], [u8; 8], &'static str)>,
    #[cfg(feature = "tracing")]
    advice_sources: BTreeMap<[u8; 32], BTreeMap<Vec<u8>, SpanContext>>,
    active: BTreeMap<Key, ActiveSpan>,
    sample_ns: u64,
    activity: BTreeMap<Key, u64>,
}

impl Default for SchedulerSpans {
    fn default() -> Self {
        Self {
            #[cfg(feature = "tracing")]
            subscriber: Dispatch::new(Registry::default()),
            #[cfg(feature = "tracing")]
            root: Span::none(),
            #[cfg(feature = "tracing")]
            summary: BTreeMap::new(),
            #[cfg(feature = "tracing")]
            requests: BTreeMap::new(),
            #[cfg(feature = "tracing")]
            placements: BTreeMap::new(),
            #[cfg(feature = "tracing")]
            hostnames: BTreeMap::new(),
            #[cfg(feature = "tracing")]
            evaluation_requests: BTreeMap::new(),
            #[cfg(feature = "tracing")]
            completed: BTreeMap::new(),
            #[cfg(feature = "tracing")]
            links: BTreeSet::new(),
            #[cfg(feature = "tracing")]
            advice_sources: BTreeMap::new(),
            active: BTreeMap::new(),
            sample_ns: 0,
            activity: BTreeMap::new(),
        }
    }
}

impl SchedulerSpans {
    #[cfg(feature = "tracing")]
    pub(super) fn set_subscriber(&mut self, subscriber: Dispatch, root: Span) {
        self.subscriber = subscriber;
        self.root = root;
    }

    #[cfg(feature = "tracing")]
    pub(super) fn hostname(&mut self, node: [u8; 16], hostname: &str) {
        if let std::collections::btree_map::Entry::Vacant(entry) = self.hostnames.entry(node) {
            entry.insert(hostname.to_owned());
            for active in self
                .active
                .values()
                .filter(|active| active.row.node == node)
            {
                active.span.set_attribute("host.name", hostname.to_owned());
            }
        }
    }

    #[cfg(feature = "tracing")]
    pub(super) fn evaluation_request(
        &mut self,
        node: [u8; 16],
        input: [u8; 32],
        application: [u8; 32],
    ) {
        let key = self.logical_key(Key::from(EvaluationIdentity {
            node,
            id: input,
            operation: EvaluationOperation::Evaluate,
        }));
        let parent = EvaluationIdentity {
            node,
            id: application,
            operation: EvaluationOperation::Apply,
        };
        if self.evaluation_requests.len() >= 65536 {
            self.evaluation_requests.pop_first();
        }
        self.evaluation_requests.entry(key).or_insert(parent);
        if let Some(row) = self.active.get(&key).map(|active| active.row.clone()) {
            self.set(key, row, None, None, false);
            self.link_parents(Some(key));
        }
    }

    fn logical_key(&self, key: Key) -> Key {
        #[cfg(feature = "tracing")]
        if !self.root.is_disabled() {
            if let Some(request) = self.placements.get(&key) {
                return *request;
            }
            if key.request.is_none()
                && let Some(operation) = key.operation
                && let Some(requests) = self.requests.get(&EvaluationIdentity {
                    node: key.node,
                    id: key.task,
                    operation,
                })
                && requests.len() == 1
            {
                return *requests.first().unwrap();
            }
        }
        key
    }

    #[cfg(feature = "tracing")]
    pub(super) fn delegation(
        &mut self,
        remote: EvaluationIdentity,
        local: EvaluationIdentity,
        started: bool,
    ) {
        let key = self.logical_key(Key::from(local));
        if started {
            if self.placements.len() >= 65536 {
                self.placements.pop_first();
            }
            self.placements.insert(Key::from(remote), key);
            let mut row = self.active.get(&key).map_or_else(
                || ActiveEvaluation {
                    node: local.node,
                    task: EvaluationTask {
                        id: local.id,
                        operation: Some(local.operation),
                        ..EvaluationTask::default()
                    },
                    state: EvaluationState::Running,
                    location: Vec::new(),
                    elapsed_ns: 0,
                    parents: Vec::new(),
                    progress: None,
                    anonymous: true,
                    memory: None,
                },
                |active| active.row.clone(),
            );
            let origin = row.node;
            row.node = remote.node;
            self.set(key, row, None, None, true);
            self.link_parents(Some(key));
            if let Some(task) = self.active.get_mut(&key) {
                task.remote_attempts.insert(remote.node);
                task.span.context().span().add_event(
                    "Delegated",
                    vec![
                        opentelemetry::KeyValue::new("source.node", hex::encode(origin)),
                        opentelemetry::KeyValue::new("node", hex::encode(remote.node)),
                        opentelemetry::KeyValue::new(
                            "host.name",
                            self.hostnames
                                .get(&remote.node)
                                .cloned()
                                .unwrap_or_default(),
                        ),
                    ],
                );
            }
        } else if let Some(task) = self.active.get_mut(&key) {
            task.remote_attempts.remove(&remote.node);
            task.span.context().span().add_event(
                "Delegated attempt finished",
                vec![opentelemetry::KeyValue::new(
                    "node",
                    hex::encode(remote.node),
                )],
            );
        }
    }

    #[cfg(feature = "tracing")]
    pub(super) fn runtime_summary(&self, fields: Vec<opentelemetry::KeyValue>) {
        self.root
            .context()
            .span()
            .add_event("Arca execution totals", fields);
    }

    #[cfg(feature = "tracing")]
    pub(super) fn close(&mut self) {
        for (key, active) in std::mem::take(&mut self.active) {
            self.finish_sample(key, active);
        }
        for (operation, (count, total_ns)) in std::mem::take(&mut self.summary) {
            self.root.context().span().add_event(
                "scheduler work",
                vec![
                    opentelemetry::KeyValue::new("operation", operation.to_string()),
                    opentelemetry::KeyValue::new("count", otlp_int(count)),
                    opentelemetry::KeyValue::new("total_ns", otlp_int(total_ns)),
                ],
            );
        }
        self.requests.clear();
        self.root = Span::none();
    }

    fn finish_sample(&mut self, _key: Key, active: ActiveSpan) {
        #[cfg(feature = "tracing")]
        self.remember_finished(_key, &active);
        #[cfg(feature = "tracing")]
        active.span.record("elapsed_ns", otlp_int(active.elapsed()));
        #[cfg(feature = "tracing")]
        if active.span.is_disabled()
            && !self.root.is_disabled()
            && let Some(operation) = active.row.task.operation
        {
            let (count, total_ns) = self.summary.entry(operation).or_default();
            *count += 1;
            *total_ns = total_ns.saturating_add(active.elapsed());
        }
        active.finish();
    }

    fn set(
        &mut self,
        key: Key,
        mut row: ActiveEvaluation,
        evaluation: Option<EvaluationIdentity>,
        _cause: Option<EvaluationIdentity>,
        _retain: bool,
    ) {
        #[cfg(feature = "tracing")]
        let requested = self.evaluation_requests.remove(&key);
        #[cfg(feature = "tracing")]
        let _cause = _cause.or(requested);
        if let Some(cause) = _cause
            && Key::from(cause) != key
            && !row.parents.contains(&cause)
        {
            row.parents.push(cause);
        }
        #[cfg(feature = "tracing")]
        let native_started = entered_arca(&row);
        #[cfg(feature = "tracing")]
        let keep = !self.root.is_disabled()
            && (key.request.is_some()
                || key.operation == Some(EvaluationOperation::Load)
                || requested.is_some()
                || native_started
                || _retain
                || !row.task.issued_advice.is_empty());
        #[cfg(feature = "tracing")]
        let previous = self
            .active
            .get(&key)
            .filter(|active| keep && active.span.is_disabled())
            .map(|active| (active.owner.clone(), active.graph));
        if let Some(active) = self.active.get_mut(&key) {
            #[cfg(feature = "tracing")]
            if previous.is_none() {
                let hostname = self.hostnames.get(&row.node).map(String::as_str);
                active.update(row, hostname);
                self.link_advice(key);
                return;
            }
            #[cfg(not(feature = "tracing"))]
            {
                active.update(row, None);
                return;
            }
        }
        #[cfg(feature = "tracing")]
        if let Some(evaluation) = evaluation {
            self.requests.entry(evaluation).or_default().insert(key);
        }
        #[cfg(feature = "tracing")]
        let owner = previous
            .as_ref()
            .and_then(|(owner, _)| owner.clone())
            .or_else(|| {
                key.operation
                    .and_then(|operation| {
                        self.evaluation_span(EvaluationIdentity {
                            node: key.node,
                            id: key.task,
                            operation,
                        })
                    })
                    .cloned()
            })
            .or_else(|| _cause.and_then(|cause| self.parent_span(cause).cloned()));
        #[cfg(feature = "tracing")]
        let span = if keep {
            let description = evaluation.map(|evaluation| EvaluationTask {
                id: evaluation.id,
                operation: Some(evaluation.operation),
                name: String::new(),
                ..row.task.clone()
            });
            let task = description.as_ref().unwrap_or(&row.task);
            tracing::dispatcher::with_default(&self.subscriber, || {
                let name = hex::encode(task.id);
                let hostname = self.hostnames.get(&row.node).map(String::as_str);
                let span = tracing::info_span!(
                    target: "fix.scheduler",
                    parent: owner.as_ref().unwrap_or(&self.root),
                    "scheduler_task",
                    otel.name = span_name(task).as_str(),
                    node = %hex::encode(row.node),
                    host.name = hostname,
                    fix.name = name.as_str(),
                    fix.name.short = short_name(&name).as_str(),
                    operation = task.operation.map(|op| op.to_string()).as_deref(),
                    request = key.request,
                    location = (!row.location.is_empty()).then(|| row.location.join("!")).as_deref(),
                    label = (!row.task.name.is_empty()).then_some(row.task.name.as_str()),
                    transfer_from = row.task.transfer.as_ref().map(|(source, _)| source.join("!")).as_deref(),
                    transfer_to = row.task.transfer.as_ref().map(|(_, destination)| destination.join("!")).as_deref(),
                    transfer_peer = row.task.transfer_peer.map(hex::encode).as_deref(),
                    progress.completed = field::Empty,
                    progress.total = field::Empty,
                    memory.requested_bytes = field::Empty,
                    memory.reserved_bytes = field::Empty,
                    memory.used_bytes = field::Empty,
                    elapsed_ns = field::Empty,
                    prepare_ns = field::Empty,
                    queued_ns = field::Empty,
                    running_ns = field::Empty,
                );
                record_progress(&span, row.progress);
                record_memory(&span, row.memory);
                record_advice(&span, &row.task, None);
                if native_started {
                    span.context()
                        .span()
                        .add_event("Arca function started", Vec::new());
                }
                span
            })
        } else {
            Span::none()
        };
        #[cfg(feature = "tracing")]
        let graph = previous.is_some_and(|(_, graph)| graph);
        #[cfg(not(feature = "tracing"))]
        let graph = false;
        #[cfg(not(feature = "tracing"))]
        let _ = evaluation;
        self.active.insert(
            key,
            ActiveSpan {
                #[cfg(feature = "tracing")]
                span,
                #[cfg(feature = "tracing")]
                owner,
                #[cfg(feature = "tracing")]
                native_started,
                #[cfg(feature = "tracing")]
                remote_attempts: BTreeSet::new(),
                row,
                updated: Instant::now(),
                graph,
                #[cfg(feature = "tracing")]
                evaluation,
            },
        );
        #[cfg(feature = "tracing")]
        self.link_advice(key);
    }

    #[cfg(feature = "tracing")]
    fn task_context(&self, task: &ActiveSpan) -> Option<(SpanContext, SpanId)> {
        if task.span.is_disabled() {
            return None;
        }
        let span = task.span.context().span().span_context().clone();
        let parent = task
            .owner
            .as_ref()
            .unwrap_or(&self.root)
            .context()
            .span()
            .span_context()
            .span_id();
        Some((span, parent))
    }

    #[cfg(feature = "tracing")]
    fn remember_finished(&mut self, key: Key, task: &ActiveSpan) {
        if let Some(context) = self.task_context(task) {
            if self.completed.len() >= 65536 {
                self.completed.pop_first();
            }
            self.completed.insert(key, context.clone());
            if let Some(evaluation) = task.evaluation {
                self.completed.insert(Key::from(evaluation), context);
            }
        }
    }

    #[cfg(feature = "tracing")]
    pub(super) fn dependency(&mut self, parent: EvaluationIdentity, child: EvaluationIdentity) {
        self.link_dependency(parent, self.logical_key(Key::from(child)));
    }

    #[cfg(feature = "tracing")]
    fn link_dependency(&mut self, parent: EvaluationIdentity, child: Key) {
        let Some(waiter) = self.parent_span(parent).cloned() else {
            return;
        };
        let target = self
            .active
            .get(&child)
            .and_then(|task| self.task_context(task))
            .or_else(|| self.completed.get(&child).cloned());
        let Some((target, owner)) = target else {
            return;
        };
        if waiter.context().span().span_context().span_id() != owner {
            self.link(&waiter, target, "dependency");
        }
    }

    #[cfg(feature = "tracing")]
    fn link_continuation(&mut self, key: Key, node: [u8; 16], source: Option<[u8; 32]>) {
        let Some(id) = source else { return };
        let source = self.logical_key(Key::from(EvaluationIdentity {
            node,
            id,
            operation: EvaluationOperation::Apply,
        }));
        let Some(task) = self
            .active
            .get(&key)
            .filter(|task| !task.span.is_disabled())
        else {
            return;
        };
        let target = self
            .active
            .get(&source)
            .and_then(|task| self.task_context(task))
            .or_else(|| self.completed.get(&source).cloned());
        if let Some((target, _)) = target {
            let span = task.span.clone();
            self.link(&span, target, "continuation");
        }
    }

    #[cfg(feature = "tracing")]
    fn link(&mut self, from: &Span, to: SpanContext, relationship: &'static str) {
        let context = from.context();
        let span = context.span();
        let id = span.span_context().span_id();
        if id != to.span_id()
            && self
                .links
                .insert((id.to_bytes(), to.span_id().to_bytes(), relationship))
        {
            span.add_link(
                to,
                vec![opentelemetry::KeyValue::new("relationship", relationship)],
            );
        }
    }

    #[cfg(feature = "tracing")]
    fn link_advice(&mut self, key: Key) {
        let Some(task) = self
            .active
            .get(&key)
            .filter(|task| !task.span.is_disabled())
        else {
            return;
        };
        let span = task.span.clone();
        let target = task
            .evaluation
            .map_or(task.row.task.id, |evaluation| evaluation.id);
        let mut sources: Vec<_> = self
            .advice_sources
            .get(&target)
            .into_iter()
            .flat_map(|sources| sources.values().cloned())
            .collect();
        for advice in task.row.task.advice.values() {
            let source = self.logical_key(Key::from(EvaluationIdentity {
                node: key.node,
                id: advice.source,
                operation: EvaluationOperation::Apply,
            }));
            if let Some((context, _)) = self
                .active
                .get(&source)
                .and_then(|task| self.task_context(task))
                .or_else(|| self.completed.get(&source).cloned())
            {
                sources.push(context);
            }
        }
        for source in sources {
            self.link(&span, source, "advisor");
        }
    }

    #[cfg(feature = "tracing")]
    fn issued_advice(&mut self, key: Key, advice: &common::protocol::control::AdviceEvent) {
        use std::time::{Duration, UNIX_EPOCH};
        let Some(task) = self
            .active
            .get(&key)
            .filter(|task| !task.span.is_disabled())
        else {
            return;
        };
        let context = task.span.context();
        context.span().add_event_with_timestamp(
            "Advice",
            UNIX_EPOCH + Duration::from_nanos(advice.timestamp_ns),
            vec![
                opentelemetry::KeyValue::new("advice.key", advice_text(&advice.key)),
                opentelemetry::KeyValue::new("advice.value", advice_text(&advice.payload)),
                opentelemetry::KeyValue::new("advice.target", hex::encode(advice.target)),
            ],
        );
        if self.advice_sources.len() >= 65536 && !self.advice_sources.contains_key(&advice.target) {
            self.advice_sources.pop_first();
        }
        let sources = self.advice_sources.entry(advice.target).or_default();
        if sources.len() < 32 || sources.contains_key(&advice.key) {
            sources.insert(advice.key.clone(), context.span().span_context().clone());
        }
        let first = Key {
            node: key.node,
            task: advice.target,
            operation: None,
            request: None,
        };
        let mut targets: BTreeSet<_> = self
            .active
            .range(first..)
            .take_while(|(key, _)| key.node == first.node && key.task == first.task)
            .map(|(&key, _)| key)
            .collect();
        let subject = EvaluationIdentity {
            node: key.node,
            id: advice.target,
            operation: EvaluationOperation::Evaluate,
        };
        targets.extend(
            self.requests
                .range(subject..)
                .take_while(|(identity, _)| {
                    identity.node == subject.node && identity.id == subject.id
                })
                .flat_map(|(_, requests)| requests.iter().copied()),
        );
        for target in targets {
            self.link_advice(target);
        }
    }

    #[cfg(feature = "tracing")]
    fn link_parents(&mut self, child: Option<Key>) {
        let begin = child.map_or(std::ops::Bound::Unbounded, std::ops::Bound::Included);
        let dependencies: Vec<_> = self
            .active
            .range((begin, begin))
            .filter(|(_, active)| !active.span.is_disabled())
            .flat_map(|(&key, active)| active.row.parents.iter().map(move |&parent| (parent, key)))
            .collect();
        for (parent, key) in dependencies {
            self.link_dependency(parent, key);
        }
    }

    #[cfg(feature = "tracing")]
    fn parent_span(&self, parent: EvaluationIdentity) -> Option<&Span> {
        let key = self.logical_key(Key::from(parent));
        if let Some(active) = self.active.get(&key)
            && !active.span.is_disabled()
        {
            return Some(&active.span);
        }
        let mut candidates = self.active.range(key..).take_while(|(candidate, _)| {
            candidate.node == key.node
                && candidate.task == key.task
                && candidate.operation == key.operation
        });
        candidates
            .next()
            .filter(|_| candidates.next().is_none())
            .and_then(|(_, active)| {
                if active.span.is_disabled() {
                    active.owner.as_ref()
                } else {
                    Some(&active.span)
                }
            })
            .or_else(|| self.evaluation_span(parent))
    }

    #[cfg(feature = "tracing")]
    fn evaluation_span(&self, evaluation: EvaluationIdentity) -> Option<&Span> {
        let requests = self.requests.get(&evaluation)?;
        if requests.len() == 1 {
            return self
                .active
                .get(requests.first()?)
                .map(|active| &active.span)
                .filter(|span| !span.is_disabled());
        }
        None
    }

    pub(super) fn replace(&mut self, sample_ns: u64, mut rows: Vec<ActiveEvaluation>) {
        self.sample_ns = sample_ns;
        self.activity.retain(|_, updated| *updated > sample_ns);
        rows.retain_mut(|row| {
            let key = Key::task(row);
            if !self.activity.contains_key(&key) {
                return true;
            }
            let Some(update) = self.active.get(&key).map(|active| &active.row) else {
                return false;
            };
            row.state = update.state;
            row.memory = update.memory;
            row.progress = update.progress;
            row.task.title.clone_from(&update.task.title);
            row.anonymous &= update.anonymous;
            true
        });
        let present: BTreeSet<_> = rows.iter().map(Key::task).collect();
        self.active.retain(|key, active| {
            let keep =
                key.request.is_some() || present.contains(key) || self.activity.contains_key(key);
            if !keep {
                active.finish();
            }
            keep
        });
        for row in rows {
            self.set(Key::task(&row), row, None, None, false);
        }
        #[cfg(feature = "tracing")]
        self.link_parents(None);
    }

    pub(super) fn activity(
        &mut self,
        identity: EvaluationIdentity,
        sample_ns: u64,
        row: Option<ActiveEvaluation>,
        cause: Option<EvaluationIdentity>,
        graph: bool,
        capacity: usize,
    ) {
        if self.sample_ns >= sample_ns {
            return;
        }
        let physical = Key::from(identity);
        let key = self.logical_key(physical);
        if self
            .activity
            .get(&physical)
            .is_some_and(|updated| *updated >= sample_ns)
        {
            return;
        }
        if !self.activity.contains_key(&physical)
            && self.activity.len() >= capacity
            && let Some(oldest) = self
                .activity
                .iter()
                .min_by_key(|(_, updated)| *updated)
                .map(|(key, _)| *key)
        {
            self.activity.remove(&oldest);
        }
        if let Some(mut row) = row {
            if let Some(active) = self.active.get(&key) {
                #[cfg(feature = "tracing")]
                if (physical == key && !active.remote_attempts.is_empty())
                    || (physical != key
                        && physical.node != key.node
                        && !active.remote_attempts.contains(&physical.node))
                {
                    row.node = active.row.node;
                }
                if row.parents.is_empty() {
                    row.parents.clone_from(&active.row.parents);
                }
                if row.task.callable.is_none() {
                    row.task.callable.clone_from(&active.row.task.callable);
                }
            }
            #[cfg(feature = "tracing")]
            let resumed_from = row.task.resumed_from;
            self.set(key, row, None, cause, false);
            self.active.get_mut(&key).unwrap().graph |= graph && key == physical;
            #[cfg(feature = "tracing")]
            {
                self.link_continuation(key, physical.node, resumed_from);
                self.link_parents(Some(key));
            }
        } else if key == physical
            && (graph || self.active.get(&key).is_none_or(|active| !active.graph))
            && let Some(active) = self.active.remove(&key)
        {
            self.finish_sample(key, active);
        }
        self.activity.insert(physical, sample_ns);
    }

    pub(super) fn clear_sampled(&mut self) {
        self.activity.clear();
        self.active.retain(|key, _| key.request.is_some());
    }

    pub(super) fn step(
        &mut self,
        local: [u8; 16],
        step: &EvaluationStep,
        request: bool,
    ) -> Option<(Span, bool)> {
        if matches!(step.phase, EvaluationPhase::Log(_)) || step.task.operation.is_none() {
            return None;
        }
        let node = step.node.unwrap_or(local);
        let physical = Key {
            node,
            task: step.task.id,
            operation: step.task.operation,
            request: request.then_some(step.sequence),
        };
        let evaluation = match step.phase {
            EvaluationPhase::ScheduleStarted {
                root: Some((id, operation)),
                ..
            } => Some(EvaluationIdentity {
                node,
                id,
                operation,
            }),
            _ => None,
        };
        #[cfg(feature = "tracing")]
        if request
            && !self.root.is_disabled()
            && let Some(root) = evaluation
            && let Some(existing) = self
                .requests
                .get(&root)
                .and_then(|requests| requests.first())
        {
            self.placements.insert(physical, *existing);
        }
        let key = self.logical_key(physical);
        if key != physical && !self.active.contains_key(&key) {
            return None;
        }
        let finished = if let EvaluationPhase::Finished { elapsed_ns, .. } = step.phase {
            Some(elapsed_ns)
        } else {
            None
        };
        let mut row = self.active.get(&key).map_or_else(
            || ActiveEvaluation {
                node,
                location: step.location.clone(),
                task: step.task.clone(),
                elapsed_ns: finished.unwrap_or_default(),
                state: EvaluationState::Running,
                parents: Vec::new(),
                progress: None,
                anonymous: false,
                memory: None,
            },
            |active| ActiveEvaluation {
                elapsed_ns: active.elapsed(),
                ..active.row.clone()
            },
        );
        row.task = step.task.clone();
        if !step.parents.is_empty() {
            row.parents.extend(step.parents.iter().copied());
            row.parents.sort_unstable();
            row.parents.dedup();
        }
        row.anonymous = row.task.operation != Some(EvaluationOperation::Schedule)
            && row.task.name.is_empty()
            && row.task.title.is_empty()
            && row
                .task
                .callable
                .as_ref()
                .is_none_or(|(_, label)| label.is_empty());
        match step.phase {
            EvaluationPhase::Progress { completed, total } => {
                row.progress = Some((completed, total))
            }
            EvaluationPhase::Memory(memory) => {
                row.memory = Some(memory);
                row.state = match memory {
                    EvaluationMemory::Pending { .. } => EvaluationState::Pending,
                    EvaluationMemory::Admitted { .. } => EvaluationState::Running,
                };
            }
            _ => {}
        }
        #[cfg(feature = "tracing")]
        if matches!(
            step.phase,
            EvaluationPhase::ScheduleStarted {
                command: Some(_),
                ..
            }
        ) {
            let name = hex::encode(step.task.id);
            self.root.set_attribute("fix.name.short", short_name(&name));
            self.root.set_attribute("fix.name", name);
        }
        let failed = matches!(
            step.phase,
            EvaluationPhase::Finished {
                outcome: common::protocol::control::EvaluationOutcome::Failed,
                ..
            }
        );
        self.set(
            key,
            row,
            evaluation.filter(|_| key == physical),
            step.cause,
            failed,
        );
        #[cfg(feature = "tracing")]
        self.link_continuation(key, node, step.task.resumed_from);
        #[cfg(feature = "tracing")]
        for advice in &step.task.issued_advice {
            self.issued_advice(key, advice);
        }
        #[cfg(feature = "tracing")]
        if let EvaluationPhase::ScheduleTiming {
            prepare_ns,
            queued_ns,
            running_ns,
        } = step.phase
        {
            let span = &self.active[&key].span;
            span.record("prepare_ns", otlp_int(prepare_ns));
            span.record("queued_ns", otlp_int(queued_ns));
            if let Some(running_ns) = running_ns {
                span.record("running_ns", otlp_int(running_ns));
            }
        }
        #[cfg(feature = "tracing")]
        if !step.parents.is_empty() {
            self.link_parents(Some(key));
        }
        let active = if let Some(_elapsed_ns) = finished
            && key == physical
            && !self.active[&key].graph
        {
            let active = self.active.remove(&key);
            #[cfg(feature = "tracing")]
            if let Some(active) = &active {
                self.remember_finished(key, active);
                active.span.record("elapsed_ns", otlp_int(_elapsed_ns));
                if let Some(evaluation) = active.evaluation
                    && let Some(requests) = self.requests.get_mut(&evaluation)
                {
                    requests.remove(&key);
                    if requests.is_empty() {
                        self.requests.remove(&evaluation);
                    }
                }
            }
            active
        } else {
            #[cfg(feature = "tracing")]
            return Some((self.active[&key].span.clone(), false));
            #[cfg(not(feature = "tracing"))]
            return None;
        };
        #[cfg(feature = "tracing")]
        return active.and_then(|active| {
            if active.span.is_disabled() {
                self.finish_sample(key, active);
                None
            } else {
                Some((active.span, true))
            }
        });
        #[cfg(not(feature = "tracing"))]
        {
            drop(active);
            None
        }
    }

    pub(super) fn tasks(&self) -> impl Iterator<Item = ActiveEvaluation> + '_ {
        let mut schedulers = BTreeSet::new();
        self.active.values().filter_map(move |active| {
            if active.row.task.operation == Some(EvaluationOperation::Schedule)
                && !schedulers.insert((active.row.node, active.row.task.id))
            {
                return None;
            }
            Some(ActiveEvaluation {
                elapsed_ns: active.elapsed(),
                ..active.row.clone()
            })
        })
    }

    pub(super) fn pending_requests(&self) -> u64 {
        self.active
            .iter()
            .filter(|(key, active)| {
                key.request.is_some() && active.row.state == EvaluationState::Pending
            })
            .count() as u64
    }
}
