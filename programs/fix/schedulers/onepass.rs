use crate::parallel::Parallel;
use alloc::{
    boxed::Box,
    collections::{BTreeMap, BTreeSet},
    rc::Rc,
    vec,
    vec::Vec,
};
use core::cell::{Cell, RefCell};
use core::{
    future::Future,
    pin::Pin,
    task::{Context, Poll, Waker},
};
use fixscheduler::collector::{self, Coupon};
use fixscheduler::executor::Graph;
use fixscheduler::{
    executor::{
        Scheduler,
        graph::{Claim, Node},
    },
    kernel::{Advice, worker},
    remote::{Cluster, Failure, Worker},
    shell::{AsValue, DataType, Value, ValueType, child},
    storage,
};
use fixwasm::{Error, ThunkType, tree};

pub(crate) trait CouponPolicy {
    fn on_advice(&self, _advice: &Advice) -> Result<(), Error> {
        Ok(())
    }

    /// Decide whether to save the coupon an operation produced. Saving requires forcing it.
    fn retain(&self, operation: u64, input: &Value, coupon: &Coupon) -> Result<(), Error> {
        if saved(operation, input)? {
            storage::cache(&coupon.force()?)?;
        }
        Ok(())
    }

    fn linear_continuations(&self) -> bool {
        false
    }

    fn next_durable_apply(&self, _context: &mut Context<'_>) -> Poll<Option<([u8; 32], Value)>> {
        Poll::Ready(None)
    }

    fn finish_durable_apply(&self, _key: [u8; 32], _retry: Option<Value>) {}
}

struct DurableApply<'a> {
    policy: &'a dyn CouponPolicy,
    key: [u8; 32],
    retry: Option<Value>,
}

impl Drop for DurableApply<'_> {
    fn drop(&mut self) {
        self.policy
            .finish_durable_apply(self.key, self.retry.take());
    }
}

impl CouponPolicy for () {}

/// Whether an operation's coupon is saved by default: every Apply, and every Eval of an input that is not a value.
pub(crate) fn saved(operation: u64, input: &Value) -> Result<bool, Error> {
    Ok(operation == 2 || (operation == 1 && !input.is_value()?))
}

pub(crate) fn advice_subject(value: &Value) -> Result<Option<Value>, Error> {
    match value.value_type() {
        ValueType::Thunk | ValueType::Ref | ValueType::Encode => storage::identify(value),
        _ => Ok(Some(value.clone())),
    }
}

pub struct OnePass<'a> {
    graph: &'a Graph,
    parallel: Parallel<'a>,
    coupons: &'a dyn CouponPolicy,
    advice: RefCell<BTreeMap<[u8; 32], u64>>,
    sketch: RefCell<Option<BTreeMap<Node, Job>>>,
    placed_locally: RefCell<BTreeSet<Node>>,
}

