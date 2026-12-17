extern crate alloc;
use crate::{
    Blob, Handle, Ref, Storage, Tree,
    runtime::arca::FixOnArca,
    user_scheduler_driver::{self, Outcome, RepositoryServices},
};
use alloc::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    string::String,
    sync::Arc,
    vec::Vec,
};
use common::protocol::control::{
    ActiveEvaluation, EvaluationIdentity, EvaluationOperation, EvaluationOutcome, EvaluationPhase,
    EvaluationState, EvaluationStep, EvaluationTask,
};
use core::{
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};
use kernel::kthread::{KCondvar, KMutex};

type Result = core::result::Result<Outcome, String>;

pub(crate) struct Scheduling {
    scheduler: [u8; 32],
    sequence: u64,
    started: Duration,
}

type Root = ([u8; 32], EvaluationOperation);

struct Activity {
    started: Duration,
    requests: BTreeMap<u64, Option<Root>>,
}

static SCHEDULING: KMutex<BTreeMap<[u8; 32], Activity>> = KMutex::new(BTreeMap::new());

impl Scheduling {
    fn start(
        storage: &dyn Storage,
        fields: &[Handle],
        command: Option<(common::protocol::session::Id, u64)>,
    ) -> Option<Self> {
        let [_, scheduler, mode, input] = fields else {
            return None;
        };
        let mode = Blob::try_from(*mode)
            .ok()
            .and_then(|mode| storage.get_blob(mode).ok());
        let input = if mode.as_deref() == Some(b"eval-in") {
            let request = storage.get_tree(Tree::try_from(*input).ok()?).ok()?;
            let [_, input] = request.as_ref() else {
                return None;
            };
            *input
        } else {
            *input
        };
        let operation = match mode.as_deref() {
            Some(b"serve") => return None,
            Some(b"eval" | b"eval-in") => Some(EvaluationOperation::Evaluate),
            Some(b"think") => Some(EvaluationOperation::Think),
            Some(b"force") => Some(EvaluationOperation::Force),
            Some(b"apply") => Some(EvaluationOperation::Apply),
            Some(b"select") => Some(EvaluationOperation::Select),
            _ => None,
        };
        Some(Self::start_request(
            *scheduler.as_bytes(),
            operation.map(|operation| (*input.as_bytes(), operation)),
            command,
        ))
    }

    pub(crate) fn start_scope(scheduler: [u8; 32], root: Option<Root>) -> Self {
        Self::start_request(scheduler, root, None)
    }

    fn start_request(
        scheduler: [u8; 32],
        root: Option<Root>,
        command: Option<(common::protocol::session::Id, u64)>,
    ) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let activity = Self {
            scheduler,
            sequence: NEXT.fetch_add(1, Ordering::Relaxed),
            started: kernel::tsc::read(),
        };
        SCHEDULING
            .lock()
            .entry(scheduler)
            .or_insert_with(|| Activity {
                started: activity.started,
                requests: BTreeMap::new(),
            })
            .requests
            .insert(activity.sequence, root);
        activity.event(EvaluationPhase::ScheduleStarted { root, command });
        activity
    }

    pub(crate) fn id(&self) -> u64 {
        self.sequence
    }

    fn task(id: [u8; 32]) -> EvaluationTask {
        EvaluationTask {
            id,
            name: "scheduler".into(),
            operation: Some(EvaluationOperation::Schedule),
            ..EvaluationTask::default()
        }
    }

    pub(crate) fn report(node: [u8; 16], now: Duration, tasks: &mut Vec<ActiveEvaluation>) {
        for (&id, activity) in SCHEDULING.lock().iter() {
            let parent = EvaluationIdentity {
                node,
                id,
                operation: EvaluationOperation::Schedule,
            };
            let roots: BTreeSet<_> = activity.requests.values().flatten().copied().collect();
            for row in tasks.iter_mut() {
                if let Some(operation) = row.task.operation
                    && roots.contains(&(row.task.id, operation))
                {
                    row.parents.push(parent);
                }
            }
            tasks.push(ActiveEvaluation {
                node,
                location: Vec::new(),
                task: Self::task(id),
                elapsed_ns: now.saturating_sub(activity.started).as_nanos() as u64,
                state: EvaluationState::Running,
                parents: Vec::new(),
                progress: None,
                anonymous: false,
                memory: None,
            });
        }
    }

    fn event(&self, phase: EvaluationPhase) {
        kernel::host::os::evaluation_step(EvaluationStep {
            cause: None,
            node: None,
            sequence: self.sequence,
            parents: Vec::new(),
            location: Vec::new(),
            task: Self::task(self.scheduler),
            phase,
        });
    }
}

