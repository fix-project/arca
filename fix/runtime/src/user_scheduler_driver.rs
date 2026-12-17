extern crate alloc;

use crate::runtime::arca::{
    Advice, Collector, CouponRequest, EffectAction, FixOnArca, OwnedExecution, OwnedValue,
    SavedClaims,
};
use crate::storage::memory::MemoryStorage;
use crate::user_maps::Maps;
use crate::user_queues::{Error, WorkQueues};
use crate::{
    Blob, EncodeView, ExecutionError, Handle, HandleView, Object, ObjectView, Ref, Runtime,
    Storage, Thunk, ThunkView, Tree, TreeRef,
};
use alloc::collections::{BTreeMap, BTreeSet, VecDeque};
use alloc::string::ToString;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use core::time::Duration;
use kernel::{
    kthread::{self, KCondvar},
    prelude::{Arc, Box, KMutex, Vec},
};

use common::protocol::control::{
    ActiveEvaluation, EvaluationIdentity, EvaluationMemory, EvaluationOperation, EvaluationOutcome,
    EvaluationPhase, EvaluationSnapshot, EvaluationState, EvaluationStep, EvaluationTask,
    MachineProgress, RemoteAvailability, RuntimeStats,
};

const MAX_QUEUE_CAPACITY: usize = 65536;
const STREAM_READ_CHUNK: usize = 65536;

pub trait Services: Send + Sync {
    fn put(&self, value: Handle) -> Result<Handle, alloc::string::String>;
    fn get_todo(&self, reference: Ref) -> Result<Option<Handle>, &'static str>;
    fn set_todo(&self, reference: Ref, value: Handle) -> Result<(), &'static str>;
    fn remotes(&self) -> &[fixremote::Remote] {
        &[]
    }
    fn observe_loads(&self, _: Option<Arc<crate::storage::repository::LoadObserver>>) {}
    fn labels(
        &self,
    ) -> Result<Vec<(alloc::string::String, [u8; 32])>, fixrepository::RepositoryError> {
        Err(fixrepository::RepositoryError::InvalidRepository)
    }
    fn export_object(
        &self,
        _: [u8; 32],
        _: bool,
        _: bool,
        _: &[[u8; 32]],
    ) -> Result<Vec<u8>, fixremote::Error> {
        Err(fixremote::Error::Invalid)
    }
    fn read_backing(&self, _: [u8; 32], _: u64, _: usize) -> Result<Vec<u8>, fixremote::Error> {
        Err(fixremote::Error::Invalid)
    }
    fn update_label(
        &self,
        _: &str,
        _: Option<[u8; 32]>,
        _: [u8; 32],
    ) -> Result<(), fixrepository::RepositoryError> {
        Err(fixrepository::RepositoryError::InvalidRepository)
    }
    fn information(
        &self,
        parallelism: u32,
        memory: u64,
    ) -> Result<fixremote::protocol::Information, alloc::string::String> {
        Ok(fixremote::protocol::Information {
            parallelism,
            memory_bytes: Some(memory),
            ..Default::default()
        })
    }
    fn file_information(
        &self,
        _: &str,
    ) -> Result<fixremote::protocol::Information, alloc::string::String> {
        Err("file remote inventory is unsupported".into())
    }
    fn trusted_keys(&self) -> Result<Vec<alloc::string::String>, fixremote::Error> {
        Err(fixremote::Error::Invalid)
    }
    fn certify(
        &self,
        _: [u8; 32],
        _: &[alloc::string::String],
    ) -> Result<
        (
            fixremote::protocol::CertificateRef,
            fixremote::protocol::Record,
        ),
        fixremote::Error,
    > {
        Err(fixremote::Error::Invalid)
    }
    fn missing(&self, _: &[fixremote::protocol::Offer]) -> Result<Vec<[u8; 32]>, fixremote::Error> {
        Err(fixremote::Error::Invalid)
    }
    fn import(&self, _: &[u8]) -> Result<Vec<Handle>, fixremote::Error> {
        Err(fixremote::Error::Invalid)
    }
}

pub struct PersistenceOnly<F>(pub F);
impl<F: Fn(Handle) -> Result<Handle, &'static str> + Send + Sync> Services for PersistenceOnly<F> {
    fn put(&self, value: Handle) -> Result<Handle, alloc::string::String> {
        (self.0)(value).map_err(Into::into)
    }
    fn get_todo(&self, _: Ref) -> Result<Option<Handle>, &'static str> {
        Err("todo metadata is unsupported")
    }
    fn set_todo(&self, _: Ref, _: Handle) -> Result<(), &'static str> {
        Err("todo metadata is unsupported")
    }
}

pub struct RepositoryServices {
    pub storage: Arc<crate::storage::repository::RepositoryStorage>,
    pub todos: Vec<(Ref, Blob)>,
    pub remotes: Arc<fixremote::Config>,
}

impl fixremote::ProposalStorage for RepositoryServices {
    fn coupon_offers(&self, input: Handle) -> Vec<fixremote::protocol::CouponOffer> {
        let memory: &crate::storage::memory::MemoryStorage = self.storage.as_ref();
        if !input.is_canonical() {
            return Vec::new();
        }
        [1u64, 2]
            .into_iter()
            .filter(|operation| *operation != 2 || input.is_tree_data())
            .flat_map(|operation| {
                let kind = Blob::literal(&operation.to_le_bytes()).unwrap().into();
                memory
                    .claims([kind, input])
                    .into_iter()
                    .filter_map(move |coupon| coupon_offer(&*self.storage, coupon, operation))
            })
            .collect()
    }

    fn has_ref_backing(&self, reference: Ref) -> Result<bool, fixrepository::RepositoryError> {
        Ok(match reference.object_descriptor().view() {
            ObjectView::Blob(blob) => self.storage.has_blob(*blob),
            ObjectView::Tree(tree) => self.storage.has_tree(*tree),
        })
    }

    fn read_tree(&self, tree: Tree) -> Result<Box<[Handle]>, fixrepository::RepositoryError> {
        self.storage
            .get_tree(tree)
            .map_err(fixrepository::RepositoryError::Storage)
    }

    fn get_todo(&self, reference: Ref) -> Result<Option<Handle>, fixrepository::RepositoryError> {
        self.storage.get_todo(reference)
    }
}

fn coupon_offer(
    storage: &dyn Storage,
    coupon: Tree,
    operation: u64,
) -> Option<fixremote::protocol::CouponOffer> {
    let fields = storage.get_tree(coupon).ok()?;
    let [author, reference] = *fields else {
        return None;
    };
    if !crate::arca::trust::is_kernel_author(author) {
        return None;
    }
    let reference = fixhandle::TreeRef::try_from(reference).ok()?;
    let claim = storage.get_tree(reference.object_descriptor()).ok()?;
    let [_, input, result] = *claim else {
        return None;
    };
    let name = |value: Handle| -> Option<[u8; 32]> {
        if value.is_canonical() {
            Some(*value.as_bytes())
        } else {
            storage
                .canonicalize(value)
                .ok()
                .map(|value| *Handle::from(value).as_bytes())
        }
    };
    Some(fixremote::protocol::CouponOffer {
        operation,
        author: name(author)?,
        input: name(input)?,
        result: name(result)?,
    })
}

impl Services for RepositoryServices {
    fn file_information(
        &self,
        address: &str,
    ) -> Result<fixremote::protocol::Information, alloc::string::String> {
        let path = address
            .strip_prefix("file://")
            .ok_or("expected a file remote")?;
        let repository =
            fixrepository::Repository::open(path).map_err(|error| error.to_string())?;
        fixremote::information(&repository, 0, None).map_err(|error| error.to_string())
    }
    fn export_object(
        &self,
        name: [u8; 32],
        backing: bool,
        full: bool,
        known: &[[u8; 32]],
    ) -> Result<Vec<u8>, fixremote::Error> {
        let repository = self.storage.repository();
        let handle = Handle::parse_ref(&name).map_err(|_| fixremote::Error::Invalid)?;
        if !handle.is_canonical() {
            return Err(fixremote::Error::Invalid);
        }
        let root = if matches!(handle.view(), fixhandle::HandleBytesView::Object(_)) {
            self.storage
                .identify(&name)
                .map_err(fixrepository::RepositoryError::Storage)?
        } else {
            repository.lookup(&name)?
        };
        let proposal = fixremote::propose_loaded(repository, self, root, backing, full, known)?;
        postcard::to_allocvec(&proposal).map_err(|_| fixremote::Error::Invalid)
    }
    fn read_backing(
        &self,
        name: [u8; 32],
        offset: u64,
        length: usize,
    ) -> Result<Vec<u8>, fixremote::Error> {
        let (object, offset) = (
            Object::try_from(
                self.storage
                    .identify(&name)
                    .map_err(fixrepository::RepositoryError::Storage)?,
            )
            .map_err(|_| fixremote::Error::Invalid)?,
            usize::try_from(offset).map_err(|_| fixremote::Error::Invalid)?,
        );
        let bytes = match object.view() {
            ObjectView::Blob(blob) => self.storage.get_blob_backing(*blob),
            ObjectView::Tree(tree) => self.storage.get_tree_backing(*tree),
        }
        .map_err(fixrepository::RepositoryError::Storage)?;
        if offset
            .checked_add(length)
            .is_none_or(|end| end > bytes.len())
        {
            return Err(fixremote::Error::Invalid);
        }
        let mut output = alloc::vec![0; length];
        bytes.read(offset, &mut output);
        Ok(output)
    }
    fn update_label(
        &self,
        label: &str,
        expected: Option<[u8; 32]>,
        value: [u8; 32],
    ) -> Result<(), fixrepository::RepositoryError> {
        let repository = self.storage.repository();
        let value = repository.lookup(&value)?;
        repository.compare_and_write_label(label, expected, value)
    }
    fn observe_loads(&self, observer: Option<Arc<crate::storage::repository::LoadObserver>>) {
        self.storage.observe_loads(observer);
    }
    fn labels(
        &self,
    ) -> Result<Vec<(alloc::string::String, [u8; 32])>, fixrepository::RepositoryError> {
        let repository = self.storage.repository();
        repository
            .labels()?
            .into_iter()
            .map(|label| {
                let name = repository.label_name(&label)?;
                Ok((label, name))
            })
            .collect()
    }
    fn remotes(&self) -> &[fixremote::Remote] {
        &self.remotes.remotes
    }
    fn information(
        &self,
        parallelism: u32,
        memory: u64,
    ) -> Result<fixremote::protocol::Information, alloc::string::String> {
        fixremote::information(self.storage.repository(), parallelism, Some(memory))
            .map_err(|error| error.to_string())
    }
    fn trusted_keys(&self) -> Result<Vec<alloc::string::String>, fixremote::Error> {
        fixremote::trusted_keys(&self.remotes)
    }
    fn certify(
        &self,
        name: [u8; 32],
        keys: &[alloc::string::String],
    ) -> Result<
        (
            fixremote::protocol::CertificateRef,
            fixremote::protocol::Record,
        ),
        fixremote::Error,
    > {
        fixremote::certify(
            self.storage.repository(),
            name,
            keys,
            &self.remotes.policy.identities,
            |identity, namespace, message| {
                kernel::host::os::ssh_sign(identity, namespace, message)
                    .map_err(fixcertificates::Error::Signing)
            },
        )
    }
    fn missing(
        &self,
        offers: &[fixremote::protocol::Offer],
    ) -> Result<Vec<[u8; 32]>, fixremote::Error> {
        let mut missing = Vec::new();
        for name in fixremote::missing(self.storage.repository(), offers)? {
            if !self.storage.persist_available(&name)? {
                missing.push(name);
            }
        }
        Ok(missing)
    }
    fn import(&self, bytes: &[u8]) -> Result<Vec<Handle>, fixremote::Error> {
        fixremote::import_observed(
            self.storage.repository(),
            bytes,
            &self.remotes,
            |name, todo| {
                if todo.is_some() {
                    self.storage.invalidate_todo(&name);
                }
                AsRef::<crate::storage::memory::MemoryStorage>::as_ref(&self.storage)
                    .register_names([name]);
            },
        )
    }
    fn put(&self, value: Handle) -> Result<Handle, alloc::string::String> {
        self.storage.save(value).map_err(|error| match error {
            fixrepository::RepositoryError::Certificate(error) => {
                alloc::format!("could not persist scheduler value: {error}")
            }
            error => alloc::format!("could not persist scheduler value: {error}"),
        })
    }
    fn get_todo(&self, reference: Ref) -> Result<Option<Handle>, &'static str> {
        let stored = self
            .storage
            .get_todo(reference)
            .map_err(|_| "could not read todo metadata")?;
        let extra: Vec<_> = self
            .todos
            .iter()
            .filter(|(key, _)| key.as_handle().same_encoding(reference.as_handle()))
            .map(|(_, uri)| Handle::from(*uri))
            .collect();
        if extra.is_empty() {
            return Ok(stored);
        }
        let mut entries = extra;
        if let Some(stored) = stored {
            let tree = Tree::try_from(stored).map_err(|_| "invalid todo metadata")?;
            for uri in self
                .storage
                .get_tree(tree)
                .map_err(|_| "could not read todo metadata")?
            {
                if !entries.iter().any(|entry| entry.same_encoding(&uri)) {
                    entries.push(uri);
                }
            }
        }
        self.storage
            .repository()
            .create_tree(&entries)
            .map(|tree| Some(tree.into()))
            .map_err(|_| "could not construct todo metadata")
    }
    fn set_todo(&self, reference: Ref, value: Handle) -> Result<(), &'static str> {
        let value = self
            .put(value)
            .map_err(|_| "could not persist todo metadata")?;
        self.storage
            .set_todo(reference, value)
            .map_err(|_| "could not save todo metadata")
    }
}

#[derive(Default)]
struct WorkerEvent {
    state: KMutex<EventState>,
    changed: KCondvar,
}

#[derive(Default)]
struct EventState {
    epoch: u64,
    closed: bool,
}

impl WorkerEvent {
    fn listen(&self) -> u64 {
        self.state.lock().epoch
    }

    fn wait(&self, epoch: u64) -> Result<(), Error> {
        let mut state = self.state.lock();
        while !state.closed && state.epoch == epoch {
            state = self.changed.wait(state);
        }
        if state.closed {
            Err(Error::Closed)
        } else {
            Ok(())
        }
    }

    fn wake(&self, all: bool) -> Result<(), Error> {
        let mut state = self.state.lock();
        if state.closed {
            return Err(Error::Closed);
        }
        state.epoch = state.epoch.checked_add(1).ok_or(Error::Invalid)?;
        if all {
            self.changed.notify_all();
        } else {
            self.changed.notify_one();
        }
        Ok(())
    }

    fn close(&self) {
        self.state.lock().closed = true;
        self.changed.notify_all();
    }
}

/// Coupons waiting to be persisted, so that saving never blocks a worker.
#[derive(Default)]
struct Saver {
    state: KMutex<SaverState>,
    changed: KCondvar,
    saved: KCondvar,
}

#[derive(Default)]
struct SaverState {
    queue: alloc::collections::VecDeque<(OwnedValue, bool)>,
    submitted: usize,
    completed: usize,
    closed: bool,
    error: Option<alloc::string::String>,
}

impl Saver {
    fn push(&self, value: OwnedValue, required: bool) {
        let mut state = self.state.lock();
        state.submitted = state.submitted.checked_add(1).expect("save IDs exhausted");
        state.queue.push_back((value, required));
        self.changed.notify_one();
    }

    fn checkpoint(&self) -> usize {
        self.state.lock().submitted
    }

    fn complete(&self, result: Result<(), alloc::string::String>) {
        let mut state = self.state.lock();
        if let Err(error) = result {
            state.error.get_or_insert(error);
        }
        state.completed += 1;
        self.saved.notify_all();
    }

    fn wait(&self, checkpoint: usize) -> Result<(), alloc::string::String> {
        let mut state = self.state.lock();
        while state.completed < checkpoint {
            state = self.saved.wait(state);
        }
        match &state.error {
            Some(error) => Err(error.clone()),
            None => Ok(()),
        }
    }

    fn pop(&self) -> Option<(OwnedValue, bool)> {
        let mut state = self.state.lock();
        loop {
            if let Some(value) = state.queue.pop_front() {
                return Some(value);
            }
            if state.closed {
                return None;
            }
            state = self.changed.wait(state);
        }
    }

    fn close(&self) {
        self.state.lock().closed = true;
        self.changed.notify_all();
    }
}