impl Scheduler for OnePass<'_> {
    fn complete(&self, result: &Value) -> Result<(), Error> {
        fixscheduler::storage::persist_completion(result)
    }

    /// Resolve eval using this scheduler's evaluation and placement choices.
    async fn eval(&self, input: &Value) -> Result<Coupon, Error> {
        let node = Node::eval(input)?;
        if self.graph.current().is_none() {
            self.schedule(&node, || async {
                let coupon = Parallel::eval_using(self, input, &mut |_| Ok(())).await?;
                self.retain(1, input, &coupon)?;
                Ok(coupon)
            })
            .await
        } else {
            self.get(&node, || async {
                let coupon = Parallel::eval_using(self, input, &mut |_| Ok(())).await?;
                self.retain(1, input, &coupon)?;
                Ok(coupon)
            })
            .await
        }
    }
    /// Resolve think using this scheduler's evaluation and placement choices.
    async fn think(&self, input: &Value) -> Result<Coupon, Error> {
        let node = Node::think(input)?;
        if self.graph.current().is_none() {
            self.schedule(&node, || async {
                collector::think(self, input, &mut |_| Ok(())).await
            })
            .await
        } else {
            self.get(&node, || async {
                collector::think(self, input, &mut |_| Ok(())).await
            })
            .await
        }
    }
    /// Resolve force using this scheduler's evaluation and placement choices.
    async fn force(&self, input: &Value) -> Result<Coupon, Error> {
        let node = Node::force(input)?;
        if self.graph.current().is_none() {
            self.schedule(&node, || async {
                collector::force(self, input, &mut |_| Ok(())).await
            })
            .await
        } else {
            self.get(&node, || async {
                collector::force(self, input, &mut |_| Ok(())).await
            })
            .await
        }
    }
    /// Resolve apply using this scheduler's evaluation and placement choices.
    async fn apply(&self, input: Value) -> Result<Coupon, Error> {
        let node = Node::apply(&input)?;
        if self.graph.current().is_none() {
            self.schedule(&node, || async {
                let coupon = collector::apply(self, &input, &mut |_| Ok(())).await?;
                self.retain(2, &input, &coupon)?;
                Ok(coupon)
            })
            .await
        } else {
            self.get(&node, || async {
                let coupon = collector::apply(self, &input, &mut |_| Ok(())).await?;
                self.retain(2, &input, &coupon)?;
                Ok(coupon)
            })
            .await
        }
    }
    async fn apply_coupon(&self, input: &Value) -> Result<Value, Error> {
        let coupon = self.execute_apply(input).await?;
        self.drain_durable_applies().await?;
        Ok(coupon)
    }

    fn linear_continuations(&self) -> bool {
        self.coupons.linear_continuations()
    }

    async fn finish_private_step(&self) -> Result<(), Error> {
        self.drain_durable_applies().await
    }
    /// Resolve select using this scheduler's evaluation and placement choices.
    async fn select(&self, input: &Value) -> Result<Coupon, Error> {
        let node = Node::select(input)?;
        if self.graph.current().is_none() {
            self.schedule(&node, || async {
                collector::select(self, input, &mut |_| Ok(())).await
            })
            .await
        } else {
            self.get(&node, || async {
                collector::select(self, input, &mut |_| Ok(())).await
            })
            .await
        }
    }

    /// Inspect local data during discovery; use Parallel's acquisition when executing.
    async fn load(&self, value: &Value) -> Result<Value, Error> {
        if self.sketch.borrow().is_some() {
            if self.has_private_definition(value)? {
                return core::future::pending().await;
            }
            match storage::identify(value)? {
                Some(value) => Ok(value),
                None => {
                    if let Some(request) = self.graph.current() {
                        match storage::canonical_value(value) {
                            Ok(value) => {
                                let mut name = value.raw_handle_bytes()?;
                                name[31] &= 0xe0;
                                let size = storage::byte_size(&value)?;
                                self.sketch
                                    .borrow_mut()
                                    .as_mut()
                                    .unwrap()
                                    .get_mut(&request)
                                    .unwrap()
                                    .missing_backing
                                    .insert(name, size);
                            }
                            Err(Error::OutOfBounds) => {}
                            Err(error) => return Err(error),
                        }
                    }
                    core::future::pending().await
                }
            }
        } else {
            self.parallel.load(value).await
        }
    }

    fn discovering(&self) -> bool {
        self.sketch.borrow().is_some()
    }

    fn on_advice(&self, advice: &Advice) -> Result<(), Error> {
        self.coupons.on_advice(advice)?;
        if !(advice.key_is("fix::output-size")? || advice.key_is("fix::parallel")?)
            || unsigned(&advice.payload)?.is_none()
        {
            return Ok(());
        }
        if let Some(target) = advice_subject(&advice.target)? {
            let key = storage::canonical_value(&fixscheduler::shell::capture(tree![
                target,
                &advice.key
            ])?)?;
            self.advice
                .borrow_mut()
                .insert(key.raw_handle_bytes()?, advice.payload.read_u64()?);
        }
        Ok(())
    }
}

impl OnePass<'_> {
    fn has_private_definition(&self, value: &Value) -> Result<bool, Error> {
        Ok(self.coupons.linear_continuations()
            && matches!(value.value_type(), ValueType::Thunk | ValueType::Encode)
            && storage::private_reply(value)?.is_some())
    }

    async fn execute_apply(&self, input: &Value) -> Result<Value, Error> {
        let mut attempted = BTreeSet::new();
        fixscheduler::kernel::apply_with_fallback(
            input,
            &mut |advice| self.on_advice(advice),
            |required| {
                Ok(required <= worker::memory_capacity()?
                    && storage::resident_continuation_budget(input)?.is_some())
            },
            async |required| {
                let cluster = self.cluster().await?;
                for worker in cluster.workers_with_memory(required) {
                    if attempted.insert(worker)
                        && let Ok(Some(coupon)) = cluster.execute(worker, 2, input, None).await
                    {
                        return Ok(Some(coupon));
                    }
                }
                Ok(None)
            },
        )
        .await
    }

    pub(crate) async fn drain_durable_applies(&self) -> Result<(), Error> {
        while let Some((key, input)) =
            core::future::poll_fn(|context| self.coupons.next_durable_apply(context)).await
        {
            let mut obligation = DurableApply {
                policy: self.coupons,
                key,
                retry: Some(input),
            };
            match self.execute_apply(obligation.retry.as_ref().unwrap()).await {
                Ok(coupon) => match storage::persist_hint(&coupon) {
                    Ok(_) | Err(Error::OutOfBounds) => {}
                    Err(error) => return Err(error),
                },
                Err(Error::MemoryUnavailable) => {
                    let _ = fixscheduler::io::log(
                        "canonicalization advice could not reserve memory for replay and retained the local result",
                    );
                }
                Err(error) => return Err(error),
            }
            obligation.retry = None;
        }
        Ok(())
    }
}