impl Drop for Scheduling {
    fn drop(&mut self) {
        {
            let mut activities = SCHEDULING.lock();
            if let Some(activity) = activities.get_mut(&self.scheduler) {
                activity.requests.remove(&self.sequence);
                if activity.requests.is_empty() {
                    activities.remove(&self.scheduler);
                }
            }
        }
        self.event(EvaluationPhase::Finished {
            elapsed_ns: kernel::tsc::read().saturating_sub(self.started).as_nanos() as u64,
            outcome: EvaluationOutcome::Stopped,
            bytes: None,
        });
    }
}

struct Reply {
    value: KMutex<Option<Result>>,
    ready: KCondvar,
    accepted_ns: AtomicU64,
}
impl Reply {
    fn finish(&self, result: Result) {
        *self.value.lock() = Some(result);
        self.ready.notify_all();
    }
    fn wait(&self) -> Result {
        let mut result = self.value.lock();
        while result.is_none() {
            result = self.ready.wait(result);
        }
        result.take().unwrap()
    }
}
pub struct ExecuteOptions {
    pub profile: bool,
    pub stdio: Option<u64>,
    pub command: Option<(common::protocol::session::Id, u64)>,
}
pub(crate) struct Request {
    pub id: usize,
    pub combination: Tree,
    pub stdio: Option<u64>,
    trace_timing: bool,
}
struct State {
    started: bool,
    stopped: Option<Result>,
    next: usize,
    pending: VecDeque<Request>,
    replies: BTreeMap<usize, Arc<Reply>>,
    todos: BTreeMap<usize, Vec<(Ref, Blob)>>,
}
pub struct Scheduler {
    pub scheduler: String,
    state: KMutex<State>,
    ready: KCondvar,
}
impl Scheduler {
    pub fn new(scheduler: String) -> Arc<Self> {
        Arc::new(Self {
            scheduler,
            state: KMutex::new(State {
                started: false,
                stopped: None,
                next: 0,
                pending: VecDeque::new(),
                replies: BTreeMap::new(),
                todos: BTreeMap::new(),
            }),
            ready: KCondvar::new(),
        })
    }
    pub fn execute(
        self: &Arc<Self>,
        runtime: Arc<FixOnArca<Arc<crate::storage::repository::RepositoryStorage>>>,
        combination: Tree,
        workers: usize,
        mut services: RepositoryServices,
        options: ExecuteOptions,
    ) -> Result {
        let ExecuteOptions {
            profile,
            stdio,
            command,
        } = options;
        let storage = &*services.storage;
        let mut fields = storage
            .get_tree(combination)
            .map_err(|error| alloc::format!("{error:?}"))?
            .into_vec();
        let callable = *fields
            .get(1)
            .ok_or("privileged combination needs a callable")?;
        let activity = Scheduling::start(storage, &fields, command);
        let resolve = |name: &str| {
            let bytes = storage
                .resolve_name(name)
                .map_err(|error| alloc::format!("{error}"))?;
            storage.identify(&bytes).map_err(|error| {
                alloc::format!("could not resolve session program {name}: {error:?}")
            })
        };
        let scheduler = match resolve(&self.scheduler).ok() {
            Some(scheduler)
                if storage
                    .equals(callable, scheduler)
                    .map_err(|error| alloc::format!("{error:?}"))? =>
            {
                scheduler
            }
            _ => {
                return user_scheduler_driver::start_profiled(
                    runtime,
                    combination,
                    workers,
                    services,
                    profile,
                )
                .map(|report| report.result);
            }
        };
        if fields.len() != 4 {
            return Err("scheduler combination must have four fields".into());
        }
        fields[1] = scheduler;
        let combination = storage.add_tree(&fields);
        let reply = Arc::new(Reply {
            value: KMutex::new(None),
            ready: KCondvar::new(),
            accepted_ns: AtomicU64::new(0),
        });
        let trace_timing = activity.is_some() && kernel::host::trace_enabled();
        let (start, enqueued) = {
            let mut state = self.state.lock();
            if state.stopped.is_some() {
                return Err("session scheduler has terminated".into());
            }
            let id = state.next;
            state.next = id.checked_add(1).ok_or("session request IDs exhausted")?;
            state.replies.insert(id, reply.clone());
            let enqueued = trace_timing.then(kernel::tsc::read);
            state.pending.push_back(Request {
                id,
                combination,
                stdio,
                trace_timing,
            });
            state.todos.insert(id, core::mem::take(&mut services.todos));
            let start = !state.started;
            state.started = true;
            (start, enqueued)
        };
        self.ready.notify_all();
        if start {
            let combination = storage.add_tree(&[
                fields[0],
                scheduler,
                storage.add_blob(b"serve").into(),
                storage.add_tree(&[]).into(),
            ]);
            let session = self.clone();
            kernel::kthread::spawn(move || {
                let result = user_scheduler_driver::start_session(
                    runtime,
                    combination,
                    workers,
                    services,
                    profile,
                    session.clone(),
                )
                .map(|report| report.result);
                let replies = {
                    let mut state = session.state.lock();
                    state.stopped = Some(result.clone());
                    core::mem::take(&mut state.replies)
                };
                session.ready.notify_all();
                for reply in replies.into_values() {
                    reply.finish(result.clone());
                }
            });
        }
        let result = { reply.wait() };
        if let Some((activity, enqueued)) = activity.as_ref().zip(enqueued) {
            let finished = kernel::tsc::read();
            let accepted_ns = reply.accepted_ns.load(Ordering::Relaxed);
            let accepted = (accepted_ns != 0).then(|| Duration::from_nanos(accepted_ns));
            activity.event(EvaluationPhase::ScheduleTiming {
                prepare_ns: enqueued.saturating_sub(activity.started).as_nanos() as u64,
                queued_ns: accepted
                    .unwrap_or(finished)
                    .saturating_sub(enqueued)
                    .as_nanos() as u64,
                running_ns: accepted
                    .map(|started| finished.saturating_sub(started).as_nanos() as u64),
            });
        }
        result
    }
    pub(crate) fn next(&self) -> Option<Request> {
        let mut state = self.state.lock();
        loop {
            if let Some(request) = state.pending.pop_front() {
                if request.trace_timing
                    && let Some(reply) = state.replies.get(&request.id)
                {
                    reply
                        .accepted_ns
                        .store(kernel::tsc::read().as_nanos() as u64, Ordering::Relaxed);
                }
                return Some(request);
            }
            if state.stopped.is_some() {
                return None;
            }
            state = self.ready.wait(state);
        }
    }
    pub(crate) fn reply(&self, id: usize, result: Result) {
        let reply = {
            let mut state = self.state.lock();
            state.todos.remove(&id);
            state.replies.remove(&id)
        };
        if let Some(reply) = reply {
            reply.finish(result);
        }
    }
    pub(crate) fn todo(&self, reference: Ref) -> Vec<Handle> {
        self.state
            .lock()
            .todos
            .values()
            .flatten()
            .filter(|(key, _)| key.as_handle().same_encoding(reference.as_handle()))
            .map(|(_, value)| Handle::from(*value))
            .collect()
    }
}