#[derive(Clone, Copy)]
struct ApplicationRequest {
    id: usize,
    cause: Option<EvaluationIdentity>,
    live_advice: bool,
    enqueued: Duration,
    requested: Option<u64>,
}

#[derive(Default)]
struct Applications {
    peak_queued: AtomicUsize,
    state: KMutex<ApplicationsState>,
    changed: KCondvar,
}
#[derive(Default)]
struct ApplicationsState {
    queue: alloc::collections::VecDeque<(ApplicationRequest, &'static [u8], OwnedValue)>,
    closed: bool,
}
impl Applications {
    fn push(&self, request: ApplicationRequest, operation: &'static [u8], argument: OwnedValue) {
        let mut state = self.state.lock();
        state.queue.push_back((request, operation, argument));
        update_queue_counter(1, true);
        self.peak_queued
            .fetch_max(state.queue.len(), Ordering::Relaxed);
        drop(state);
        self.changed.notify_one();
    }
    fn pop(&self) -> Option<(ApplicationRequest, &'static [u8], OwnedValue)> {
        let mut state = self.state.lock();
        loop {
            if state.closed {
                return None;
            }
            if let Some(job) = state.queue.pop_front() {
                update_queue_counter(1, false);
                return Some(job);
            }
            state = self.changed.wait(state);
        }
    }
    fn cancel(&self, id: usize) {
        let mut state = self.state.lock();
        let queued = state
            .queue
            .iter()
            .position(|(request, _, _)| request.id == id);
        let cancelled = queued.and_then(|index| state.queue.remove(index));
        update_queue_counter(usize::from(cancelled.is_some()), false);
        drop(state);
        drop(cancelled);
    }

    fn close(&self) {
        let mut state = self.state.lock();
        state.closed = true;
        update_queue_counter(state.queue.len(), false);
        let abandoned = core::mem::take(&mut state.queue);
        drop(state);
        self.changed.notify_all();
        drop(abandoned);
    }
}

fn update_queue_counter(count: usize, increment: bool) {
    if count != 0
        && let Some(counters) = kernel::host::os::evaluation_counters()
    {
        if increment {
            counters.queued.fetch_add(count as u64, Ordering::Relaxed);
        } else {
            counters.queued.fetch_sub(count as u64, Ordering::Relaxed);
        }
    }
}

type SharedStream = Arc<kernel::host::net::Stream>;
type SharedListener = Arc<kernel::host::net::TcpListener>;
type EffectResult = Result<OwnedValue, &'static str>;

enum EffectEvent {
    Complete(usize),
    Advice(usize, Advice),
}
type TaskKey = ([u8; 32], Option<EvaluationOperation>);

#[derive(Clone)]
struct ActiveTask {
    progress: EvaluationTask,
    cause: Option<EvaluationIdentity>,
    started: Duration,
    announced: bool,
    named: bool,
    units: Option<(u64, u64)>,
    memory: Option<EvaluationMemory>,
    admission: Option<alloc::sync::Weak<kernel::memory::Admission>>,
    application: Option<Tree>,
    issued_advice: Vec<common::protocol::control::AdviceEvent>,
}

#[derive(Clone)]
struct GraphTask {
    task: EvaluationTask,
    named: bool,
    since: Duration,
    state: EvaluationState,
    parents: BTreeSet<EvaluationIdentity>,
    requested: Option<u64>,
}

impl ActiveTask {
    fn new(progress: EvaluationTask) -> Self {
        Self {
            progress,
            cause: None,
            started: kernel::tsc::read(),
            announced: false,
            named: false,
            units: None,
            memory: None,
            admission: None,
            application: None,
            issued_advice: Vec::new(),
        }
    }

    fn announce(&mut self, shared: &Shared, at: Duration) {
        self.announced = true;
        self.started = at;
        shared.task_event(self.progress.clone(), EvaluationPhase::Started, self.cause);
    }
}

#[derive(Default)]
struct ProgressObservers {
    next_id: usize,
    next_event: usize,
    cursors: BTreeMap<usize, usize>,
    steps: VecDeque<(usize, EvaluationStep)>,
}

impl ProgressObservers {
    fn subscribe(&mut self) -> usize {
        let id = self.next_id;
        self.next_id += 1;
        self.cursors.insert(id, self.next_event);
        id
    }

    fn record(&mut self, step: EvaluationStep) {
        if !self.cursors.is_empty() {
            self.steps.push_back((self.next_event, step));
            self.next_event += 1;
        }
    }

    fn read(&mut self, id: usize) -> Result<Vec<EvaluationStep>, Error> {
        let cursor = self.cursors.get_mut(&id).ok_or(Error::Invalid)?;
        let steps = self
            .steps
            .iter()
            .filter(|(event, _)| event >= cursor)
            .map(|(_, step)| step.clone())
            .collect();
        *cursor = self.next_event;
        self.collect();
        Ok(steps)
    }

    fn collect(&mut self) {
        let oldest = self
            .cursors
            .values()
            .copied()
            .min()
            .unwrap_or(self.next_event);
        while self.steps.front().is_some_and(|(event, _)| *event < oldest) {
            self.steps.pop_front();
        }
    }
}

static NEXT_STEP: AtomicU64 = AtomicU64::new(0);

struct Shared {
    session: Option<Arc<crate::session::Scheduler>>,
    node_identity: [u8; 16],
    observed_steps: KMutex<BTreeSet<([u8; 16], u64)>>,
    advised: KMutex<BTreeMap<TaskKey, ActiveTask>>,
    graph: KMutex<BTreeMap<([u8; 32], EvaluationOperation), GraphTask>>,
    remote_scheduling: KMutex<BTreeMap<u64, crate::session::Scheduling>>,
    delegations: KMutex<BTreeMap<EvaluationIdentity, BTreeMap<EvaluationIdentity, usize>>>,
    application_titles: KMutex<BTreeMap<[u8; 32], alloc::string::String>>,
    transfers: KMutex<BTreeMap<u64, ActiveTask>>,
    next_transfer: AtomicU64,
    observers: KMutex<ProgressObservers>,
    remote_progress: KMutex<BTreeMap<alloc::string::String, EvaluationSnapshot>>,
    labels: Vec<([u8; 32], alloc::string::String)>,
    started: Duration,
    busy: AtomicUsize,
    peak_busy: AtomicUsize,
    coupons_collected: AtomicUsize,
    cpu_started: Option<u64>,
    system_cpu_started: Option<u64>,
    bytes_sent: AtomicU64,
    bytes_received: AtomicU64,
    scheduler: Handle,
    saved_claims: SavedClaims,
    applications: Applications,
    saver: Arc<Saver>,
    saving: AtomicBool,
    queues: KMutex<WorkQueues<OwnedValue>>,
    maps: KMutex<Maps<OwnedValue, OwnedValue>>,
    event: WorkerEvent,
    streams: KMutex<Vec<Option<SharedStream>>>,
    listeners: KMutex<Vec<Option<SharedListener>>>,
    pending_effects: KMutex<BTreeMap<usize, Option<EffectResult>>>,
    next_effect: AtomicUsize,
    effect_events: KMutex<Vec<EffectEvent>>,
    services: Box<dyn Services>,
    outcome: KMutex<Option<Result<Outcome, &'static str>>>,
    stopped: AtomicBool,
    remaining: AtomicUsize,
    coordination_calls: AtomicUsize,
    executed: Vec<AtomicUsize>,
    profile: Option<KMutex<BTreeMap<Vec<u8>, EffectStats>>>,
}

#[derive(Default)]
struct EffectStats {
    calls: u64,
    elapsed: Duration,
    returned_claims: u64,
    nonempty_claims: u64,
}

impl Shared {
    fn delegation_parents(
        delegations: &BTreeMap<EvaluationIdentity, BTreeMap<EvaluationIdentity, usize>>,
        node: [u8; 16],
        task: &EvaluationTask,
        parents: &mut Vec<EvaluationIdentity>,
    ) {
        if let Some(operation) = task.operation
            && let Some(delegated) = delegations.get(&EvaluationIdentity {
                node,
                id: task.id,
                operation,
            })
        {
            parents.extend(delegated.keys().copied());
            parents.sort_unstable();
            parents.dedup();
        }
    }

    fn label(&self, mut name: [u8; 32]) -> Option<&str> {
        name[31] &= 0xe0;
        self.labels.iter().find_map(|&(mut label, ref text)| {
            label[31] &= 0xe0;
            (label == name).then_some(text.as_str())
        })
    }

    fn record_step(&self, mut step: EvaluationStep) {
        let node = match step.node {
            Some(node) => node,
            None => {
                step.node = Some(self.node_identity);
                step.sequence = NEXT_STEP.fetch_add(1, Ordering::Relaxed);
                self.node_identity
            }
        };
        if !self.observed_steps.lock().insert((node, step.sequence)) {
            return;
        }
        self.observers.lock().record(step.clone());
        kernel::host::os::evaluation_step(step);
    }

    fn task_event(
        &self,
        task: EvaluationTask,
        phase: EvaluationPhase,
        cause: Option<EvaluationIdentity>,
    ) {
        self.record_step(EvaluationStep {
            node: None,
            sequence: 0,
            cause,
            parents: Vec::new(),
            location: Vec::new(),
            task,
            phase,
        });
    }

    fn report_checkpoint_profile(&self, (captures, backing, reclaimed): (usize, usize, usize)) {
        self.task_event(
            EvaluationTask::default(),
            EvaluationPhase::Log(alloc::format!(
                "profile continuations: {captures} session captures, {backing} backing bytes transferred, {reclaimed} reclaimed"
            )),
            None,
        );
    }

    fn start_task(&self, task: EvaluationTask, named: bool, at: Duration) {
        self.advised
            .lock()
            .entry((task.id, task.operation))
            .or_insert_with(|| {
                let mut task = ActiveTask {
                    named,
                    started: at,
                    ..ActiveTask::new(task)
                };
                if named {
                    task.announce(self, at);
                }
                task
            });
    }

    fn application_title(&self, input: Handle, title: &str) {
        let operation = Some(EvaluationOperation::Apply);
        let id = *input.as_bytes();
        let mut tasks = self.advised.lock();
        let task = tasks.entry((id, operation)).or_insert_with(|| {
            ActiveTask::new(EvaluationTask {
                id,
                operation,
                ..EvaluationTask::default()
            })
        });
        if task.progress.title != title {
            task.progress.title = title.into();
            if task.announced {
                self.task_event(task.progress.clone(), EvaluationPhase::Started, task.cause);
            } else {
                task.announce(self, kernel::tsc::read());
            }
        }
    }

    fn resume_title(&self, input: Handle, origin: Tree) {
        let title = self
            .application_titles
            .lock()
            .get(origin.as_handle().as_bytes())
            .cloned();
        if let Some(title) = title {
            self.application_title(input, &title);
            if kernel::host::trace_enabled() {
                self.update_task(input, EvaluationOperation::Apply, |task| {
                    task.progress.record_advice(
                        b"fix::title",
                        title.as_bytes(),
                        *origin.as_handle().as_bytes(),
                    );
                });
            }
        }
    }

    fn update_task(
        &self,
        input: Handle,
        operation: EvaluationOperation,
        update: impl FnOnce(&mut ActiveTask),
    ) {
        let id = *input.as_bytes();
        let mut tasks = self.advised.lock();
        let task = tasks.entry((id, Some(operation))).or_insert_with(|| {
            let label = self.label(id);
            ActiveTask {
                named: label.is_some(),
                ..ActiveTask::new(EvaluationTask {
                    id,
                    name: label.unwrap_or_default().into(),
                    operation: Some(operation),
                    ..EvaluationTask::default()
                })
            }
        });
        update(task);
    }

    fn describe_application(
        &self,
        runtime: &FixOnArca<impl Storage + AsRef<MemoryStorage>>,
        active: &ActiveTask,
    ) -> EvaluationTask {
        let mut task = active.progress.clone();
        task.callable = active
            .application
            .and_then(|application| runtime.application_callable(application))
            .map(|callable| {
                let id = *callable.as_bytes();
                (id, self.label(id).unwrap_or_default().into())
            });
        task
    }

    fn report_application(
        &self,
        runtime: &FixOnArca<impl Storage + AsRef<MemoryStorage>>,
        input: Handle,
    ) {
        if !Self::observing_top() && !kernel::host::trace_enabled() {
            return;
        }
        let id = *input.as_bytes();
        let activity = self
            .advised
            .lock()
            .get(&(id, Some(EvaluationOperation::Apply)))
            .cloned();
        if let Some(task) = activity {
            let now = kernel::tsc::read();
            kernel::host::os::report_activity(
                now.as_nanos() as u64,
                id,
                EvaluationOperation::Apply,
                task.cause,
                false,
                Some(ActiveEvaluation {
                    node: self.node_identity,
                    location: Vec::new(),
                    anonymous: !task.named && task.progress.title.is_empty(),
                    task: self.describe_application(runtime, &task),
                    elapsed_ns: now.saturating_sub(task.started).as_nanos() as u64,
                    state: EvaluationState::Running,
                    parents: Vec::new(),
                    progress: task.units,
                    memory: task.memory,
                }),
            );
        }
    }

    fn load_task(
        input: Handle,
        name: alloc::string::String,
        source: Vec<alloc::string::String>,
        destination: Vec<alloc::string::String>,
        peer: Option<[u8; 16]>,
        size: Option<u64>,
    ) -> EvaluationTask {
        EvaluationTask {
            id: *input.as_bytes(),
            operation: Some(EvaluationOperation::Load),
            name,
            transfer: Some((source, destination)),
            transfer_peer: peer,
            transfer_size: size,
            ..EvaluationTask::default()
        }
    }

    fn end_task(
        &self,
        mut task: ActiveTask,
        outcome: EvaluationOutcome,
        bytes: Option<u64>,
        at: Duration,
    ) {
        if task.announced || !task.progress.advice.is_empty() || !task.issued_advice.is_empty() {
            task.progress.issued_advice = task.issued_advice;
            self.task_event(
                task.progress,
                EvaluationPhase::Finished {
                    elapsed_ns: at.saturating_sub(task.started).as_nanos() as u64,
                    outcome,
                    bytes,
                },
                task.cause,
            );
        }
    }

    fn finish_task(&self, key: TaskKey, outcome: EvaluationOutcome, at: Duration) {
        let task = self.advised.lock().remove(&key);
        if let Some(task) = task {
            let report = key.1.filter(|_| {
                task.admission.is_some() && (Self::observing_top() || kernel::host::trace_enabled())
            });
            self.end_task(task, outcome, None, at);
            if let Some(operation) = report {
                kernel::host::os::report_activity(
                    at.as_nanos() as u64,
                    key.0,
                    operation,
                    None,
                    false,
                    None,
                );
            }
        }
    }