/// Locality and output estimates for one request in the current scheduling round.
#[derive(Default)]
pub struct Job {
    pub dependencies: BTreeSet<Node>,
    pub present: BTreeMap<usize, u64>,
    pub cached: BTreeSet<usize>,
    pub output_bytes: u64,
    pub memory_bytes: Option<u64>,
    pub parallel: u64,
    missing_backing: BTreeMap<[u8; 32], u64>,
    require_resident_operand: bool,
    require_local: bool,
    in_flight: bool,
}

fn unsigned(value: &Value) -> Result<Option<u64>, Error> {
    if value.value_type() == ValueType::Object
        && value.data_type()? == DataType::Blob
        && value.len()? == 8
    {
        value.read_u64().map(Some)
    } else {
        Ok(None)
    }
}

fn resident_budget(request: &Node, local: &Worker) -> Result<Option<u64>, Error> {
    if local.parallelism == 0 || !request.is_application()? {
        return Ok(None);
    }
    Ok(
        storage::resident_continuation_budget(request.input())?.filter(|&budget| {
            local
                .memory_capacity_bytes
                .is_none_or(|capacity| budget <= capacity)
        }),
    )
}

fn eligible(job: &Job, index: usize, worker: &Worker) -> bool {
    worker.parallelism > 0
        && (!job.require_local || index == 0)
        && (!job.require_resident_operand || job.present.contains_key(&index))
        && match (job.memory_bytes, worker.memory_capacity_bytes) {
            (Some(required), Some(available)) => required <= available,
            _ => true,
        }
}

fn available(job: &Job, index: usize, worker: &Worker) -> bool {
    eligible(job, index, worker)
        && match (job.memory_bytes, worker.memory_bytes) {
            (Some(required), Some(available)) => required <= available,
            _ => true,
        }
}

pub fn candidate(job: &Job, index: usize, workers: &[Worker]) -> bool {
    let worker = &workers[index];
    eligible(job, index, worker)
        && (available(job, index, worker)
            || (!workers
                .iter()
                .enumerate()
                .any(|(index, worker)| available(job, index, worker))
                && !workers.iter().enumerate().any(|(index, other)| {
                    eligible(job, index, other)
                        && other.memory_capacity_bytes > worker.memory_capacity_bytes
                })))
}

/// Assign dependencies before parents, preferring cached results and then resident bytes.
pub fn assign(
    root: &Node,
    jobs: &BTreeMap<Node, Job>,
    workers: &[Worker],
    assignments: &mut BTreeMap<Node, (usize, u64)>,
) -> Result<(), Node> {
    let mut pending = vec![(root.clone(), false)];
    let mut seen = BTreeSet::new();
    while let Some((request, visited)) = pending.pop() {
        let job = &jobs[&request];
        if !visited {
            if seen.insert(request.clone()) {
                pending.push((request, true));
                pending.extend(
                    job.dependencies
                        .iter()
                        .rev()
                        .map(|child| (child.clone(), false)),
                );
            }
            continue;
        }
        if job.in_flight {
            continue;
        }
        if !(request.is_eval()
            || request.is_apply()
            || request.is_think()
            || request.is_select()
            || request.code() == 3)
        {
            continue;
        }
        if let Some(worker) = job
            .cached
            .iter()
            .find(|worker| workers[**worker].parallelism > 0)
        {
            assignments.insert(request, (*worker, 0));
            continue;
        }
        if (request.code() == 3
            || (request.is_eval() && request.input().value_type() == ValueType::Encode))
            && job.missing_backing.is_empty()
            && job.dependencies.len() == 1
            && let Some(choice) = assignments.get(job.dependencies.first().unwrap()).copied()
            && candidate(job, choice.0, workers)
        {
            assignments.insert(request, choice);
            continue;
        }
        let mut present = job.present.clone();
        for child in &job.dependencies {
            let output = jobs[child].output_bytes;
            if let Some(&(worker, _)) = assignments.get(child) {
                let bytes = present.entry(worker).or_default();
                *bytes = bytes.saturating_add(output);
            } else {
                for &worker in &jobs[child].cached {
                    if workers[worker].parallelism > 0 {
                        let bytes = present.entry(worker).or_default();
                        *bytes = bytes.saturating_add(output);
                    }
                }
            }
        }
        let local = present.get(&0).copied().unwrap_or(0);
        let parallelism = |worker: usize| {
            let capacity = u64::from(workers[worker].parallelism);
            if job.parallel == 0 {
                capacity
            } else {
                capacity.min(job.parallel)
            }
        };
        let choice = present
            .iter()
            .filter(|(worker, _)| candidate(job, **worker, workers))
            .max_by_key(|(worker, bytes)| {
                (
                    **bytes,
                    parallelism(**worker),
                    **worker == 0,
                    core::cmp::Reverse(**worker),
                )
            })
            .map_or_else(
                || {
                    let worker = if job.parallel == 0 {
                        (0..workers.len()).find(|&worker| candidate(job, worker, workers))
                    } else {
                        (0..workers.len())
                            .filter(|&worker| candidate(job, worker, workers))
                            .max_by_key(|worker| {
                                (
                                    parallelism(*worker),
                                    *worker == 0,
                                    core::cmp::Reverse(*worker),
                                )
                            })
                    };
                    worker.map(|worker| (worker, 0))
                },
                |(&worker, &bytes)| {
                    Some((
                        worker,
                        if worker == 0 {
                            local
                        } else {
                            bytes.saturating_sub(local)
                        },
                    ))
                },
            );
        let Some(choice) = choice else {
            return Err(request);
        };
        assignments.insert(request, choice);
    }
    Ok(())
}