    fn local_tasks(
        &self,
        runtime: &FixOnArca<impl Storage + AsRef<MemoryStorage>>,
        now: Duration,
    ) -> Vec<ActiveEvaluation> {
        let elapsed = |since| now.saturating_sub(since).as_nanos() as u64;
        let describe = |active: &ActiveTask| self.describe_application(runtime, active);
        let active = |task: EvaluationTask, since, state, parents, units, named: bool, memory| {
            ActiveEvaluation {
                node: self.node_identity,
                location: Vec::new(),
                anonymous: task.title.is_empty()
                    && !named
                    && task
                        .callable
                        .as_ref()
                        .is_none_or(|(_, label)| label.is_empty()),
                task,
                elapsed_ns: elapsed(since),
                state,
                parents,
                progress: units,
                memory,
            }
        };
        let (graph, advised) = {
            let graph = self.graph.lock();
            let advised = self.advised.lock();
            (graph.clone(), advised.clone())
        };
        let mut tasks = {
            graph
                .iter()
                .map(|(&(id, operation), row)| {
                    let advice = advised.get(&(id, Some(operation)));
                    let mut task = advice.map_or_else(|| row.task.clone(), describe);
                    if task.name.is_empty() {
                        task.name.clone_from(&row.task.name);
                    }
                    let admission = advice
                        .and_then(|advice| advice.admission.as_ref())
                        .and_then(|admission| admission.upgrade());
                    let state = if admission.is_some() {
                        EvaluationState::Running
                    } else {
                        row.state
                    };
                    active(
                        task,
                        row.since,
                        state,
                        row.parents.iter().copied().collect(),
                        advice.and_then(|advice| advice.units),
                        row.named || advice.is_some_and(|advice| advice.named),
                        if state == EvaluationState::Pending {
                            row.requested
                                .map(|requested| EvaluationMemory::Pending { requested })
                        } else {
                            advice.and_then(|advice| {
                                admission
                                    .as_ref()
                                    .map(|admission| admitted_memory(admission.usage()))
                                    .or(advice.memory)
                            })
                        },
                    )
                })
                .chain(
                    advised
                        .iter()
                        .filter(|&(&(id, operation), _)| {
                            !operation.is_some_and(|operation| graph.contains_key(&(id, operation)))
                        })
                        .map(|(_, task)| {
                            active(
                                describe(task),
                                task.started,
                                EvaluationState::Running,
                                Vec::new(),
                                task.units,
                                task.named,
                                task.admission
                                    .as_ref()
                                    .and_then(|admission| admission.upgrade())
                                    .map(|admission| admitted_memory(admission.usage()))
                                    .or(task.memory),
                            )
                        }),
                )
                .collect::<Vec<_>>()
        };
        tasks.extend(self.transfers.lock().values().map(|task| {
            active(
                task.progress.clone(),
                task.started,
                EvaluationState::Running,
                Vec::new(),
                task.units,
                task.named,
                task.memory,
            )
        }));
        let mut pending: BTreeMap<_, _> = self
            .applications
            .state
            .lock()
            .queue
            .iter()
            .map(|(request, _, input)| {
                (
                    *input.handle().as_bytes(),
                    (request.enqueued, request.requested),
                )
            })
            .collect();
        for task in &mut tasks {
            if task.task.operation == Some(EvaluationOperation::Apply)
                && let Some((_, requested)) = pending.remove(&task.task.id)
            {
                task.state = EvaluationState::Pending;
                task.memory = requested.map(|requested| EvaluationMemory::Pending { requested });
            }
        }
        tasks.extend(pending.into_iter().map(|(id, (enqueued, requested))| {
            active(
                EvaluationTask {
                    id,
                    operation: Some(EvaluationOperation::Apply),
                    ..EvaluationTask::default()
                },
                enqueued,
                EvaluationState::Pending,
                Vec::new(),
                None,
                false,
                requested.map(|requested| EvaluationMemory::Pending { requested }),
            )
        }));
        tasks
    }

    fn snapshot(
        &self,
        runtime: &FixOnArca<impl Storage + AsRef<MemoryStorage>>,
        details: bool,
    ) -> EvaluationSnapshot {
        let now = kernel::tsc::read();
        let mut tasks = details.then(|| {
            let mut tasks = self.local_tasks(runtime, now);
            for row in &mut tasks {
                if row.task.operation == Some(EvaluationOperation::Schedule) {
                    row.task.name = "scheduler".into();
                    continue;
                }
                // Local task IDs were copied from handles issued by this runtime.
                let input = unsafe { Handle::parse(row.task.id) }.expect("invalid task ID");
                if let Some(canonical) = runtime.known_canonical(input) {
                    row.task.name = runtime.storage().friendly_name(canonical, &self.labels);
                }
            }
            tasks
        });
        if let Some(tasks) = &mut tasks {
            crate::session::Scheduling::report(self.node_identity, now, tasks);
        }
        let queued = self
            .graph
            .lock()
            .values()
            .filter(|task| task.state == EvaluationState::Pending)
            .count()
            + self.applications.state.lock().queue.len();
        let (memory_reserved, memory_reserved_used, memory_unreserved_used) =
            kernel::memory::admission_usage();
        let local = MachineProgress {
            node: Some(self.node_identity),
            location: Vec::new(),
            availability: None,
            used: true,
            runtime: Some(RuntimeStats {
                sample_ns: now.as_nanos() as u64,
                elapsed_ns: now.saturating_sub(self.started).as_nanos() as u64,
                workers: self.executed.len() as u64,
                busy_workers: self.busy.load(Ordering::Relaxed) as u64,
                queued: queued as u64,
                peak_busy_workers: self.peak_busy.load(Ordering::Relaxed) as u64,
                peak_queued: self.applications.peak_queued.load(Ordering::Relaxed) as u64,
                completed: self
                    .executed
                    .iter()
                    .map(|count| count.load(Ordering::Relaxed) as u64)
                    .sum(),
                coupons_collected: self.coupons_collected.load(Ordering::Relaxed) as u64,
                cpu_ns: self
                    .cpu_started
                    .zip(kernel::host::os::cpu_time())
                    .and_then(|(start, now)| now.checked_sub(start)),
                system_cpu_ns: self
                    .system_cpu_started
                    .zip(kernel::host::os::system_cpu_time())
                    .and_then(|(start, now)| now.checked_sub(start)),
                bytes_sent: self.bytes_sent.load(Ordering::Relaxed),
                bytes_received: self.bytes_received.load(Ordering::Relaxed),
                peak_memory: common::BuddyAllocator.peak_size() as u64,
                memory_total: common::BuddyAllocator.total_size() as u64,
                memory_used: common::BuddyAllocator.used_size() as u64,
                memory_reserved,
                memory_reserved_used,
                memory_unreserved_used,
            }),
        };
        let mut machines = alloc::vec![local];
        let mut latest = BTreeMap::new();
        let remotes = self.remote_progress.lock();
        for snapshot in remotes.values() {
            for machine in &snapshot.machines {
                if details
                    && snapshot.tasks.is_some()
                    && let Some((node, runtime)) = machine.node.zip(machine.runtime.as_ref())
                {
                    let entry = latest.entry(node).or_insert((runtime.sample_ns, snapshot));
                    if runtime.sample_ns > entry.0 {
                        *entry = (runtime.sample_ns, snapshot);
                    }
                }
                let previous = machines.iter_mut().find(|previous| {
                    (machine.node.is_some() && previous.node == machine.node)
                        || previous.location == machine.location
                });
                if let Some(previous) = previous {
                    previous.merge(machine);
                } else {
                    machines.push(machine.clone());
                }
            }
        }
        if let Some(tasks) = &mut tasks {
            let delegations = self.delegations.lock();
            for (node, (_, snapshot)) in latest {
                tasks.extend(
                    snapshot
                        .tasks
                        .iter()
                        .flatten()
                        .filter(|task| task.node == node)
                        .cloned()
                        .map(|mut row| {
                            Self::delegation_parents(
                                &delegations,
                                node,
                                &row.task,
                                &mut row.parents,
                            );
                            row
                        }),
                );
            }
        }
        EvaluationSnapshot {
            machines,
            steps: Vec::new(),
            tasks,
        }
    }

    fn publish_snapshot(&self, runtime: &FixOnArca<impl Storage + AsRef<MemoryStorage>>) {
        kernel::host::os::evaluation_progress(self.snapshot(runtime, Self::observing_top()));
    }

    fn observing_top() -> bool {
        kernel::host::os::evaluation_counters()
            .is_some_and(|counters| counters.observed.load(Ordering::Relaxed))
    }

    fn application_started(
        &self,
        runtime: &FixOnArca<impl Storage + AsRef<MemoryStorage>>,
        input: Handle,
        origin: Option<Tree>,
        resumed_from: Option<[u8; 32]>,
        admission: &Arc<kernel::memory::Admission>,
        cause: Option<EvaluationIdentity>,
    ) {
        self.update_task(input, EvaluationOperation::Apply, |task| {
            task.cause = cause.filter(|cause| {
                cause.operation != EvaluationOperation::Apply || &cause.id != input.as_bytes()
            });
            task.memory = Some(admitted_memory(admission.usage()));
            task.admission = Some(Arc::downgrade(admission));
            task.application = origin.or_else(|| Tree::try_from(input).ok());
            task.progress.resumed_from = resumed_from;
        });
        if let Some(origin) = origin {
            self.resume_title(input, origin);
        }
        self.report_application(runtime, input);
    }
    // needed to signal this whole run is completed
    fn stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }

    fn finish(&self, result: Result<Outcome, &'static str>) {
        self.outcome.lock().get_or_insert(result);
        self.stopped.store(true, Ordering::Release);
        self.event.close();
        self.applications.close();
    }

    /// Ends the run because a combination it needed is not an application.
    fn fail(&self, storage: &dyn Storage, combination: Handle, error: ExecutionError) {
        self.finish(Ok(Err(error.request(storage, combination))));
    }
}

/// A run's result, or the `Fix.error` request that ended it without one.
pub type Outcome = Result<Handle, Tree>;

pub struct Report {
    pub result: Outcome,
    pub executed: Vec<usize>,
}

pub fn start<S: Storage + AsRef<crate::storage::memory::MemoryStorage> + Send + Sync + 'static>(
    runtime: Arc<FixOnArca<S>>,
    combination: Tree,
    workers: usize,
    services: impl Services + 'static,
) -> Result<Report, alloc::string::String> {
    start_profiled(runtime, combination, workers, services, false)
}

pub fn start_profiled<
    S: Storage + AsRef<crate::storage::memory::MemoryStorage> + Send + Sync + 'static,
>(
    runtime: Arc<FixOnArca<S>>,
    combination: Tree,
    workers: usize,
    services: impl Services + 'static,
    profile: bool,
) -> Result<Report, alloc::string::String> {
    start_with_session(runtime, combination, workers, services, profile, None)
}

pub fn start_session<
    S: Storage + AsRef<crate::storage::memory::MemoryStorage> + Send + Sync + 'static,
>(
    runtime: Arc<FixOnArca<S>>,
    combination: Tree,
    workers: usize,
    services: impl Services + 'static,
    profile: bool,
    session: Arc<crate::session::Scheduler>,
) -> Result<Report, alloc::string::String> {
    start_with_session(
        runtime,
        combination,
        workers,
        services,
        profile,
        Some(session),
    )
}

fn start_with_session<
    S: Storage + AsRef<crate::storage::memory::MemoryStorage> + Send + Sync + 'static,
>(
    runtime: Arc<FixOnArca<S>>,
    combination: Tree,
    workers: usize,
    services: impl Services + 'static,
    profile: bool,
    session: Option<Arc<crate::session::Scheduler>>,
) -> Result<Report, alloc::string::String> {
    if workers > 256 {
        return Err("worker count must be 0..=256".into());
    }
    if combination.len() < 2 {
        return Err("scheduler combination needs metadata and a callable".into());
    }
    let fields = runtime
        .storage()
        .get_tree(combination)
        .map_err(|error| alloc::format!("invalid scheduler combination: {error:?}"))?;
    let scheduler = *fields
        .get(1)
        .ok_or("scheduler combination needs a callable")?;
    if profile {
        runtime.enable_profile();
    }
    let initial_captures = profile.then(|| runtime.capture_profile());
    let initial_elf_loads = profile.then(|| runtime.elf_loads());
    let initial_kernel_calls = profile.then(|| runtime.kernel_calls());
    let initial_call_times = profile.then(|| runtime.call_times());
    let initial_other_calls = profile.then(|| runtime.other_calls());
    let initial_applications: BTreeMap<_, _> = if profile {
        runtime.application_profiles().into_iter().collect()
    } else {
        BTreeMap::new()
    };

    let labels = services
        .labels()
        .unwrap_or_default()
        .into_iter()
        .map(|(label, name)| (name, label))
        .collect();
    let shared = Arc::new(Shared {
        session,
        node_identity: kernel::host::os::node_identity(),
        observed_steps: KMutex::new(BTreeSet::new()),
        advised: KMutex::new(BTreeMap::new()),
        graph: KMutex::new(BTreeMap::new()),
        delegations: KMutex::new(BTreeMap::new()),
        application_titles: KMutex::new(BTreeMap::new()),
        transfers: KMutex::new(BTreeMap::new()),
        next_transfer: AtomicU64::new(0),
        observers: KMutex::new(ProgressObservers::default()),
        remote_progress: KMutex::new(
            services
                .remotes()
                .iter()
                .filter(|remote| !remote.address.starts_with("file://"))
                .map(|remote| {
                    (
                        remote.name.clone(),
                        EvaluationSnapshot {
                            machines: alloc::vec![MachineProgress {
                                location: alloc::vec![remote.name.clone()],
                                availability: Some(RemoteAvailability::Configured),
                                ..MachineProgress::default()
                            }],
                            steps: Vec::new(),
                            tasks: None,
                        },
                    )
                })
                .collect(),
        ),
        labels,
        started: kernel::tsc::read(),
        busy: AtomicUsize::new(0),
        peak_busy: AtomicUsize::new(0),
        coupons_collected: AtomicUsize::new(0),
        cpu_started: kernel::host::os::cpu_time(),
        system_cpu_started: kernel::host::os::system_cpu_time(),
        bytes_sent: AtomicU64::new(0),
        bytes_received: AtomicU64::new(0),
        scheduler,
        saved_claims: SavedClaims::with_profile(profile),
        remote_scheduling: KMutex::new(BTreeMap::new()),
        pending_effects: KMutex::new(BTreeMap::new()),
        next_effect: AtomicUsize::new(0),
        effect_events: KMutex::new(Vec::new()),
        applications: Applications::default(),
        saver: Arc::new(Saver::default()),
        saving: AtomicBool::new(true),
        queues: KMutex::new(WorkQueues::new(
            workers.max(1),
            MAX_QUEUE_CAPACITY,
            workers + 1,
        )),
        maps: KMutex::new(Maps::new()),
        event: WorkerEvent::default(),
        services: Box::new(services),
        streams: KMutex::new(Vec::new()),
        listeners: KMutex::new(Vec::new()),
        outcome: KMutex::new(None),
        stopped: AtomicBool::new(false),
        remaining: AtomicUsize::new(workers + 1),
        coordination_calls: AtomicUsize::new(0),
        executed: (0..workers).map(|_| AtomicUsize::new(0)).collect(),
        profile: profile.then(|| KMutex::new(BTreeMap::new())),
    });

    let observer = Arc::downgrade(&shared);
    let observed_storage = Arc::downgrade(&runtime);
    shared
        .services
        .observe_loads(Some(Arc::new(move |object, completion| {
            let Some(shared) = observer.upgrade() else {
                return;
            };
            let input: Handle = object.into();
            if shared.label(*input.as_bytes()).is_none() {
                return;
            }
            match completion {
                None => {
                    let name = observed_storage
                        .upgrade()
                        .map(|runtime| runtime.storage().friendly_name(input, &shared.labels))
                        .unwrap_or_default();
                    shared.start_task(
                        Shared::load_task(
                            input,
                            name,
                            Vec::new(),
                            Vec::new(),
                            None,
                            Some(input.byte_len()),
                        ),
                        true,
                        kernel::tsc::read(),
                    );
                }
                Some(success) => {
                    shared.finish_task(
                        (*input.as_bytes(), Some(EvaluationOperation::Load)),
                        if success {
                            EvaluationOutcome::Completed
                        } else {
                            EvaluationOutcome::Failed
                        },
                        kernel::tsc::read(),
                    );
                }
            }
        })));

    let coordinator = kthread::current();
    let observing = kernel::host::os::observe_evaluation();
    if observing {
        shared.publish_snapshot(&runtime);
        let shared = shared.clone();
        let runtime = runtime.clone();
        spawn(move || {
            while !shared.stopped() {
                kernel::host::os::sleep(250);
                if !shared.stopped() {
                    shared.publish_snapshot(&runtime);
                }
            }
        });
    }
    {
        let coordinator = coordinator.clone();
        let runtime = runtime.clone();
        let shared = shared.clone();
        spawn(move || {
            while let Some((value, required)) = shared.saver.pop() {
                let saved = shared.services.put(value.handle()).and_then(|saved| {
                    runtime
                        .index_claim(saved)
                        .map_err(|_| "could not index a saved coupon".into())
                });
                shared.saver.complete(if required { saved } else { Ok(()) });
            }
            shared.saving.store(false, Ordering::Release);
            coordinator.unpark();
        });
    }
    for worker in 0..workers {
        let coordinator = coordinator.clone();
        let runtime = runtime.clone();
        let shared = shared.clone();
        spawn(move || {
            while let Some((request, operation, argument)) = shared.applications.pop() {
                let id = request.id;
                if !shared.pending_effects.lock().contains_key(&id) {
                    continue;
                }
                let busy = shared.busy.fetch_add(1, Ordering::Relaxed) + 1;
                shared.peak_busy.fetch_max(busy, Ordering::Relaxed);
                if let Some(counters) = kernel::host::os::evaluation_counters() {
                    counters.busy.fetch_add(1, Ordering::Relaxed);
                }
                let input = argument.handle();
                let result = handle_task(
                    &runtime,
                    &shared,
                    worker,
                    operation,
                    &[input],
                    false,
                    Some((request, argument)),
                )
                .map(|(status, value)| {
                    let status = runtime.storage().add_blob(&status.to_le_bytes());
                    runtime.owned_tree(&[status.into(), value.handle()])
                });
                shared.busy.fetch_sub(1, Ordering::Relaxed);
                if let Some(counters) = kernel::host::os::evaluation_counters() {
                    counters.busy.fetch_sub(1, Ordering::Relaxed);
                }
                let mut pending = shared.pending_effects.lock();
                if let Some(slot) = pending.get_mut(&id) {
                    *slot = Some(result);
                    shared.effect_events.lock().push(EffectEvent::Complete(id));
                }
                drop(pending);
                let _ = shared.event.wake(true);
            }
            shared.remaining.fetch_sub(1, Ordering::Release);
            coordinator.unpark();
        });
    }
    {
        let coordinator = coordinator.clone();
        let runtime = runtime.clone();
        let shared = shared.clone();
        spawn(move || {
            if let Err(error) = run(&runtime, &shared, 0, combination) {
                shared.finish(Err(error));
            }
            shared.remaining.fetch_sub(1, Ordering::Release);
            coordinator.unpark();
        });
    }

    while shared.remaining.load(Ordering::Acquire) != 0 {
        kthread::park();
    }
    shared.saver.close();
    while shared.saving.load(Ordering::Acquire) {
        kthread::park();
    }
    shared.services.observe_loads(None);
    let remaining = core::mem::take(&mut *shared.remote_scheduling.lock());
    drop(remaining);
    for (_, task) in core::mem::take(&mut *shared.advised.lock()) {
        shared.end_task(task, EvaluationOutcome::Stopped, None, kernel::tsc::read());
    }
    for (_, task) in core::mem::take(&mut *shared.transfers.lock()) {
        shared.end_task(task, EvaluationOutcome::Stopped, None, kernel::tsc::read());
    }
    let graph = core::mem::take(&mut *shared.graph.lock());
    update_queue_counter(
        graph
            .values()
            .filter(|task| task.state == EvaluationState::Pending)
            .count(),
        false,
    );
    if observing {
        let mut snapshot = shared.snapshot(&runtime, false);
        snapshot.tasks = Some(Vec::new());
        kernel::host::os::evaluation_progress(snapshot);
    }
    let result = shared.outcome.lock().ok_or("no scheduler result")??;
    if result.is_ok()
        && let Some(error) = shared.saver.state.lock().error.clone()
    {
        return Err(error);
    }

    if let Some(profile) = &shared.profile {
        let profile = profile.lock();
        let total: u64 = profile.values().map(|entry| entry.calls).sum();
        let claims = profile.get(b"storage_claims".as_slice());
        let (captures, capture_backing, reclaimed) = runtime.capture_profile();
        let (initial_captures, initial_backing, initial_reclaimed) = initial_captures.unwrap();
        kernel::println!(
            "profile continuations: {} captures, {} backing bytes transferred, {} reclaimed",
            captures - initial_captures,
            capture_backing - initial_backing,
            reclaimed - initial_reclaimed,
        );
        let (loads, load_ns) = runtime.elf_loads();
        let (initial_loads, initial_ns) = initial_elf_loads.unwrap();
        kernel::println!(
            "profile ELF loading: {} loads, {} us total",
            loads - initial_loads,
            (load_ns - initial_ns) / 1000,
        );
        let (calls, gets, reads, checks) = runtime.kernel_calls();
        let (initial_calls, initial_gets, initial_reads, initial_checks) =
            initial_kernel_calls.unwrap();
        kernel::println!(
            "profile Shell kernel calls: {} total, {} tree elements, {} handle reads, {} privilege checks",
            calls - initial_calls,
            gets - initial_gets,
            reads - initial_reads,
            checks - initial_checks,
        );
        let times = runtime.call_times();
        let initial_times = initial_call_times.unwrap();
        for (name, (current, initial)) in [
            "guest force",
            "tree element",
            "handle bytes",
            "privilege",
            "tree backing",
        ]
        .into_iter()
        .zip(times.into_iter().zip(initial_times))
        {
            kernel::println!("profile runtime {name}: {} us", (current - initial) / 1000);
        }
        for (name, (current, initial)) in ["lift", "read_blob", "effect", "return", "get_blob"]
            .into_iter()
            .zip(
                runtime
                    .other_calls()
                    .into_iter()
                    .zip(initial_other_calls.unwrap()),
            )
        {
            kernel::println!("profile Shell call {name}: {} calls", current - initial);
        }
        kernel::println!(
            "profile scheduler: {} Fix effects, {} direct coordination calls, {} cache queries, {} with candidates, {} coupons offered, {} collector calls",
            total.saturating_sub(shared.coordination_calls.load(Ordering::Relaxed) as u64),
            shared.coordination_calls.load(Ordering::Relaxed),
            claims.map_or(0, |entry| entry.calls),
            claims.map_or(0, |entry| entry.nonempty_claims),
            claims.map_or(0, |entry| entry.returned_claims),
            profile
                .get(b"coupon_collect".as_slice())
                .map_or(0, |entry| entry.calls),
        );
        let (hits, misses) = shared.saved_claims.counts();
        for (key, (calls, elapsed)) in runtime.application_profiles() {
            let (executable, arguments) = key;
            let (previous_calls, previous_elapsed) =
                initial_applications.get(&key).copied().unwrap_or_default();
            if calls != previous_calls {
                let executable = unsafe { Handle::parse(executable) }.unwrap();
                kernel::println!(
                    "profile application {executable} argc {arguments}: {} slices, {} us total",
                    calls - previous_calls,
                    (elapsed - previous_elapsed) / 1000
                );
            }
        }
        kernel::println!("profile saved-claims index: {hits} reused, {misses} repository lookups");
        for (name, entry) in profile.iter() {
            kernel::println!(
                "profile request {}: {} calls, {} us total",
                core::str::from_utf8(name).unwrap_or("?"),
                entry.calls,
                entry.elapsed.as_micros(),
            );
        }
    }

    let report = Report {
        result,
        executed: shared
            .executed
            .iter()
            .map(|count| count.load(Ordering::Relaxed))
            .collect(),
    };
    Ok(report)
}

fn run<S: Storage + AsRef<crate::storage::memory::MemoryStorage> + Send + Sync + 'static>(
    runtime: &Arc<FixOnArca<S>>,
    shared: &Arc<Shared>,
    worker: usize,
    combination: Tree,
) -> Result<(), &'static str> {
    let storage = runtime.storage();
    if shared.stopped() {
        return Ok(());
    }
    let result = runtime.execute_with_coordination(
        combination,
        &mut |effect| {
            if shared.stopped() {
                return EffectAction::Stop(storage.add_blob(b"").into());
            }
            match handle_effect(runtime, shared, worker, effect) {
                Ok(reply) if !shared.stopped() => EffectAction::ResumeOwned(reply),
                Ok(_) => EffectAction::Stop(Blob::literal(b"").unwrap().into()),
                Err(error) => {
                    shared.finish(Err(error));
                    EffectAction::Stop(storage.add_blob(b"").into())
                }
            }
        },
        &mut |name, args| {
            if shared.stopped() {
                return crate::arca::CoordinationAction::Stop(storage.add_blob(b"").into());
            }
            if shared.profile.is_some() {
                shared.coordination_calls.fetch_add(1, Ordering::Relaxed);
            }
            let reply = if matches!(
                name,
                b"application_start"
                    | b"application_start_live"
                    | b"effect_ready"
                    | b"effect_discard"
                    | b"worker_events"
            ) {
                handle_async_task(runtime, shared, worker, name, args)
            } else {
                handle_task(runtime, shared, worker, name, args, true, None)
            };
            match reply {
                Ok((status, value)) if !shared.stopped() => {
                    crate::arca::CoordinationAction::ResumeOwned(status, value)
                }
                Ok(_) => crate::arca::CoordinationAction::Stop(Blob::literal(b"").unwrap().into()),
                Err(error) => {
                    shared.finish(Err(error));
                    crate::arca::CoordinationAction::Stop(storage.add_blob(b"").into())
                }
            }
        },
    );
    match result {
        Ok(result) => shared.finish(Ok(Ok(result))),
        Err(error) => shared.fail(storage, combination.into(), error),
    }
    Ok(())
}

fn handle_effect<
    S: Storage + AsRef<crate::storage::memory::MemoryStorage> + Send + Sync + 'static,
>(
    runtime: &Arc<FixOnArca<S>>,
    shared: &Arc<Shared>,
    worker: usize,
    effect: Handle,
) -> EffectResult {
    let storage = runtime.storage();
    let effect = Tree::try_from(effect).map_err(|_| "expected an effect combination")?;
    let effect = storage
        .get_tree(effect)
        .map_err(|_| "missing effect combination")?;
    let Some((name, args)) = effect.split_first() else {
        return Err("missing effect name");
    };
    let name = Blob::try_from(*name).map_err(|_| "expected an effect name Blob")?;
    let name = storage.get_blob(name).map_err(|_| "missing effect name")?;
    let (status, value) = handle_async_task(runtime, shared, worker, &name, args)?;
    let status = storage.add_blob(&status.to_le_bytes());
    Ok(runtime.owned_tree(&[status.into(), value.handle()]))
}

fn handle_async_task<
    S: Storage + AsRef<crate::storage::memory::MemoryStorage> + Send + Sync + 'static,
>(
    runtime: &Arc<FixOnArca<S>>,
    shared: &Arc<Shared>,
    worker: usize,
    name: &[u8],
    args: &[Handle],
) -> Result<(u64, OwnedValue), &'static str> {
    let storage = runtime.storage();
    Ok(match (name, args) {
        (name @ (b"application_start" | b"application_start_live"), [effect, parent @ ..]) => {
            if shared.executed.is_empty() {
                return Err(
                    "local application execution is disabled (jobs=0); configure a reachable execution remote and a distributed scheduler",
                );
            }
            let call = storage
                .get_tree(Tree::try_from(*effect).map_err(|_| "invalid invocation")?)
                .map_err(|_| "missing invocation")?;
            let [operation, argument] = call.as_ref() else {
                return Err("invalid invocation");
            };
            let operation = storage
                .get_blob(Blob::try_from(*operation).map_err(|_| "invalid invocation operation")?)
                .map_err(|_| "missing invocation operation")?;
            let operation: &'static [u8] = match operation.as_ref() {
                b"callable_run" => b"callable_run",
                b"callable_apply" => b"callable_apply",
                b"callable_resume_private" => b"callable_resume_private",
                b"callable_think_private" => b"callable_think_private",
                _ => return Err("invalid invocation operation"),
            };
            let cause = match parent {
                [] => None,
                [operation, input] => {
                    let operation = evaluation_operation(storage, *operation)
                        .map_err(|_| "invalid invocation parent operation")?;
                    let input = Blob::try_from(*input).map_err(|_| "invalid invocation parent")?;
                    let input = storage
                        .get_blob(input)
                        .map_err(|_| "missing invocation parent")?;
                    Some(EvaluationIdentity {
                        node: shared.node_identity,
                        id: input
                            .as_ref()
                            .try_into()
                            .map_err(|_| "invalid invocation parent name")?,
                        operation,
                    })
                }
                _ => return Err("invalid invocation parent"),
            };
            let argument = runtime
                .own(*argument)
                .map_err(|_| "missing application data")?;
            let id = shared.next_effect.fetch_add(1, Ordering::Relaxed);
            shared.pending_effects.lock().insert(id, None);
            shared.applications.push(
                ApplicationRequest {
                    id,
                    cause,
                    live_advice: name == b"application_start_live",
                    enqueued: kernel::tsc::read(),
                    requested: application_limit(storage, argument.handle()),
                },
                operation,
                argument,
            );
            (0, OwnedValue::literal(&(id as u64).to_le_bytes()))
        }
        (b"effect_start", [effect]) => {
            let effect = runtime.own(*effect).map_err(|_| "missing effect data")?;
            let id = shared.next_effect.fetch_add(1, Ordering::Relaxed);
            shared.pending_effects.lock().insert(id, None);
            let task_runtime = runtime.clone();
            let shared = shared.clone();
            spawn(move || {
                let result = handle_effect(&task_runtime, &shared, worker, effect.handle());
                if let Some(slot) = shared.pending_effects.lock().get_mut(&id) {
                    *slot = Some(result);
                    shared.effect_events.lock().push(EffectEvent::Complete(id));
                }
                let _ = shared.event.wake(true);
            });
            (0, OwnedValue::literal(&(id as u64).to_le_bytes()))
        }
        (name @ (b"effect_ready" | b"worker_events"), []) => {
            let epoch = shared.event.listen();
            let events = core::mem::take(&mut *shared.effect_events.lock());
            let mut results = Vec::new();
            let mut credits = Vec::new();
            for event in events {
                let result = match event {
                    EffectEvent::Complete(id) => {
                        let Some(effect) = shared.pending_effects.lock().remove(&id) else {
                            continue;
                        };
                        let effect = effect.expect("notified effect must be complete")?;
                        runtime.owned_tree(&[
                            storage.add_blob(&(id as u64).to_le_bytes()).into(),
                            effect.handle(),
                        ])
                    }
                    EffectEvent::Advice(id, event) => {
                        if !shared.pending_effects.lock().contains_key(&id) {
                            continue;
                        }
                        let (row, credit) = store_advice(runtime, event, Some(id));
                        credits.push(credit);
                        row
                    }
                };
                results.push(result);
            }
            let results = runtime.owned_tree_with_memory(
                &results.iter().map(OwnedValue::handle).collect::<Vec<_>>(),
                credits,
            );
            if name == b"worker_events" {
                (
                    0,
                    runtime.owned_tree(&[
                        storage.add_blob(&epoch.to_le_bytes()).into(),
                        results.handle(),
                    ]),
                )
            } else {
                (0, results)
            }
        }
        (b"effect_discard", [id]) => {
            let id = integer(storage, *id).map_err(|_| "invalid effect token")?;
            let mut pending = shared.pending_effects.lock();
            let abandoned = pending.remove(&id);
            shared.effect_events.lock().retain(|event| match event {
                EffectEvent::Complete(token) | EffectEvent::Advice(token, _) => *token != id,
            });
            drop(pending);
            shared.applications.cancel(id);
            drop(abandoned);
            (0, OwnedValue::literal(b""))
        }
        _ => handle_task(runtime, shared, worker, name, args, false, None)?,
    })
}

/// The coupon creation calls a `coupon_check` program may use, numbered from 1;
/// call 0 is `coupon_collect`.
const CREATION_CALLS: [&[u8]; 3] = [b"storage_eval", b"storage_select", b"storage_canonicalize"];