fn output_size(
    request: &Node,
    jobs: &BTreeMap<Node, Job>,
    sizes: &mut BTreeMap<Node, u64>,
) -> Result<u64, Error> {
    if let Some(size) = sizes.get(request) {
        return Ok(*size);
    }
    let job = &jobs[request];
    sizes.insert(request.clone(), job.output_bytes);
    let mut children = 0u64;
    let mut largest = 1u64;
    for child in &job.dependencies {
        let size = output_size(child, jobs, sizes)?;
        children = children.saturating_add(size);
        largest = largest.max(size);
    }
    let input = request.input();
    let size = if job.cached.contains(&0) || job.output_bytes != 1 {
        job.output_bytes
    } else if request.is_eval()
        && input.value_type() == ValueType::Encode
        && input.is_strict()?
        && let Some(size) = job.missing_backing.values().max()
    {
        *size
    } else if matches!(input.value_type(), ValueType::Thunk | ValueType::Encode)
        && input.unsound_thunk_type()? == ThunkType::Identification
    {
        storage::byte_size(input)?
    } else if request.is_eval() {
        if input.value_type() == ValueType::Encode {
            largest
        } else {
            storage::byte_size(input)?.saturating_add(children)
        }
    } else if request.code() == 3 {
        largest
    } else {
        job.output_bytes
    };
    sizes.insert(request.clone(), size);
    Ok(size)
}

impl<'a> OnePass<'a> {
    /// Use the supplied graph for local dependency evaluation.
    pub(crate) fn new(graph: &'a Graph, coupons: &'a dyn CouponPolicy) -> Result<Self, Error> {
        Ok(Self {
            graph,
            parallel: Parallel::new(graph)?,
            coupons,
            advice: RefCell::default(),
            sketch: RefCell::new(None),
            placed_locally: RefCell::default(),
        })
    }

    pub(crate) fn retain(
        &self,
        operation: u64,
        input: &Value,
        coupon: &Coupon,
    ) -> Result<(), Error> {
        self.coupons.retain(operation, input, coupon)
    }

    pub(crate) async fn cluster(&self) -> Result<alloc::rc::Rc<Cluster>, Error> {
        self.parallel.cluster().await
    }

    /// Connect to configured remotes and report local and remote worker information.
    pub async fn information(&self) -> Result<Vec<Worker>, Error> {
        let cluster = self.cluster().await?;
        Self::worker_information(&cluster)
    }

    pub(crate) fn worker_information(cluster: &Cluster) -> Result<Vec<Worker>, Error> {
        let mut workers = vec![Worker::local(
            fixscheduler::kernel::worker::count()?.try_into()?,
            fixscheduler::kernel::worker::available_memory()?,
            fixscheduler::kernel::worker::memory_capacity()?,
        )];
        workers.extend(cluster.information());
        Ok(workers)
    }

    /// Dispatch assigned subgraphs in locality order, stopping traversal at remote roots.
    /// Local work and failed delegations use Parallel's evaluator.
    pub async fn dispatch(
        &self,
        request: &Node,
        jobs: &BTreeMap<Node, Job>,
        workers: &[Worker],
        assignments: &BTreeMap<Node, (usize, u64)>,
        receive: &impl Fn(&Node, &Value) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let root = request;
        let mut pending = vec![root.clone()];
        let mut seen = BTreeSet::new();
        let mut remote = Vec::new();
        let mut local = Vec::new();
        while let Some(request) = pending.pop() {
            if !seen.insert(request.clone()) {
                continue;
            }
            match assignments.get(&request) {
                Some(&(worker, score)) if worker != 0 => {
                    remote.push((score, worker, request));
                }
                _ => {
                    if let Some(&(0, score)) = assignments.get(&request) {
                        local.push((score, request.clone()));
                    }
                    pending.extend(jobs[&request].dependencies.iter().cloned());
                }
            }
        }
        local.sort_by_key(|(score, _)| core::cmp::Reverse(*score));
        for (_, child) in local {
            if &child != root && matches!(self.graph.claim(&child)?, Claim::Owned) {
                self.placed_locally.borrow_mut().insert(child.clone());
                self.graph.offer(child)?;
            }
        }
        remote.sort_by_key(|(score, ..)| core::cmp::Reverse(*score));
        let mut by_worker: BTreeMap<_, Vec<Node>> = BTreeMap::new();
        for (_, worker, request) in remote {
            by_worker.entry(worker).or_default().push(request);
        }
        type Transfer<'a> = Pin<Box<dyn Future<Output = Result<(), Error>> + 'a>>;
        let mut transfers: Vec<Transfer<'_>> = Vec::new();
        for (worker, requests) in by_worker {
            let slots = requests.len().min(
                (workers[worker].parallelism as usize)
                    .saturating_mul(2)
                    .max(1),
            );
            let pending = Rc::new(RefCell::new(requests.into_iter()));
            let active = Rc::new(Cell::new(slots));
            let cluster = self.cluster().await?;
            let destination = &workers[worker];
            for _ in 0..slots {
                let pending = pending.clone();
                let active = active.clone();
                let cluster = cluster.clone();
                transfers.push(Box::pin(async move {
                    loop {
                        let request = pending.borrow_mut().next();
                        let Some(request) = request else {
                            active.set(active.get() - 1);
                            if active.get() == 0 {
                                cluster.report_final_progress(worker).await;
                            }
                            return Ok(());
                        };
                        let reservation = if &request == root {
                            None
                        } else {
                            let Some(owner) = self.graph.reserve(&request)? else {
                                continue;
                            };
                            Some(owner)
                        };
                        let mut names = Vec::new();
                        if let Ok(inventory) = storage::inventory(request.input()) {
                            names.extend(inventory.required.into_iter().filter_map(|(name, _)| {
                                destination.has_backing(&name).then_some(name)
                            }));
                            names.sort_unstable();
                        }
                        let inventory = if names.is_empty() {
                            None
                        } else {
                            Some(fixscheduler::shell::capture(fixwasm::Blob::create(
                                names.as_flattened(),
                            ))?)
                        };
                        let result = cluster
                            .execute(worker, request.code(), request.input(), inventory.as_ref())
                            .await;
                        let coupon = match result {
                            Ok(Some(coupon)) => Some(coupon),
                            failed => {
                                self.retry_delegation(
                                    &cluster,
                                    worker,
                                    &request,
                                    &jobs[&request],
                                    failed,
                                )
                                .await?
                            }
                        };
                        if let Some(coupon) = coupon {
                            receive(&request, &coupon)?;
                            self.graph.complete(&request, &coupon.into())?;
                        } else if reservation.is_some() {
                            self.placed_locally.borrow_mut().insert(request);
                        }
                        drop(reservation);
                    }
                }));
            }
        }
        fixscheduler::executor::task::try_join_all(transfers).await?;
        Ok(())
    }