fn handle_task<S: Storage + AsRef<crate::storage::memory::MemoryStorage>>(
    runtime: &FixOnArca<S>,
    shared: &Shared,
    worker: usize,
    name: &[u8],
    args: &[Handle],
    coordination_only: bool,
    request: Option<(ApplicationRequest, OwnedValue)>,
) -> Result<(u64, OwnedValue), &'static str> {
    let start = shared.profile.as_ref().map(|_| kernel::tsc::read());
    let storage = runtime.storage();
    if shared.executed.is_empty()
        && matches!(
            name,
            b"callable_run"
                | b"callable_apply"
                | b"callable_resume_private"
                | b"callable_think_private"
        )
    {
        return Err(
            "local application execution is disabled (jobs=0); configure a reachable execution remote and a distributed scheduler",
        );
    }
    if coordination_only
        && !matches!(
            name,
            b"coupon_check"
                | b"coupon_collect"
                | b"map_create"
                | b"map_named"
                | b"map_count"
                | b"map_get"
                | b"map_contains_keys"
                | b"map_compare_exchange"
                | b"map_remove"
                | b"storage_cache"
                | b"storage_claims"
                | b"storage_eval"
                | b"storage_identify"
                | b"storage_application_recovery"
                | b"storage_private_reply"
                | b"storage_private_replay"
                | b"storage_evict"
                | b"storage_thunk"
                | b"storage_reference"
                | b"storage_reference_named"
                | b"storage_resident_continuation"
                | b"storage_resume_backing"
                | b"storage_checkpoint_producer"
                | b"storage_checkpoint_replay"
                | b"storage_retire_checkpoint"
                | b"storage_restore_checkpoint"
                | b"storage_friendly_name"
                | b"queue_create"
                | b"queue_named"
                | b"queue_count"
                | b"queue_pop"
                | b"queue_push"
                | b"worker_listen"
                | b"worker_wait"
                | b"worker_wake"
                | b"worker_wake_one"
                | b"worker_config"
                | b"worker_monotonic_nanos"
                | b"worker_finish"
                | b"worker_yield"
                | b"evaluation_report"
                | b"evaluation_delegate"
                | b"evaluation_undelegate"
                | b"evaluation_schedule_start"
                | b"evaluation_schedule_finish"
                | b"load_finish"
        )
    {
        return Err("unsupported scheduler coordination operation");
    }
    let task: Result<(u64, OwnedValue), TaskError> = (|| match (name, args) {
        (operation @ (b"callable_run" | b"callable_apply"), [value]) => {
            let certify = operation == b"callable_apply";
            let combination = value_combination(*value)?;
            let cause = request.as_ref().and_then(|(request, _)| request.cause);
            let mut on_start =
                |origin, resumed_from, admission: &Arc<kernel::memory::Admission>| {
                    shared.application_started(
                        runtime,
                        *value,
                        origin,
                        resumed_from,
                        admission,
                        cause,
                    )
                };
            let report = |execution, request| {
                observed_reply(runtime, shared, worker, *value, execution, request)
                    .map_err(Into::into)
            };
            match request {
                Some((request, owner)) => runtime.with_owned_observation(
                    owner,
                    false,
                    certify,
                    Some(&mut on_start),
                    |execution| report(execution, Some(request)),
                ),
                None => report(
                    runtime.observe(combination, false, certify, Some(&mut on_start)),
                    None,
                ),
            }
        }
        (operation @ (b"callable_resume_private" | b"callable_think_private"), [arguments]) => {
            let fields = storage
                .get_tree(Tree::try_from(*arguments).map_err(|_| Error::Invalid)?)
                .map_err(|_| Error::Invalid)?;
            let [thunk, recovery, reply] = fields.as_ref() else {
                return Err(Error::Invalid.into());
            };
            let thunk = Thunk::try_from(*thunk).map_err(|_| Error::Invalid)?;
            let recovery = Tree::try_from(*recovery).map_err(|_| Error::Invalid)?;
            let reply = Tree::try_from(*reply).map_err(|_| Error::Invalid)?;
            let cause = request.as_ref().and_then(|(request, _)| request.cause);
            let mut on_start =
                |origin, resumed_from, admission: &Arc<kernel::memory::Admission>| {
                    shared.application_started(
                        runtime,
                        *arguments,
                        origin,
                        resumed_from,
                        admission,
                        cause,
                    )
                };
            let trace_task = kernel::host::trace_enabled().then(|| *arguments.as_bytes());
            let execution = if operation == b"callable_think_private" {
                runtime.think_private_application(
                    thunk,
                    recovery,
                    reply,
                    trace_task,
                    Some(&mut on_start),
                )
            } else {
                runtime.resume_private_observed(
                    thunk,
                    recovery,
                    reply,
                    trace_task,
                    Some(&mut on_start),
                )
            };
            let execution = match execution {
                Ok(Some(execution)) => Ok(execution),
                Ok(None) => return Err(Error::Empty.into()),
                Err(error) => Err(error),
            };
            observed_reply(
                runtime,
                shared,
                worker,
                *arguments,
                execution,
                request.as_ref().map(|(request, _)| *request),
            )
            .map_err(Into::into)
        }
        (b"coupon_collect", [value]) => {
            let coupon = runtime
                .collect(combination(*value)?)
                .ok_or(Error::Invalid)?;
            shared.coupons_collected.fetch_add(1, Ordering::Relaxed);
            Ok((0, runtime.own(coupon.into()).map_err(|_| Error::Invalid)?))
        }
        (b"coupon_check", [program, inputs]) => {
            let program = Blob::try_from(*program)
                .ok()
                .and_then(|program| storage.get_blob(program).ok())
                .ok_or(Error::Invalid)?;
            let (words, []) = program.as_chunks::<8>() else {
                return Err(Error::Invalid.into());
            };
            let mut words = words.iter().map(|word| u64::from_le_bytes(*word));
            let inputs = Tree::try_from(*inputs)
                .ok()
                .and_then(|inputs| storage.get_tree(inputs).ok())
                .ok_or(Error::Invalid)?;
            let mut results = Vec::<OwnedValue>::new();
            let mut collector = Collector::default();
            let mut next = || words.next().ok_or(Error::Invalid);
            let operand = |results: &[OwnedValue], index: u64| {
                let index = index as usize;
                match index.checked_sub(inputs.len()) {
                    None => Ok(inputs[index]),
                    Some(step) => results
                        .get(step)
                        .map(OwnedValue::handle)
                        .ok_or(Error::Invalid),
                }
            };
            while let Ok(call) = next() {
                let result = match call {
                    0 | fixcoupon::CHECK_EXCHANGE_IN_THEORY => {
                        let theory = if call == fixcoupon::CHECK_EXCHANGE_IN_THEORY {
                            Some(operand(&results, next()?)?)
                        } else {
                            None
                        };
                        let rule = storage.add_blob(&next()?.to_le_bytes());
                        let lhs = operand(&results, next()?)?;
                        let rhs = operand(&results, next()?)?;
                        let witnesses = (0..next()?)
                            .map(|_| {
                                let coupon = operand(&results, next()?)?;
                                let reference = Tree::try_from(coupon)
                                    .ok()
                                    .and_then(|coupon| storage.get_tree(coupon).ok())
                                    .and_then(|fields| fields.get(1).copied())
                                    .ok_or(Error::Invalid)?;
                                let claim = identified(storage, reference)?;
                                Ok(runtime.owned_tree(&[coupon, claim]))
                            })
                            .collect::<Result<Vec<_>, Error>>()?;
                        let witnesses =
                            witnesses.iter().map(OwnedValue::handle).collect::<Vec<_>>();
                        let witnesses = runtime.owned_tree(&witnesses);
                        let request = CouponRequest {
                            rule: rule.into(),
                            lhs,
                            rhs,
                            witnesses: witnesses.handle(),
                            author: theory.unwrap_or_else(|| Tree::empty().into()),
                        };
                        let coupon = runtime
                            .collect_request(request, Some(&mut collector))
                            .ok_or(Error::Invalid)?;
                        shared.coupons_collected.fetch_add(1, Ordering::Relaxed);
                        runtime.own(coupon.into()).map_err(|_| Error::Invalid)?
                    }
                    call => {
                        let name = *CREATION_CALLS
                            .get(call as usize - 1)
                            .ok_or(Error::Invalid)?;
                        let argument = operand(&results, next()?)?;
                        match handle_task(runtime, shared, worker, name, &[argument], false, None) {
                            Ok((0, value)) => value,
                            Ok((status, value)) => return Ok((status, value)),
                            Err(message) => return Err(TaskError::Message(message.into())),
                        }
                    }
                };
                results.push(result);
            }
            results
                .pop()
                .map(|result| (0, result))
                .ok_or(Error::Invalid.into())
        }
        _ => execute_task(runtime, shared, worker, name, args).map(|value| (0, value)),
    })();
    let returned_claims = if name == b"storage_claims" {
        task.as_ref()
            .ok()
            .and_then(|(_, handle)| Tree::try_from(handle.handle()).ok())
            .map_or(0, |tree| tree.len() as u64)
    } else {
        0
    };
    let (status, value) = match task {
        Ok(reply) => reply,
        Err(TaskError::Message(message)) => (
            5,
            runtime
                .own(storage.add_blob(message.as_bytes()).into())
                .map_err(|_| "could not store task error")?,
        ),
        Err(TaskError::ExactNameUnavailable) => (7, OwnedValue::literal(&0u64.to_le_bytes())),
        Err(TaskError::Status(error)) => (
            match error {
                Error::Empty => 1,
                Error::Full => 2,
                Error::Closed => 3,
                Error::Unauthorized => 4,
                Error::Invalid => 5,
            },
            OwnedValue::literal(&0u64.to_le_bytes()),
        ),
    };
    if let (Some(start), Some(profile)) = (start, &shared.profile) {
        let elapsed = kernel::tsc::read().saturating_sub(start);
        let mut profile = profile.lock();
        let entry = profile.entry(name.to_vec()).or_default();
        entry.calls += 1;
        entry.elapsed += elapsed;
        entry.returned_claims += returned_claims;
        entry.nonempty_claims += u64::from(returned_claims != 0);
    }
    Ok((status, value))
}

enum TaskError {
    Status(Error),
    Message(alloc::string::String),
    ExactNameUnavailable,
}

impl From<Error> for TaskError {
    fn from(error: Error) -> Self {
        Self::Status(error)
    }
}

fn store_advice<S: Storage + AsRef<crate::storage::memory::MemoryStorage>>(
    runtime: &FixOnArca<S>,
    event: Advice,
    request: Option<usize>,
) -> (OwnedValue, kernel::memory::FreeMemory) {
    let storage = runtime.storage();
    let mut delivery = event.delivery_memory;
    let mut field = |bytes: &[u8]| {
        let cost = if kernel::memory::ACCOUNTING_ENABLED {
            fixhandle::accounting::allocation(bytes.len()) + crate::storage::OBJECT_METADATA
        } else {
            0
        };
        let credit = delivery.split(cost);
        match Blob::literal(bytes) {
            Ok(literal) => literal,
            Err(_) => {
                storage.add_blob_backing(crate::storage::ImmutableBytes::new(bytes).retain(credit))
            }
        }
    };
    let key = field(&event.key);
    let payload = field(&event.payload);
    let row = delivery.split(crate::storage::OBJECT_METADATA);
    let result = if let Some(id) = request {
        let token = storage.add_blob(&(id as u64).to_le_bytes());
        runtime.owned_tree_with_memory(
            &[token.into(), event.target, key.into(), payload.into()],
            [row],
        )
    } else {
        runtime.owned_tree_with_memory(&[event.target, key.into(), payload.into()], [row])
    };
    (result, delivery)
}

fn observed_reply<S: Storage + AsRef<crate::storage::memory::MemoryStorage>>(
    runtime: &FixOnArca<S>,
    shared: &Shared,
    worker: usize,
    task: Handle,
    mut execution: Result<OwnedExecution, ExecutionError>,
    request: Option<ApplicationRequest>,
) -> Result<(u64, OwnedValue), Error> {
    let storage = runtime.storage();
    let mut advice = Vec::new();
    loop {
        match execution {
            Ok(OwnedExecution::Complete(value)) => {
                shared.finish_task(
                    (*task.as_bytes(), Some(EvaluationOperation::Apply)),
                    EvaluationOutcome::Completed,
                    kernel::tsc::read(),
                );
                shared.executed[worker].fetch_add(1, Ordering::Relaxed);
                return if advice.is_empty() {
                    Ok((0, value))
                } else {
                    let (events, credits): (Vec<_>, Vec<_>) = advice
                        .into_iter()
                        .map(|event| store_advice(runtime, event, None))
                        .unzip();
                    let events = runtime.owned_tree_with_memory(
                        &events.iter().map(OwnedValue::handle).collect::<Vec<_>>(),
                        credits,
                    );
                    Ok((2, runtime.owned_tree(&[value.handle(), events.handle()])))
                };
            }
            Ok(OwnedExecution::Advice { event, suspended }) => {
                if shared.stopped()
                    || request.is_some_and(|request| {
                        !shared.pending_effects.lock().contains_key(&request.id)
                    })
                {
                    shared.finish_task(
                        (*task.as_bytes(), Some(EvaluationOperation::Apply)),
                        EvaluationOutcome::Stopped,
                        kernel::tsc::read(),
                    );
                    return Ok((0, OwnedValue::literal(b"")));
                }
                shared.update_task(task, EvaluationOperation::Apply, |task| {
                    task.memory = Some(admitted_memory(suspended.admission_usage()));
                    event.trace(&mut task.issued_advice);
                });
                if event.key == b"fix::log" && !event.payload.is_empty() {
                    shared.task_event(
                        EvaluationTask::default(),
                        EvaluationPhase::Log(
                            alloc::string::String::from_utf8_lossy(&event.payload).into_owned(),
                        ),
                        None,
                    );
                }
                if matches!(event.key.as_slice(), b"fix::title" | b"fix::progress")
                    && runtime.advice_matches(task, event.target)
                {
                    if let Some(title) = event.title() {
                        shared.application_title(task, title);
                        shared
                            .application_titles
                            .lock()
                            .insert(*task.as_bytes(), title.into());
                    } else if let Some(units) = event.units() {
                        shared.update_task(task, EvaluationOperation::Apply, |task| {
                            task.units = Some(units);
                        });
                    }
                    shared.report_application(runtime, task);
                }
                if let Some(request) = request.filter(|request| request.live_advice) {
                    let pending = shared.pending_effects.lock();
                    if !pending.contains_key(&request.id) {
                        drop(pending);
                        shared.finish_task(
                            (*task.as_bytes(), Some(EvaluationOperation::Apply)),
                            EvaluationOutcome::Stopped,
                            kernel::tsc::read(),
                        );
                        return Ok((0, OwnedValue::literal(b"")));
                    }
                    shared
                        .effect_events
                        .lock()
                        .push(EffectEvent::Advice(request.id, event));
                    drop(pending);
                    let _ = shared.event.wake(true);
                } else {
                    advice.push(event);
                }
                execution = runtime.resume_owned(suspended);
            }
            Err(ExecutionError::Admission(error)) => {
                shared.finish_task(
                    (*task.as_bytes(), Some(EvaluationOperation::Apply)),
                    EvaluationOutcome::Stopped,
                    kernel::tsc::read(),
                );
                if shared.profile.is_some() {
                    shared.report_checkpoint_profile(runtime.capture_profile());
                }
                let required = storage.add_blob(&(error.required as u64).to_le_bytes());
                let available = storage.add_blob(&(error.available as u64).to_le_bytes());
                return Ok((
                    6,
                    runtime.owned_tree(&[required.into(), available.into(), task]),
                ));
            }
            Err(ExecutionError::CheckpointRetired) => {
                shared.finish_task(
                    (*task.as_bytes(), Some(EvaluationOperation::Apply)),
                    EvaluationOutcome::Stopped,
                    kernel::tsc::read(),
                );
                return Ok((8, OwnedValue::literal(b"")));
            }
            Err(error) => {
                shared.finish_task(
                    (*task.as_bytes(), Some(EvaluationOperation::Apply)),
                    EvaluationOutcome::Failed,
                    kernel::tsc::read(),
                );
                shared.fail(storage, task, error);
                return Err(Error::Invalid);
            }
        }
    }
}

fn evaluation_outcome(storage: &dyn Storage, value: Handle) -> Result<EvaluationOutcome, Error> {
    match text(storage, value)?.as_str() {
        "completed" | "cached" => Ok(EvaluationOutcome::Completed),
        "cancelled" => Ok(EvaluationOutcome::Stopped),
        "failed" => Ok(EvaluationOutcome::Failed),
        _ => Err(Error::Invalid),
    }
}

const EVALUATION_RECORD: usize = 40;
const EVALUATION_REPORT_SECONDS: u64 = 1;
const NO_PARENT: u32 = u32::MAX;

/// Apply one record of an `evaluation_report`, as of `at`.
fn report_evaluation<S: Storage + AsRef<crate::storage::memory::MemoryStorage>>(
    runtime: &FixOnArca<S>,
    shared: &Shared,
    handles: &[Handle],
    record: &[u8],
    at: Duration,
) -> Result<(), Error> {
    let storage = runtime.storage();
    let word = |offset: usize| u64::from_le_bytes(record[offset..offset + 8].try_into().unwrap());
    let handle = |offset: usize| {
        let index = u32::from_le_bytes(record[offset..offset + 4].try_into().unwrap());
        handles.get(index as usize).copied().ok_or(Error::Invalid)
    };
    let input = handle(4)?;
    let id = *input.as_bytes();
    let operation = operation_code(record[1].into())?;
    match record[0] {
        0 => {
            let parent = if u32::from_le_bytes(record[8..12].try_into().unwrap()) == NO_PARENT {
                None
            } else {
                Some(EvaluationIdentity {
                    node: shared.node_identity,
                    id: *handle(8)?.as_bytes(),
                    operation: operation_code(record[2].into())?,
                })
            };
            report_graph(runtime, shared, input, operation, record[3], parent, at)
        }
        1 => {
            let name_handle = runtime.known_canonical(input).unwrap_or(input);
            let label = shared.label(*name_handle.as_bytes());
            shared.start_task(
                EvaluationTask {
                    id,
                    name: label
                        .map(|_| storage.friendly_name(name_handle, &shared.labels))
                        .unwrap_or_default(),
                    operation: Some(operation),
                    ..EvaluationTask::default()
                },
                label.is_some(),
                at,
            );
            Ok(())
        }
        2 => {
            let (completed, total) = (word(24), word(32));
            if completed > total {
                return Err(Error::Invalid);
            }
            shared.update_task(input, operation, |task| {
                task.units = Some((completed, total))
            });
            Ok(())
        }
        3 => {
            let outcome = match record[3] {
                0 | 3 => EvaluationOutcome::Completed,
                1 => EvaluationOutcome::Failed,
                2 => EvaluationOutcome::Stopped,
                _ => return Err(Error::Invalid),
            };
            shared.finish_task((id, Some(operation)), outcome, at);
            Ok(())
        }
        _ => Err(Error::Invalid),
    }
}

fn report_graph<S: Storage + AsRef<crate::storage::memory::MemoryStorage>>(
    runtime: &FixOnArca<S>,
    shared: &Shared,
    input: Handle,
    operation: EvaluationOperation,
    phase: u8,
    parent: Option<EvaluationIdentity>,
    at: Duration,
) -> Result<(), Error> {
    let storage = runtime.storage();
    let id = *input.as_bytes();
    let trace = kernel::host::trace_enabled();
    let mut graph = shared.graph.lock();
    let key = (id, operation);
    let previous = graph.get(&key).map(|row| row.state);
    let was_pending = previous == Some(EvaluationState::Pending);
    let state = match phase {
        0 => {
            let removed = graph.remove(&key).is_some();
            if was_pending {
                update_queue_counter(1, false);
            }
            drop(graph);
            if trace && removed {
                kernel::host::os::report_activity(
                    at.as_nanos() as u64,
                    id,
                    operation,
                    None,
                    true,
                    None,
                );
            }
            return Ok(());
        }
        1 => Some(EvaluationState::Pending),
        2 => Some(EvaluationState::Running),
        3 => None,
        4 => Some(EvaluationState::Blocked),
        _ => return Err(Error::Invalid),
    };
    let row = if let Some(state) = state {
        let pending = state == EvaluationState::Pending;
        if pending != was_pending {
            update_queue_counter(1, pending);
        }
        let row = graph.entry(key).or_insert_with(|| {
            let canonical = runtime.known_canonical(input).unwrap_or(input);
            let label = shared.label(*canonical.as_bytes());
            GraphTask {
                task: EvaluationTask {
                    id,
                    name: label.unwrap_or_default().into(),
                    operation: Some(operation),
                    ..EvaluationTask::default()
                },
                named: label.is_some(),
                since: at,
                state,
                parents: BTreeSet::new(),
                requested: (operation == EvaluationOperation::Apply)
                    .then(|| application_limit(storage, input))
                    .flatten(),
            }
        });
        row.state = state;
        Some(row)
    } else {
        graph.get_mut(&key)
    };
    if let Some(row) = row {
        let new_parent = parent.is_some_and(|parent| {
            (parent.id, parent.operation) != key && row.parents.insert(parent)
        });
        let queue_changed = was_pending != (row.state == EvaluationState::Pending);
        if trace && (previous.is_none() || new_parent || queue_changed) {
            let now = at;
            let activity = ActiveEvaluation {
                node: shared.node_identity,
                location: Vec::new(),
                task: row.task.clone(),
                elapsed_ns: now.saturating_sub(row.since).as_nanos() as u64,
                state: row.state,
                parents: row.parents.iter().copied().collect(),
                progress: None,
                anonymous: !row.named,
                memory: row
                    .requested
                    .filter(|_| row.state == EvaluationState::Pending)
                    .map(|requested| EvaluationMemory::Pending { requested }),
            };
            drop(graph);
            let cause = parent.filter(|_| previous.is_none());
            kernel::host::os::report_activity(
                now.as_nanos() as u64,
                id,
                operation,
                cause,
                true,
                Some(activity),
            );
        }
    } else if trace && let Some(parent) = parent {
        drop(graph);
        kernel::host::os::report_scheduler_trace(
            common::protocol::control::EvaluationStatus::EvaluationDependency {
                parent,
                child: EvaluationIdentity {
                    node: shared.node_identity,
                    id,
                    operation,
                },
            },
        );
    }
    Ok(())
}

fn operation_code(code: u64) -> Result<EvaluationOperation, Error> {
    match code {
        1 => Ok(EvaluationOperation::Evaluate),
        2 => Ok(EvaluationOperation::Apply),
        3 => Ok(EvaluationOperation::Force),
        4 => Ok(EvaluationOperation::Think),
        5 => Ok(EvaluationOperation::Select),
        _ => Err(Error::Invalid),
    }
}

fn evaluation_operation(
    storage: &dyn Storage,
    value: Handle,
) -> Result<EvaluationOperation, Error> {
    operation_code(unsigned(storage, value)?)
}

fn unsigned(storage: &dyn Storage, value: Handle) -> Result<u64, Error> {
    let value = Blob::try_from(value).map_err(|_| Error::Invalid)?;
    let bytes = storage.get_blob(value).map_err(|_| Error::Invalid)?;
    let bytes = bytes.as_ref().try_into().map_err(|_| Error::Invalid)?;
    Ok(u64::from_le_bytes(bytes))
}

fn integer(storage: &dyn Storage, value: Handle) -> Result<usize, Error> {
    usize::try_from(unsigned(storage, value)?).map_err(|_| Error::Invalid)
}

fn object_descriptor(value: Handle) -> Object {
    match value.view() {
        HandleView::Object(object) => *object,
        HandleView::Ref(reference) => reference.object_descriptor(),
        HandleView::Thunk(thunk) => match thunk.view() {
            ThunkView::Identification(reference) => reference.object_descriptor(),
            ThunkView::Application(reference) | ThunkView::Selection(reference) => {
                reference.object_descriptor().object()
            }
        },
        HandleView::Encode(encode) => match encode.view() {
            EncodeView::Strict(thunk) | EncodeView::Shallow(thunk) => {
                object_descriptor(thunk.into())
            }
        },
    }
}

fn identified(storage: &dyn Storage, value: Handle) -> Result<Handle, Error> {
    storage
        .identify(object_descriptor(value).as_handle().as_bytes())
        .map_err(|error| match error {
            crate::storage::StorageError::NotFound => Error::Empty,
            _ => Error::Invalid,
        })
}

fn todo_reference(storage: &dyn Storage, value: Handle) -> Result<Ref, Error> {
    let reference = object_descriptor(value).into_ref();
    Ref::try_from(
        storage
            .identify(reference.as_handle().as_bytes())
            .map_err(|_| Error::Invalid)?,
    )
    .map_err(|_| Error::Invalid)
}

fn text(storage: &dyn Storage, value: Handle) -> Result<alloc::string::String, Error> {
    let blob = Blob::try_from(value).map_err(|_| Error::Invalid)?;
    let bytes = storage.get_blob(blob).map_err(|_| Error::Invalid)?;
    alloc::string::String::from_utf8(bytes.into_vec()).map_err(|_| Error::Invalid)
}

fn add_stream(shared: &Shared, stream: kernel::host::net::Stream) -> usize {
    insert_resource(&mut shared.streams.lock(), Arc::new(stream))
}

fn insert_resource<T>(resources: &mut Vec<Option<T>>, resource: T) -> usize {
    if let Some(index) = resources.iter().position(Option::is_none) {
        resources[index] = Some(resource);
        index
    } else {
        let index = resources.len();
        resources.push(Some(resource));
        index
    }
}

fn combination(value: Handle) -> Result<Tree, Error> {
    let tree = Tree::try_from(value).map_err(|_| Error::Invalid)?;
    if tree.len() < 2 {
        return Err(Error::Invalid);
    }
    Ok(tree)
}

fn value_combination(value: Handle) -> Result<Tree, Error> {
    if !value.is_value() {
        return Err(Error::Invalid);
    }
    combination(value)
}

pub(crate) fn application_limit(storage: &dyn Storage, input: Handle) -> Option<u64> {
    let tree = value_combination(input).ok()?;
    let fields = storage.get_tree(tree).ok()?;
    Some(crate::runtime::memory_limit(storage, &fields).ok()? as u64)
}

pub(crate) fn admitted_memory(usage: kernel::memory::accounting::Usage) -> EvaluationMemory {
    EvaluationMemory::Admitted {
        used: usage.used as u64,
        reserved: (usage.used + usage.unused) as u64,
    }
}