    async fn retry_delegation(
        &self,
        cluster: &Cluster,
        mut worker: usize,
        request: &Node,
        job: &Job,
        mut result: Result<Option<Value>, Failure>,
    ) -> Result<Option<Value>, Error> {
        let mut failures = Vec::new();
        let mut attempted = BTreeSet::new();
        loop {
            let reason = match result {
                Ok(Some(coupon)) => return Ok(Some(coupon)),
                Ok(None) => alloc::string::String::from("worker disconnected"),
                Err(Failure::Send(error)) => alloc::format!("sending task: {error}"),
                Err(Failure::Receive(error)) => alloc::format!("receiving result: {error}"),
                Err(Failure::Export(message) | Failure::Import(message)) => message,
                Err(Failure::AwaitingResult) => "worker is already awaiting this evaluation".into(),
                Err(error) => alloc::format!("{error:?}"),
            };
            let location = cluster
                .location(worker)
                .unwrap_or_else(|| alloc::format!("worker {worker}"));
            failures.push(alloc::format!("{location}: {reason}"));
            attempted.insert(worker);
            let workers = Self::worker_information(cluster)?;
            if available(job, 0, &workers[0]) {
                return Ok(None);
            }
            let alternatives = || {
                workers.iter().enumerate().skip(1).filter(|(index, other)| {
                    !attempted.contains(index) && eligible(job, *index, other)
                })
            };
            if let Some((next, _)) =
                alternatives().find(|(index, other)| available(job, *index, other))
            {
                worker = next;
            } else if eligible(job, 0, &workers[0]) {
                return Ok(None);
            } else if let Some((next, _)) =
                alternatives().max_by_key(|(_, other)| other.memory_capacity_bytes)
            {
                worker = next;
            } else {
                let application = request
                    .application_description()
                    .ok()
                    .map(|application| alloc::format!(" for {application}"))
                    .unwrap_or_default();
                let reasons = failures.join("; ");
                return Err(self.graph.fail(
                    Error::WrongType,
                    alloc::format!("delegation failed{application}: {reasons}"),
                ));
            }
            result = cluster
                .execute(worker, request.code(), request.input(), None)
                .await;
        }
    }

    /// Ask the evaluator for available dependencies without fetching data or executing application leaves.
    pub fn discover<F: Future<Output = Result<Coupon, Error>>>(
        &self,
        request: &Node,
        workers: &[Worker],
        evaluate: impl Fn() -> F,
    ) -> Result<BTreeMap<Node, Job>, Error> {
        *self.sketch.borrow_mut() = Some(BTreeMap::new());
        let result = {
            let mut future = alloc::boxed::Box::pin(self.get(request, &evaluate));
            future
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
        };
        let mut jobs = self.sketch.borrow_mut().take().unwrap();
        if let Poll::Ready(result) = result {
            result?;
        }
        let mut resident = Vec::new();
        for (request, job) in &mut jobs {
            if self.has_private_definition(request.input())? {
                job.require_local = true;
                resident.push(request.clone());
            } else if let Some(budget) = resident_budget(request, &workers[0])? {
                job.require_local = true;
                job.memory_bytes = Some(budget);
                resident.push(request.clone());
            }
        }
        if !resident.is_empty() {
            let mut parents = BTreeMap::<_, Vec<_>>::new();
            for (node, job) in &jobs {
                for dependency in &job.dependencies {
                    parents
                        .entry(dependency.clone())
                        .or_default()
                        .push(node.clone());
                }
            }
            while let Some(node) = resident.pop() {
                for parent in parents.remove(&node).into_iter().flatten() {
                    let job = jobs.get_mut(&parent).unwrap();
                    if job.require_local {
                        continue;
                    }
                    if parent.is_application()?
                        && let Some(target) = storage::identify(parent.input())?
                        && target.value_type() == ValueType::Object
                        && target.data_type()? == DataType::Tree
                        && target.len()? > 0
                    {
                        job.memory_bytes = unsigned(&child(&target, 0)?)?;
                    }
                    if eligible(job, 0, &workers[0]) {
                        job.require_local = true;
                        resident.push(parent);
                    }
                }
            }
        }
        for (request, job) in &mut jobs {
            if job.in_flight {
                continue;
            }
            job.output_bytes = 1;
            if job.require_local {
                continue;
            }
            let coupon = match self.graph.completed(request)? {
                Some(coupon) => Some(coupon),
                None => collector::claims(request.code(), request.input())?
                    .into_iter()
                    .next()
                    .map(Coupon::from),
            };
            let input = match storage::canonical_value(request.input()) {
                Ok(portable) => portable.raw_handle_bytes()?,
                Err(Error::OutOfBounds) => {
                    job.require_local = true;
                    job.present.insert(0, 0);
                    if coupon.is_some() {
                        job.cached.insert(0);
                    }
                    continue;
                }
                Err(error) => return Err(error),
            };
            for (index, worker) in workers.iter().enumerate().skip(1) {
                if worker.has_result(request.code(), input) {
                    job.cached.insert(index);
                }
            }
            if let Some(coupon) = coupon {
                job.cached.insert(0);
                let result = coupon.result()?;
                job.output_bytes = if result.value_type() == ValueType::Ref {
                    result.raw_handle_bytes()?.len() as u64
                } else {
                    storage::byte_size(&result)?
                };
            } else {
                let operand = if request.is_select() {
                    match storage::identify(request.input())? {
                        Some(arguments) => Some(child(&arguments, 0)?),
                        None => None,
                    }
                } else {
                    None
                };
                let data = operand.as_ref().unwrap_or(request.input());
                let target = storage::identify(data)?;
                let mut root = storage::canonical_value(data)?.raw_handle_bytes()?;
                root[31] &= 0xe0;
                let present = workers
                    .iter()
                    .enumerate()
                    .filter_map(|(index, worker)| {
                        (if index == 0 {
                            target.is_some()
                        } else {
                            worker.has_backing(&root)
                        })
                        .then_some(index)
                    })
                    .collect::<Vec<_>>();
                let inventory = if !present.is_empty() {
                    job.require_resident_operand = operand
                        .as_ref()
                        .is_some_and(|operand| operand.value_type() == ValueType::Ref)
                        && present
                            .iter()
                            .any(|&worker| workers[worker].parallelism > 0);
                    let size = storage::byte_size(target.as_ref().unwrap_or(data))?;
                    for worker in present {
                        job.present.insert(worker, size);
                    }
                    None
                } else {
                    let inventory = storage::inventory(data)?;
                    for (index, worker) in workers.iter().enumerate() {
                        let bytes = inventory
                            .required
                            .iter()
                            .filter(|(name, _)| {
                                if index == 0 {
                                    inventory.local.contains(name)
                                } else {
                                    worker.has_backing(name)
                                }
                            })
                            .fold(0u64, |sum, (_, bytes)| sum.saturating_add(*bytes));
                        if bytes > 0 {
                            job.present.insert(index, bytes);
                        }
                    }
                    Some(inventory)
                };
                for (name, size) in &job.missing_backing {
                    if name != &root
                        && inventory.as_ref().is_none_or(|inventory| {
                            !inventory.required.iter().any(|(known, _)| known == name)
                        })
                    {
                        for (index, worker) in workers.iter().enumerate().skip(1) {
                            if !worker.has_backing(name) {
                                continue;
                            }
                            let bytes = job.present.entry(index).or_default();
                            *bytes = bytes.saturating_add(*size);
                        }
                    }
                }
                if let Some(target) = storage::identify(request.input())? {
                    let read = |name: &[u8]| -> Result<Option<u64>, Error> {
                        let key = storage::canonical_value(&fixscheduler::shell::capture(tree![
                            &target,
                            fixwasm::Blob::create(name)
                        ])?)?;
                        Ok(self.advice.borrow().get(&key.raw_handle_bytes()?).copied())
                    };
                    job.output_bytes = read(b"fix::output-size")?.unwrap_or(1);
                    job.parallel = read(b"fix::parallel")?.unwrap_or(0);
                    if request.is_application()?
                        && target.value_type() == ValueType::Object
                        && target.data_type()? == DataType::Tree
                        && target.len()? > 0
                    {
                        job.memory_bytes = unsigned(&child(&target, 0)?)?;
                    }
                }
            }
        }
        let mut sizes = BTreeMap::new();
        output_size(request, &jobs, &mut sizes)?;
        for (request, size) in sizes {
            jobs.get_mut(&request).unwrap().output_bytes = size;
        }
        Ok(jobs)
    }