fn execute_task<S: Storage + AsRef<crate::storage::memory::MemoryStorage>>(
    runtime: &FixOnArca<S>,
    shared: &Shared,
    worker: usize,
    name: &[u8],
    args: &[Handle],
) -> Result<OwnedValue, TaskError> {
    let storage = runtime.storage();
    let number = |value: usize| storage.add_blob(&(value as u64).to_le_bytes()).into();
    let value: Result<Handle, TaskError> = match (name, args) {
        (b"evaluation_labels", []) => {
            let labels = shared
                .labels
                .iter()
                .map(|(name, _)| storage.add_blob(name).into())
                .collect::<Vec<_>>();
            Ok(storage.add_tree(&labels).into())
        }
        (b"evaluation_report", [records, handles]) => {
            let records = storage
                .get_blob(Blob::try_from(*records).map_err(|_| Error::Invalid)?)
                .map_err(|_| Error::Invalid)?;
            let handles = storage
                .get_tree(Tree::try_from(*handles).map_err(|_| Error::Invalid)?)
                .map_err(|_| Error::Invalid)?;
            if records.len() % EVALUATION_RECORD != 0 {
                return Err(Error::Invalid.into());
            }
            let cycles = kernel::tsc::read_cycles_raw();
            let now = kernel::tsc::read();
            for record in records.as_chunks::<EVALUATION_RECORD>().0 {
                let stamp = u64::from_le_bytes(record[16..24].try_into().unwrap());
                let at = now.saturating_sub(kernel::tsc::cycles_to_duration(
                    cycles.saturating_sub(stamp),
                ));
                report_evaluation(runtime, shared, &handles, record, at)?;
            }
            let interval = kernel::tsc::frequency() as u64 * EVALUATION_REPORT_SECONDS;
            Ok(storage
                .add_blob(&cycles.saturating_add(interval).to_le_bytes())
                .into())
        }
        (b"evaluation_schedule_start", [input, operation]) => {
            let operation = evaluation_operation(storage, *operation)?;
            let input = storage
                .get_blob(Blob::try_from(*input).map_err(|_| Error::Invalid)?)
                .map_err(|_| Error::Invalid)?;
            let root = (
                input.as_ref().try_into().map_err(|_| Error::Invalid)?,
                operation,
            );
            let activity =
                crate::session::Scheduling::start_scope(*shared.scheduler.as_bytes(), Some(root));
            let id = activity.id();
            shared.remote_scheduling.lock().insert(id, activity);
            Ok(storage.add_blob(&id.to_le_bytes()).into())
        }
        (b"evaluation_schedule_finish", [id]) => {
            let activity = shared
                .remote_scheduling
                .lock()
                .remove(&unsigned(storage, *id)?);
            drop(activity);
            Ok(number(0))
        }
        (
            name @ (b"evaluation_delegate" | b"evaluation_undelegate"),
            [local, remote, operation, node],
        ) => {
            let operation = evaluation_operation(storage, *operation)?;
            fn read<T: for<'a> TryFrom<&'a [u8]>>(
                storage: &dyn Storage,
                value: Handle,
            ) -> Result<T, Error> {
                let data = storage
                    .get_blob(Blob::try_from(value).map_err(|_| Error::Invalid)?)
                    .map_err(|_| Error::Invalid)?;
                T::try_from(data.as_ref()).map_err(|_| Error::Invalid)
            }
            let remote = EvaluationIdentity {
                node: read(storage, *node)?,
                id: read(storage, *remote)?,
                operation,
            };
            let parent = EvaluationIdentity {
                node: shared.node_identity,
                id: read(storage, *local)?,
                operation,
            };
            let mut delegations = shared.delegations.lock();
            let change = if name == b"evaluation_delegate" {
                let count = delegations
                    .entry(remote)
                    .or_default()
                    .entry(parent)
                    .or_default();
                *count += 1;
                (*count == 1).then_some(true)
            } else if let Some(parents) = delegations.get_mut(&remote)
                && let Some(count) = parents.get_mut(&parent)
            {
                *count -= 1;
                let finished = *count == 0;
                if finished {
                    parents.remove(&parent);
                }
                if parents.is_empty() {
                    delegations.remove(&remote);
                }
                finished.then_some(false)
            } else {
                None
            };
            drop(delegations);
            if let Some(started) = change {
                kernel::host::os::report_trace_delegation(remote, parent, started);
            }
            Ok(number(0))
        }
        (b"load_start", [input, source, destination, peer, size, description @ ..])
            if description.len() <= 1 =>
        {
            let input = runtime.known_canonical(*input).unwrap_or(*input);
            let endpoint = |value| -> Result<Vec<alloc::string::String>, Error> {
                let name = text(storage, value)?;
                Ok(if name.is_empty() {
                    Vec::new()
                } else {
                    alloc::vec![name]
                })
            };
            let name = storage.friendly_name(input, &shared.labels);
            let peer = storage
                .get_blob(Blob::try_from(*peer).map_err(|_| Error::Invalid)?)
                .map_err(|_| Error::Invalid)?;
            let peer = if peer.is_empty() {
                None
            } else {
                Some(<[u8; 16]>::try_from(peer.as_ref()).map_err(|_| Error::Invalid)?)
            };
            let size = unsigned(storage, *size)?;
            let mut task = ActiveTask::new(Shared::load_task(
                input,
                name,
                endpoint(*source)?,
                endpoint(*destination)?,
                peer,
                (size != u64::MAX).then_some(size),
            ));
            if let [description] = description {
                task.progress.title = text(storage, *description)?;
            }
            task.named = shared.label(*input.as_bytes()).is_some();
            let id = shared.next_transfer.fetch_add(1, Ordering::Relaxed);
            task.announce(shared, kernel::tsc::read());
            shared.transfers.lock().insert(id, task);
            Ok(storage.add_blob(&id.to_le_bytes()).into())
        }
        (b"load_finish", [id, outcome, bytes]) => {
            let outcome = evaluation_outcome(storage, *outcome)?;
            let bytes = unsigned(storage, *bytes)?;
            let task = shared.transfers.lock().remove(&unsigned(storage, *id)?);
            if let Some(task) = task {
                shared.end_task(
                    task,
                    outcome,
                    (bytes != u64::MAX).then_some(bytes),
                    kernel::tsc::read(),
                );
            }
            Ok(number(0))
        }
        (b"progress_status", []) => {
            let bytes = postcard::to_allocvec(&shared.snapshot(runtime, true))
                .map_err(|_| Error::Invalid)?;
            Ok(storage.add_blob(&bytes).into())
        }
        (b"progress_subscribe", []) => Ok(number(shared.observers.lock().subscribe())),
        (b"progress_unsubscribe", [id]) => {
            let mut observers = shared.observers.lock();
            observers.cursors.remove(&integer(storage, *id)?);
            observers.collect();
            Ok(number(0))
        }
        (b"progress_snapshot", [id]) => {
            let mut snapshot = shared.snapshot(runtime, true);
            snapshot.steps = shared.observers.lock().read(integer(storage, *id)?)?;
            let bytes = postcard::to_allocvec(&snapshot).map_err(|_| Error::Invalid)?;
            Ok(storage.add_blob(&bytes).into())
        }
        (b"remote_status", [location, status, workers, memory, error, node]) => {
            let location = text(storage, *location)?;
            let bytes = storage
                .get_blob(Blob::try_from(*node).map_err(|_| Error::Invalid)?)
                .map_err(|_| Error::Invalid)?;
            let node = if bytes.is_empty() {
                None
            } else {
                Some(bytes.as_ref().try_into().map_err(|_| Error::Invalid)?)
            };
            let path =
                common::protocol::control::location_path(core::iter::once(location.as_str()));
            let availability = match text(storage, *status)?.as_str() {
                "connecting" => RemoteAvailability::Connecting,
                "available" => RemoteAvailability::Available {
                    workers: unsigned(storage, *workers)?,
                    memory_bytes: if storage
                        .get_blob(Blob::try_from(*memory).map_err(|_| Error::Invalid)?)
                        .map_err(|_| Error::Invalid)?
                        .is_empty()
                    {
                        None
                    } else {
                        Some(unsigned(storage, *memory)?)
                    },
                },
                "unavailable" => RemoteAvailability::Unavailable(text(storage, *error)?),
                _ => return Err(Error::Invalid.into()),
            };
            {
                let mut remotes = shared.remote_progress.lock();
                if matches!(availability, RemoteAvailability::Unavailable(_))
                    && let Some(node) = node
                {
                    for snapshot in remotes.values_mut() {
                        if let Some(tasks) = &mut snapshot.tasks {
                            tasks.retain(|task| task.node != node);
                        }
                        snapshot
                            .machines
                            .retain(|machine| machine.node != Some(node));
                    }
                }
                let snapshot = remotes.entry(location.clone()).or_default();
                if let Some(machine) = snapshot.machines.iter_mut().find(|machine| {
                    machine.location == path || (node.is_some() && machine.node == node)
                }) {
                    machine.node = node.or(machine.node);
                    machine.availability = Some(availability);
                } else {
                    snapshot.machines.push(MachineProgress {
                        node,
                        location: path,
                        availability: Some(availability),
                        ..MachineProgress::default()
                    });
                }
            }
            Ok(number(0))
        }
        (b"remote_progress", [location, snapshot, used]) => {
            let location = text(storage, *location)?;
            let bytes = storage
                .get_blob(Blob::try_from(*snapshot).map_err(|_| Error::Invalid)?)
                .map_err(|_| Error::Invalid)?;
            let mut snapshot: EvaluationSnapshot =
                postcard::from_bytes(&bytes).map_err(|_| Error::Invalid)?;
            let used = unsigned(storage, *used)? != 0;
            let local = shared.node_identity;
            snapshot
                .machines
                .retain(|machine| machine.node.is_some_and(|node| node != local));
            snapshot
                .steps
                .retain(|step| step.node.is_some_and(|node| node != local));
            if let Some(tasks) = &mut snapshot.tasks {
                tasks.retain(|task| task.node != local);
                for task in tasks {
                    task.location = common::protocol::control::location_path(
                        core::iter::once(location.as_str())
                            .chain(task.location.iter().map(alloc::string::String::as_str)),
                    );
                }
            }
            for machine in &mut snapshot.machines {
                machine.used &= used;
                machine.location = common::protocol::control::location_path(
                    core::iter::once(location.as_str())
                        .chain(machine.location.iter().map(alloc::string::String::as_str)),
                );
            }
            for mut step in snapshot.steps.drain(..) {
                step.location = common::protocol::control::location_path(
                    core::iter::once(location.as_str())
                        .chain(step.location.iter().map(alloc::string::String::as_str)),
                );
                if let Some(node) = step.node {
                    Shared::delegation_parents(
                        &shared.delegations.lock(),
                        node,
                        &step.task,
                        &mut step.parents,
                    );
                }
                shared.record_step(step);
            }
            {
                let mut remotes = shared.remote_progress.lock();
                if let Some(previous) = remotes.get(&location) {
                    for machine in &mut snapshot.machines {
                        machine.used |= previous
                            .machines
                            .iter()
                            .find(|old| old.location == machine.location)
                            .is_some_and(|old| old.used);
                        if machine.availability.is_none() {
                            machine.availability = previous
                                .machines
                                .iter()
                                .find(|old| old.location == machine.location)
                                .and_then(|old| old.availability.clone());
                        }
                    }
                }
                remotes.insert(location, snapshot);
            }
            Ok(number(0))
        }
        (b"sleep", [milliseconds]) => {
            kernel::host::os::sleep(unsigned(storage, *milliseconds)?);
            Ok(number(0))
        }
        (b"log", [message]) => {
            kernel::println!("{}", text(storage, *message)?);
            Ok(number(0))
        }
        (b"remote_config", []) => {
            let remotes = shared
                .services
                .remotes()
                .iter()
                .map(|remote| {
                    storage
                        .add_tree(&[
                            storage.add_blob(remote.name.as_bytes()).into(),
                            storage.add_blob(remote.address.as_bytes()).into(),
                            storage
                                .add_blob(remote.scheduler.as_deref().unwrap_or("").as_bytes())
                                .into(),
                        ])
                        .into()
                })
                .collect::<Vec<_>>();
            Ok(storage.add_tree(&remotes).into())
        }
        (b"remote_scheduler", []) => Ok(shared.scheduler),
        (b"remote_labels", []) => {
            let labels = shared
                .services
                .labels()
                .map_err(|error| TaskError::Message(error.to_string()))?;
            let bytes = postcard::to_allocvec(&labels).map_err(|_| Error::Invalid)?;
            Ok(storage.add_blob(&bytes).into())
        }
        (b"remote_export", [name, backing, full, hint @ ..]) if hint.len() <= 1 => {
            let bytes = storage
                .get_blob(Blob::try_from(*name).map_err(|_| Error::Invalid)?)
                .map_err(|_| Error::Invalid)?;
            let name: [u8; 32] = bytes.as_ref().try_into().map_err(|_| Error::Invalid)?;
            let known = hint
                .first()
                .map(|handle| {
                    storage
                        .get_blob(Blob::try_from(*handle).map_err(|_| Error::Invalid)?)
                        .map_err(|_| Error::Invalid)
                })
                .transpose()?;
            let (known, extra) = known.as_deref().unwrap_or_default().as_chunks::<32>();
            if !extra.is_empty() {
                return Err(Error::Invalid.into());
            }
            let bytes = shared
                .services
                .export_object(
                    name,
                    unsigned(storage, *backing)? != 0,
                    unsigned(storage, *full)? != 0,
                    known,
                )
                .map_err(|error| TaskError::Message(error.to_string()))?;
            Ok(storage.add_blob(&bytes).into())
        }
        (b"remote_read_backing", [name, offset, length]) => {
            let bytes = storage
                .get_blob(Blob::try_from(*name).map_err(|_| Error::Invalid)?)
                .map_err(|_| Error::Invalid)?;
            let name = bytes.as_ref().try_into().map_err(|_| Error::Invalid)?;
            let bytes = shared
                .services
                .read_backing(
                    name,
                    unsigned(storage, *offset)?,
                    usize::try_from(unsigned(storage, *length)?).map_err(|_| Error::Invalid)?,
                )
                .map_err(|error| TaskError::Message(error.to_string()))?;
            Ok(storage.add_blob(&bytes).into())
        }
        (b"remote_label_update", [bytes]) => {
            let bytes = storage
                .get_blob(Blob::try_from(*bytes).map_err(|_| Error::Invalid)?)
                .map_err(|_| Error::Invalid)?;
            let (label, expected, value): (alloc::string::String, Option<[u8; 32]>, [u8; 32]) =
                postcard::from_bytes(&bytes).map_err(|_| Error::Invalid)?;
            shared
                .services
                .update_label(&label, expected, value)
                .map_err(|error| TaskError::Message(error.to_string()))?;
            Ok(number(0))
        }
        (b"remote_inventory", []) => {
            let information = shared
                .services
                .information(0, 0)
                .map_err(TaskError::Message)?;
            let inventory = fixremote::protocol::Inventory {
                hostname: kernel::host::os::hostname().into(),
                data: information.data,
                results: information.results,
            };
            let bytes = postcard::to_allocvec(&inventory).map_err(|_| Error::Invalid)?;
            Ok(storage.add_blob(&bytes).into())
        }
        (b"remote_hostname", [node, hostname]) => {
            let node = storage
                .get_blob(Blob::try_from(*node).map_err(|_| Error::Invalid)?)
                .map_err(|_| Error::Invalid)?;
            let node = node.as_ref().try_into().map_err(|_| Error::Invalid)?;
            kernel::host::os::report_peer_hostname(node, text(storage, *hostname)?);
            Ok(number(0))
        }
        (b"remote_coupon", [request]) => {
            use fixremote::protocol::{CouponOffer, Task};
            let bytes = storage
                .get_blob(Blob::try_from(*request).map_err(|_| Error::Invalid)?)
                .map_err(|_| Error::Invalid)?;
            let (task, expected): (Task, [u8; 32]) =
                postcard::from_bytes(&bytes).map_err(|_| Error::Invalid)?;
            if !CouponOffer::supports(task.operation) {
                return Err(Error::Invalid.into());
            }
            let input = Handle::parse_ref(&task.input).map_err(|_| Error::Invalid)?;
            if !input.is_canonical() {
                return Err(Error::Invalid.into());
            }
            let input = unsafe { input.to_owned() };
            let kind = Blob::literal(&task.operation.to_le_bytes()).unwrap().into();
            let coupons = runtime
                .cached_claims_in(&[kind, input], &shared.saved_claims)
                .map_err(|_| Error::Invalid)?;
            coupons
                .into_iter()
                .find(|coupon| {
                    coupon_offer(storage, *coupon, task.operation)
                        .is_some_and(|offer| offer.input == task.input && offer.result == expected)
                })
                .map(Into::into)
                .ok_or_else(|| Error::Empty.into())
        }
        (b"remote_information", [memory]) => {
            let mut information = shared
                .services
                .information(
                    shared
                        .executed
                        .len()
                        .try_into()
                        .map_err(|_| Error::Invalid)?,
                    unsigned(storage, *memory)?.min(kernel::memory::available() as u64),
                )
                .map_err(TaskError::Message)?;
            information.memory_capacity_bytes = Some(
                unsigned(storage, *memory)?.min(common::buddy::BuddyAllocator.total_size() as u64),
            );
            let bytes = postcard::to_allocvec(&information).map_err(|_| Error::Invalid)?;
            Ok(storage.add_blob(&bytes).into())
        }
        (b"remote_file_information", [address]) => {
            let information = shared
                .services
                .file_information(&text(storage, *address)?)
                .map_err(TaskError::Message)?;
            let bytes = postcard::to_allocvec(&information).map_err(|_| Error::Invalid)?;
            Ok(storage.add_blob(&bytes).into())
        }
        (b"remote_trusted_keys", []) => {
            let keys = shared
                .services
                .trusted_keys()
                .map_err(|error| TaskError::Message(error.to_string()))?;
            let bytes = postcard::to_allocvec(&keys).map_err(|_| Error::Invalid)?;
            Ok(storage.add_blob(&bytes).into())
        }
        (b"storage_certify", [bytes]) => {
            let bytes = storage
                .get_blob(Blob::try_from(*bytes).map_err(|_| Error::Invalid)?)
                .map_err(|_| Error::Invalid)?;
            let (name, keys): ([u8; 32], Vec<alloc::string::String>) =
                postcard::from_bytes(&bytes).map_err(|_| Error::Invalid)?;
            let certificate = shared
                .services
                .certify(name, &keys)
                .map_err(|error| TaskError::Message(error.to_string()))?;
            let bytes = postcard::to_allocvec(&certificate).map_err(|_| Error::Invalid)?;
            Ok(storage.add_blob(&bytes).into())
        }
        (b"storage_missing", [bytes]) => {
            let bytes = storage
                .get_blob(Blob::try_from(*bytes).map_err(|_| Error::Invalid)?)
                .map_err(|_| Error::Invalid)?;
            let offers: Vec<fixremote::protocol::Offer> =
                postcard::from_bytes(&bytes).map_err(|_| Error::Invalid)?;
            let names = shared
                .services
                .missing(&offers)
                .map_err(|error| TaskError::Message(error.to_string()))?;
            let bytes = postcard::to_allocvec(&names).map_err(|_| Error::Invalid)?;
            Ok(storage.add_blob(&bytes).into())
        }
        (b"storage_import", [bytes]) => {
            let bytes = storage
                .get_blob(Blob::try_from(*bytes).map_err(|_| Error::Invalid)?)
                .map_err(|_| Error::Invalid)?;
            let roots = shared
                .services
                .import(&bytes)
                .map_err(|error| TaskError::Message(error.to_string()))?;
            let reply = runtime.owned_tree(&roots);
            return runtime
                .own(reply.handle())
                .map_err(|_| Error::Invalid.into());
        }
        (b"tcp_listen", [ip, port]) => {
            let ip = Blob::try_from(*ip).map_err(|_| Error::Invalid)?;
            let ip = storage.get_blob(ip).map_err(|_| Error::Invalid)?;
            let ip: &[u8; 4] = ip.as_ref().try_into().map_err(|_| Error::Invalid)?;
            let port = u16::try_from(integer(storage, *port)?).map_err(|_| Error::Invalid)?;
            let listener =
                kernel::host::net::TcpListener::try_bind(ip, port).map_err(|_| Error::Invalid)?;
            Ok(number(insert_resource(
                &mut shared.listeners.lock(),
                Arc::new(listener),
            )))
        }
        (b"tcp_accept", [listener]) => {
            let id = integer(storage, *listener)?;
            let listener = shared
                .listeners
                .lock()
                .get(id)
                .and_then(Option::as_ref)
                .cloned()
                .ok_or(Error::Closed)?;
            let stream = listener.try_accept().map_err(|_| Error::Invalid)?;
            Ok(number(add_stream(shared, stream)))
        }
        (b"tcp_local_addr", [listener]) => {
            let id = integer(storage, *listener)?;
            let listener = shared
                .listeners
                .lock()
                .get(id)
                .and_then(Option::as_ref)
                .cloned()
                .ok_or(Error::Closed)?;
            let (ip, port) = listener.local_addr().map_err(|_| Error::Invalid)?;
            Ok(storage
                .add_tree(&[storage.add_blob(&ip).into(), number(port as usize)])
                .into())
        }
        (b"tcp_listener_close", [listener]) => {
            let id = integer(storage, *listener)?;
            let listener = shared
                .listeners
                .lock()
                .get_mut(id)
                .and_then(Option::take)
                .ok_or(Error::Closed)?;
            drop(listener);
            Ok(number(0))
        }
        (b"tcp_connect", [host, port]) => {
            let host = text(storage, *host)?;
            let port = u16::try_from(integer(storage, *port)?).map_err(|_| Error::Invalid)?;
            let stream =
                kernel::host::net::Stream::try_connect(&host, port).map_err(|_| Error::Invalid)?;
            Ok(number(add_stream(shared, stream)))
        }
        (b"ssh_connect", [host, repository, scheduler]) => {
            let scheduler = text(storage, *scheduler)?;
            let stream = kernel::host::net::Stream::ssh_connect(
                &text(storage, *host)?,
                &text(storage, *repository)?,
                (!scheduler.is_empty()).then_some(scheduler.as_str()),
            )
            .map_err(|_| Error::Invalid)?;
            Ok(number(add_stream(shared, stream)))
        }
        (b"stdio_stream", []) => {
            let stream = kernel::host::net::Stream::stdio_stream().map_err(|_| Error::Invalid)?;
            Ok(number(add_stream(shared, stream)))
        }
        (b"uri_open", [uri]) => {
            let stream = kernel::host::net::Stream::open_uri(&text(storage, *uri)?)
                .map_err(|_| Error::Invalid)?;
            Ok(number(add_stream(shared, stream)))
        }
        (b"uri_read_directory", [uri]) => {
            use common::protocol::control::DirectoryEntryKind;
            let entries = kernel::host::fs::read_directory_uri(&text(storage, *uri)?)
                .map_err(|_| Error::Invalid)?;
            let mut children = Vec::with_capacity(entries.len());
            for entry in entries {
                let (kind, target) = match entry.kind {
                    DirectoryEntryKind::File => (4, Vec::new()),
                    DirectoryEntryKind::Directory => (3, Vec::new()),
                    DirectoryEntryKind::Symlink(target) => (7, target),
                    DirectoryEntryKind::Unsupported => (0, Vec::new()),
                };
                children.push(
                    storage
                        .add_tree(&[
                            storage.add_blob(&entry.name).into(),
                            number(kind),
                            storage.add_blob(&target).into(),
                            number(entry.mode as usize),
                        ])
                        .into(),
                );
            }
            Ok(storage.add_tree(&children).into())
        }
        (b"stream_send", [stream, bytes]) => {
            let id = integer(storage, *stream)?;
            let bytes = Blob::try_from(*bytes).map_err(|_| Error::Invalid)?;
            let bytes = storage.get_blob(bytes).map_err(|_| Error::Invalid)?;
            let stream = shared
                .streams
                .lock()
                .get(id)
                .and_then(Option::as_ref)
                .cloned()
                .ok_or(Error::Closed)?;
            let length = stream.try_send(&bytes).map_err(|_| Error::Invalid)?;
            shared
                .bytes_sent
                .fetch_add(length as u64, Ordering::Relaxed);
            Ok(number(length))
        }
        (b"stream_receive", [stream, length]) => {
            let id = integer(storage, *stream)?;
            let length = integer(storage, *length)?.min(STREAM_READ_CHUNK);
            let mut bytes = alloc::vec![0; length];
            let stream = shared
                .streams
                .lock()
                .get(id)
                .and_then(Option::as_ref)
                .cloned()
                .ok_or(Error::Closed)?;
            let length = stream.try_recv(&mut bytes).map_err(|_| Error::Invalid)?;
            shared
                .bytes_received
                .fetch_add(length as u64, Ordering::Relaxed);
            Ok(storage.add_blob(&bytes[..length]).into())
        }
        (b"stream_close", [stream]) => {
            let id = integer(storage, *stream)?;
            let stream = shared
                .streams
                .lock()
                .get_mut(id)
                .and_then(Option::take)
                .ok_or(Error::Closed)?;
            stream.shutdown();
            drop(stream);
            Ok(number(0))
        }
        (b"worker_listen", []) => Ok(storage
            .add_blob(&shared.event.listen().to_le_bytes())
            .into()),
        (b"memory_wait", [required]) => {
            let required = integer(storage, *required)?;
            Ok(number(usize::from(
                kernel::memory::wait_until_available(required).is_ok(),
            )))
        }
        (b"session_next", []) => {
            let session = shared.session.as_ref().ok_or(Error::Invalid)?;
            let request = session.next().ok_or(Error::Closed)?;
            let stream = request
                .stdio
                .map(|id| add_stream(shared, kernel::host::net::Stream::from_id(id)));
            Ok(storage
                .add_tree(&[
                    number(request.id),
                    request.combination.into(),
                    stream
                        .map(number)
                        .unwrap_or_else(|| storage.add_blob(b"").into()),
                ])
                .into())
        }
        (b"session_reply", [id, status, value]) => {
            let session = shared.session.as_ref().ok_or(Error::Invalid)?;
            let result = match integer(storage, *status)? {
                0 => Ok(Ok(*value)),
                2 => Err(text(storage, *value)?),
                _ => Err(alloc::format!(
                    "scheduler request failed with error {}",
                    unsigned(storage, *value)?
                )),
            };
            let id = integer(storage, *id)?;
            if shared.profile.is_some() {
                shared.report_checkpoint_profile(runtime.capture_profile());
            }
            let checkpoint = shared.saver.checkpoint();
            let session = session.clone();
            let saver = shared.saver.clone();
            let snapshot = shared.snapshot(runtime, false);
            spawn(move || {
                let saved = saver.wait(checkpoint);
                let result = match result {
                    Ok(Ok(value)) => saved.map(|()| Ok(value)),
                    failure => failure,
                };
                kernel::host::os::evaluation_progress(snapshot);
                session.reply(id, result);
            });
            Ok(number(0))
        }
        (b"node_identity", []) => Ok(storage.add_blob(&kernel::host::os::node_identity()).into()),
        (b"worker_wait", [epoch]) => {
            shared.event.wait(unsigned(storage, *epoch)?)?;
            Ok(number(0))
        }
        (name @ (b"worker_wake" | b"worker_wake_one"), []) => {
            shared.event.wake(name == b"worker_wake")?;
            Ok(number(0))
        }
        (b"worker_monotonic_nanos", []) => Ok(storage
            .add_blob(&(kernel::kvmclock::time_since_boot().as_nanos() as u64).to_le_bytes())
            .into()),
        (b"worker_config", [field]) => {
            let value = match integer(storage, *field)? {
                0 => worker,
                1 => shared.executed.len(),
                2 => usize::from(shared.stopped()),
                3 => kernel::memory::available(),
                4 => common::buddy::BuddyAllocator.total_size(),
                _ => return Err(Error::Invalid.into()),
            };
            Ok(number(value))
        }
        (b"queue_named", [name, capacity]) => {
            let name = Blob::try_from(*name).map_err(|_| Error::Invalid)?;
            let name = storage.get_blob(name).map_err(|_| Error::Invalid)?;
            let queue = shared
                .queues
                .lock()
                .named(worker, &name, integer(storage, *capacity)?)?;
            Ok(number(queue as usize))
        }
        (b"queue_create", [capacity]) => {
            let queue = shared
                .queues
                .lock()
                .create_queue(worker, integer(storage, *capacity)?)?;
            Ok(number(queue as usize))
        }
        (b"map_create", []) => Ok(number(shared.maps.lock().create())),
        (b"map_named", [name]) => {
            let name = Blob::try_from(*name).map_err(|_| Error::Invalid)?;
            let name = storage.get_blob(name).map_err(|_| Error::Invalid)?;
            Ok(number(shared.maps.lock().named(&name)))
        }
        (b"map_count", []) => Ok(number(shared.maps.lock().count())),
        (b"map_get", [map, key]) => {
            let map = integer(storage, *map)?;
            let (version, value) = shared
                .maps
                .lock()
                .get(map, |other| {
                    Ok(key.as_bytes().cmp(other.handle().as_bytes()))
                })
                .map(|(version, value)| (version, value.clone()))?;
            return Ok(runtime.owned_tree(&[
                storage.add_blob(&version.to_le_bytes()).into(),
                value.handle(),
            ]));
        }
        (b"map_contains_keys", [map, keys]) => {
            let map = integer(storage, *map)?;
            let keys = storage
                .get_tree(Tree::try_from(*keys).map_err(|_| Error::Invalid)?)
                .map_err(|_| Error::Invalid)?;
            let present = {
                let maps = shared.maps.lock();
                keys.iter()
                    .map(|key| {
                        match maps.get(map, |other| {
                            Ok(key.as_bytes().cmp(other.handle().as_bytes()))
                        }) {
                            Ok(_) => Ok(1u8),
                            Err(Error::Empty) => Ok(0u8),
                            Err(error) => Err(error),
                        }
                    })
                    .collect::<Result<Vec<_>, Error>>()?
            };
            Ok(storage.add_blob(&present).into())
        }
        (b"map_compare_exchange", [map, key, version, value]) => {
            let map = integer(storage, *map)?;
            let expected = unsigned(storage, *version)?;
            let owned_key = runtime.own(*key).map_err(|_| Error::Invalid)?;
            let owned_value = runtime.own(*value).map_err(|_| Error::Invalid)?;
            let version =
                shared
                    .maps
                    .lock()
                    .replace(map, owned_key, expected, owned_value, |other| {
                        Ok(key.as_bytes().cmp(other.handle().as_bytes()))
                    })?;
            Ok(storage.add_blob(&version.to_le_bytes()).into())
        }
        (b"map_remove", [map, key]) => {
            let map = integer(storage, *map)?;
            let (_, _, value) = shared.maps.lock().remove(map, |other| {
                Ok(key.as_bytes().cmp(other.handle().as_bytes()))
            })?;
            return Ok(value);
        }
        (b"queue_count", []) => Ok(number(shared.queues.lock().queue_count(worker)?)),
        (b"queue_pop", [queue]) => {
            let queue = integer(storage, *queue)?;
            return Ok(shared.queues.lock().pop(worker, queue)?);
        }
        (b"queue_push", [queue, value]) => {
            let queue = integer(storage, *queue)?;
            let value = runtime.own(*value).map_err(|_| Error::Invalid)?;
            shared.queues.lock().push(worker, queue, value)?;
            Ok(number(0))
        }
        (b"storage_selection", [value]) => {
            let tree = Tree::try_from(*value).map_err(|_| Error::Invalid)?;
            if !value.is_value() {
                return Err(Error::Invalid.into());
            }
            Ok(storage.select(tree).map_err(|_| Error::Invalid)?)
        }
        (b"storage_select", [value]) => {
            let tree = Tree::try_from(*value).map_err(|_| Error::Invalid)?;
            if !value.is_value() {
                return Err(Error::Invalid.into());
            }
            let coupon = storage
                .selection_certificate(tree)
                .map_err(|_| Error::Invalid)?;
            Ok(coupon.into())
        }
        (b"storage_eval", [value]) => {
            let coupon = storage
                .evaluation_certificate(*value)
                .map_err(|_| Error::Invalid)?;
            Ok(coupon.into())
        }
        (b"storage_canonicalize", [value]) => match storage.canonicalization_certificate(*value) {
            Ok(coupon) => Ok(coupon.into()),
            Err(crate::storage::StorageError::OpaqueContinuation) => {
                Err(TaskError::ExactNameUnavailable)
            }
            Err(crate::storage::StorageError::NotFound)
                if runtime.preserve_persistence_input(*value) == Ok(false) =>
            {
                Err(TaskError::ExactNameUnavailable)
            }
            Err(_) => Err(Error::Invalid.into()),
        },
        (b"storage_thunk", [value]) => match value.view() {
            HandleView::Thunk(_) => Ok(*value),
            HandleView::Encode(encode) => match encode.view() {
                EncodeView::Strict(thunk) | EncodeView::Shallow(thunk) => Ok(thunk.into()),
            },
            _ => Err(Error::Invalid.into()),
        },
        (b"storage_friendly_name", [value]) => {
            let name = storage.friendly_name(*value, &shared.labels);
            Ok(storage.add_blob(name.as_bytes()).into())
        }
        (b"storage_reference_named", [name]) => {
            let bytes = storage
                .get_blob(Blob::try_from(*name).map_err(|_| Error::Invalid)?)
                .map_err(|_| Error::Invalid)?;
            let mut name: [u8; 32] = bytes.as_ref().try_into().map_err(|_| Error::Invalid)?;
            name[31] = (name[31] & 0xe0) | 0x10;
            let descriptor = Handle::parse_ref(&name).map_err(|_| Error::Invalid)?;
            if !descriptor.is_canonical() {
                return Err(Error::Invalid.into());
            }
            // Canonical Refs are opaque names and require no backing authority.
            Ok(unsafe { descriptor.to_owned() })
        }
        (b"storage_reference", [value]) => Ok(object_descriptor(*value).into_ref().into()),
        (b"storage_resident_continuation", [value]) => {
            let object = object_descriptor(*value);
            let ObjectView::Tree(tree) = object.view() else {
                return Err(Error::Empty.into());
            };
            runtime
                .resident_continuation_budget(*tree)
                .map(|budget| storage.add_blob(&budget.to_le_bytes()).into())
                .ok_or(Error::Empty.into())
        }
        (b"storage_resume_backing", [value]) => {
            let object = object_descriptor(*value);
            let ObjectView::Tree(tree) = object.view() else {
                return Err(Error::Empty.into());
            };
            runtime
                .resume_backing(*tree)
                .map(Into::into)
                .ok_or(Error::Empty.into())
        }
        (b"storage_checkpoint_producer", [tag]) => {
            let tag = Tree::try_from(*tag).map_err(|_| Error::Empty)?;
            runtime
                .checkpoint_producer(tag)
                .map(Into::into)
                .ok_or(Error::Empty.into())
        }
        (b"storage_checkpoint_replay", [state]) => {
            let state = TreeRef::try_from(*state).map_err(|_| Error::Empty)?;
            let (input, witness) = runtime.checkpoint_replay(state).ok_or(Error::Empty)?;
            Ok(storage.add_tree(&[input.into(), witness.into()]).into())
        }
        (b"storage_retire_checkpoint", [tag, apply, witness]) => {
            let tag = Tree::try_from(*tag).map_err(|_| Error::Invalid)?;
            let apply = Tree::try_from(*apply).map_err(|_| Error::Invalid)?;
            let witness = Tree::try_from(*witness).map_err(|_| Error::Invalid)?;
            Ok(number(usize::from(
                runtime.retire_checkpoint(tag, apply, witness),
            )))
        }
        (b"storage_restore_checkpoint", [state, witness]) => {
            let state = TreeRef::try_from(*state).map_err(|_| Error::Invalid)?;
            let witness = Tree::try_from(*witness).map_err(|_| Error::Invalid)?;
            Ok(number(usize::from(
                runtime.restore_checkpoint(state, witness),
            )))
        }
        (b"storage_identify", [value]) => {
            let value = match identified(storage, *value) {
                Err(Error::Empty)
                    if Thunk::try_from(*value)
                        .is_ok_and(|thunk| runtime.application_recovery(thunk).is_some()) =>
                {
                    return Err(Error::Closed.into());
                }
                result => result?,
            };
            return runtime.own(value).map_err(|error| match error {
                crate::storage::StorageError::NotFound
                | crate::storage::StorageError::Recomputable => Error::Empty.into(),
                _ => Error::Invalid.into(),
            });
        }
        (operation @ (b"storage_application_recovery" | b"storage_private_reply"), [value]) => {
            let thunk = match value.view() {
                HandleView::Thunk(thunk) => *thunk,
                HandleView::Encode(encode) => match encode.view() {
                    EncodeView::Strict(thunk) | EncodeView::Shallow(thunk) => thunk,
                },
                _ => return Err(Error::Invalid.into()),
            };
            if operation == b"storage_application_recovery" {
                let (replay, witness) = runtime.application_recovery(thunk).ok_or(Error::Empty)?;
                Ok(storage.add_tree(&[replay.into(), witness.into()]).into())
            } else {
                Ok(runtime
                    .private_application_reply(thunk)
                    .ok_or(Error::Empty)?)
            }
        }
        (b"storage_private_replay", [value]) => {
            let thunk = Thunk::try_from(*value).map_err(|_| Error::Invalid)?;
            let (origin, reply) = runtime.private_replay(thunk).ok_or(Error::Empty)?;
            return Ok(runtime.owned_tree(&[origin.into(), reply]));
        }
        (b"storage_private_reply", [value, replay]) => {
            let thunk = Thunk::try_from(*value).map_err(|_| Error::Invalid)?;
            let replay = Thunk::try_from(*replay).map_err(|_| Error::Invalid)?;
            Ok(runtime
                .private_reply_for(thunk, replay)
                .ok_or(Error::Empty)?)
        }
        (b"storage_get_todo", [key]) => {
            let reference = todo_reference(storage, *key)?;
            let existing = shared
                .services
                .get_todo(reference)
                .map_err(|_| Error::Invalid)?;
            let mut extra = shared
                .session
                .as_ref()
                .map(|session| session.todo(reference))
                .unwrap_or_default();
            if extra.is_empty() {
                existing.ok_or(Error::Empty.into())
            } else {
                if let Some(existing) = existing {
                    extra.extend(
                        storage
                            .get_tree(Tree::try_from(existing).map_err(|_| Error::Invalid)?)
                            .map_err(|_| Error::Invalid)?
                            .iter()
                            .copied(),
                    );
                }
                Ok(storage.add_tree(&extra).into())
            }
        }
        (b"storage_set_todo", [key, value]) => {
            shared
                .services
                .set_todo(todo_reference(storage, *key)?, *value)
                .map_err(|_| Error::Invalid)?;
            Ok(number(0))
        }
        (b"storage_cache", [value, persist]) => {
            let persist = unsigned(storage, *persist)?;
            if persist > 2 {
                return Err(Error::Invalid.into());
            }
            if persist != 0
                && !runtime
                    .preserve_persistence_input(*value)
                    .map_err(|_| Error::Invalid)?
            {
                return Err(TaskError::ExactNameUnavailable);
            }
            runtime.index_claim(*value).map_err(|_| Error::Invalid)?;
            if persist != 0 {
                let value = runtime.own(*value).map_err(|_| Error::Invalid)?;
                shared.saver.push(value, persist == 1);
            }
            Ok(*value)
        }
        (b"storage_evict", [value, witness @ ..]) if witness.len() <= 1 => {
            let blob = crate::arca::eviction_target(*value).ok_or(Error::Invalid)?;
            let removed = runtime.evict(blob, witness.first().copied());
            Ok(number(usize::from(removed)))
        }
        (b"storage_put", [value]) => {
            runtime.index_claim(*value).map_err(|_| Error::Invalid)?;
            let saved = shared.services.put(*value).map_err(|_| Error::Invalid)?;
            runtime.index_claim(saved).map_err(|_| Error::Invalid)?;
            Ok(saved)
        }
        (b"storage_claims", [operation, input]) => {
            let coupons = runtime
                .cached_claims_in(&[*operation, *input], &shared.saved_claims)
                .map_err(|_| Error::Invalid)?;
            let coupons: Vec<_> = coupons.into_iter().map(Into::into).collect();
            Ok(storage.add_tree(&coupons).into())
        }
        (b"worker_finish", [value]) => {
            let value = runtime.publish(*value).map_err(|_| Error::Invalid)?;
            shared.finish(Ok(Ok(value)));
            Ok(number(0))
        }
        (b"worker_yield", []) => {
            kthread::yield_now();
            Ok(number(0))
        }
        _ => Err(Error::Invalid.into()),
    };
    runtime.own(value?).map_err(|_| Error::Invalid.into())
}

fn spawn(f: impl FnOnce() + Send + 'static) {
    kthread::spawn(f);
}