    /// Assign the available dependency graph by locality, then delegate selected subgraphs.
    pub async fn schedule<F: Future<Output = Result<Coupon, Error>>>(
        &self,
        request: &Node,
        evaluate: impl Fn() -> F,
    ) -> Result<Coupon, Error> {
        self.schedule_with(request, evaluate, assign, |request, coupon| {
            self.retain(request.code(), request.input(), &coupon.clone().into())
        })
        .await
    }

    pub async fn schedule_with<F: Future<Output = Result<Coupon, Error>>>(
        &self,
        request: &Node,
        evaluate: impl Fn() -> F,
        assign: impl FnOnce(
            &Node,
            &BTreeMap<Node, Job>,
            &[Worker],
            &mut BTreeMap<Node, (usize, u64)>,
        ) -> Result<(), Node>,
        receive: impl Fn(&Node, &Value) -> Result<(), Error>,
    ) -> Result<Coupon, Error> {
        let placed = self.placed_locally.borrow_mut().remove(request);
        if let Some(coupon) = self.graph.completed(request)? {
            return Ok(coupon);
        }
        let execution = self.get(request, &evaluate);
        if placed {
            return execution.await;
        }
        let workers = self.information().await?;
        if workers.iter().skip(1).all(|worker| worker.parallelism == 0) {
            return execution.await;
        }
        if resident_budget(request, &workers[0])?.is_some() {
            return execution.await;
        }
        let jobs = self.discover(request, &workers, &evaluate)?;
        let mut assignments = BTreeMap::new();
        if let Err(failed) = assign(request, &jobs, &workers, &mut assignments) {
            let application = failed
                .application_description()
                .ok()
                .map(|application| alloc::format!(" for {application}"))
                .unwrap_or_default();
            let capacity = workers
                .iter()
                .filter(|worker| worker.parallelism > 0)
                .filter_map(|worker| worker.memory_capacity_bytes)
                .max()
                .unwrap_or(0);
            return Err(self.graph.fail(Error::MemoryUnavailable, alloc::format!(
                "memory admission rejected{application}: no eligible worker (largest advertised capacity {capacity} bytes)"
            )));
        }
        let dispatch = self.dispatch(request, &jobs, &workers, &assignments, &receive);
        if assignments
            .get(request)
            .is_some_and(|(worker, _)| *worker != 0)
        {
            dispatch.await?;
            return execution.await;
        }
        let mut dispatch = core::pin::pin!(dispatch);
        let mut execution = core::pin::pin!(execution);
        let mut dispatched = false;
        let mut result = None;
        core::future::poll_fn(|cx| {
            if !dispatched && let Poll::Ready(sent) = dispatch.as_mut().poll(cx) {
                sent?;
                dispatched = true;
            }
            if result.is_none()
                && let Poll::Ready(value) = execution.as_mut().poll(cx)
            {
                result = Some(value?);
            }
            if dispatched && let Some(value) = result.take() {
                return Poll::Ready(Ok(value));
            }
            Poll::Pending
        })
        .await
    }
    /// Discover dependencies without fetching or running leaves; use Parallel when executing.
    pub async fn get<F: Future<Output = Result<Coupon, Error>>>(
        &self,
        request: &Node,
        evaluate: impl Fn() -> F,
    ) -> Result<Coupon, Error> {
        if self.sketch.borrow().is_none() {
            if let Some(coupon) = self.graph.completed(request)? {
                return Ok(coupon);
            }
            if let Some(coupon) = collector::claims(request.code(), request.input())?
                .into_iter()
                .next()
            {
                fixscheduler::kernel::cached(request.code(), request.input())?;
                let coupon = Coupon::from(coupon);
                self.graph.complete(request, &coupon)?;
                return Ok(coupon);
            }
            if request.is_force() && self.graph.current().is_some_and(|parent| parent.is_force()) {
                if matches!(self.graph.claim(request)?, Claim::Owned) {
                    self.placed_locally.borrow_mut().insert(request.clone());
                    self.graph.offer(request.clone())?;
                }
                return self.graph.wait(request).await;
            }
            if self.graph.current().is_some_and(|parent| {
                request.is_apply() || request.is_select() || (request.is_eval() && parent.is_eval())
            }) {
                return self.graph.defer(request).await;
            }
            return self.graph.evaluate(request, evaluate()).await;
        }
        let in_flight = self.graph.scheduled_elsewhere(request);
        let inserted = {
            let mut sketch = self.sketch.borrow_mut();
            let jobs = sketch.as_mut().unwrap();
            if let Some(parent) = self.graph.current().as_ref() {
                jobs.get_mut(parent)
                    .unwrap()
                    .dependencies
                    .insert(request.clone());
            }
            if jobs.contains_key(request) {
                false
            } else {
                jobs.insert(
                    request.clone(),
                    Job {
                        in_flight,
                        ..Job::default()
                    },
                );
                true
            }
        };
        let mut result = match self.graph.completed(request)? {
            Some(coupon) => Some(coupon),
            None => collector::claims(request.code(), request.input())?
                .into_iter()
                .next()
                .map(Coupon::from),
        };
        if result.is_none()
            && inserted
            && !in_flight
            && !(request.is_apply() || request.is_select())
        {
            result = Some(self.graph.within(request, evaluate()).await?);
        }
        if let Some(coupon) = &result {
            self.graph.complete(request, coupon)?;
            let mut sketch = self.sketch.borrow_mut();
            let jobs = sketch.as_mut().unwrap();
            jobs.get_mut(request).unwrap().dependencies.clear();
            if request.is_eval()
                && request.input().is_value()?
                && let Some(parent) = self.graph.current().as_ref()
            {
                jobs.get_mut(parent).unwrap().dependencies.remove(request);
            }
        }
        match result {
            Some(value) => Ok(value),
            None => core::future::pending().await,
        }
    }
}

/// Run this scheduler and return its result.
pub fn run(combination: &fixwasm::Handle<fixwasm::Object<fixwasm::Tree>>) -> Result<Value, Error> {
    use fixscheduler::{executor, kernel::worker};
    let graph = Graph::default();
    let io = fixscheduler::io::Io;
    let policy = OnePass::new(&graph, &())?;
    let result = executor::run(combination, &policy, &graph, &io)?;
    worker::finish(&result)?;
    Ok(result)
}
