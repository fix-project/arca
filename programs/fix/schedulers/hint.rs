use crate::onepass::{self, CouponPolicy, Job, advice_subject, candidate};
use crate::parallel::Parallel;
use alloc::{
    collections::{BTreeMap, BTreeSet},
    vec,
    vec::Vec,
};
use core::{
    cell::RefCell,
    task::{Context, Poll, Waker},
};
use fixscheduler::collector::{self, Coupon, Exchange};
use fixscheduler::executor::Graph;
use fixscheduler::executor::graph::Node;
use fixscheduler::{
    executor::Scheduler,
    kernel::{Advice, worker},
    remote::Worker,
    shell::{AsValue, DataType, Value, ValueType, capture, child},
    storage,
};
use fixwasm::Error;

enum Retention {
    Pending(Vec<Value>),
    Requested(Value),
}

#[derive(Default)]
pub struct CanonicalizationHints {
    observe_advice: Option<fn(&Advice)>,
    retention: RefCell<BTreeMap<[u8; 32], Retention>>,
    durable_applies: RefCell<DurableApplies>,
}

#[derive(Default)]
struct DurableApplies {
    queued: BTreeMap<[u8; 32], Value>,
    requested: BTreeSet<[u8; 32]>,
    active: usize,
    waiters: Vec<Waker>,
}

impl CanonicalizationHints {
    fn persist(&self, coupon: &Value, public_input: &Value) -> Result<(), Error> {
        match storage::persist_hint(coupon) {
            Ok(_) => return Ok(()),
            Err(Error::OutOfBounds) => {}
            Err(error) => return Err(error),
        }
        let claim = collector::claim(coupon)?;
        let input = child(&claim, 1)?;
        match child(&claim, 0)?.read_u64()? {
            2 => {
                storage::cache(coupon)?;
                let name = public_input.raw_handle_bytes()?;
                let mut durable = self.durable_applies.borrow_mut();
                if durable.requested.insert(name) {
                    durable.queued.insert(name, public_input.clone());
                }
                Ok(())
            }
            1 if input.value_type() == ValueType::Encode => {
                let thunk = storage::thunk(&input)?;
                let Some((replay, witness)) = storage::application_recovery(&thunk)? else {
                    return self.keep_local(coupon);
                };
                let portable = if input.is_strict()? {
                    capture(replay.strict())?
                } else {
                    capture(replay.shallow())?
                };
                let equivalent = collector::exchange(
                    Exchange::Congruence,
                    &portable,
                    &input,
                    &[collector::coupon(witness)?],
                )?;
                let reverse = collector::exchange(
                    Exchange::Symmetry,
                    &input,
                    &portable,
                    &[collector::coupon(equivalent)?],
                )?;
                let result = child(&claim, 2)?;
                let portable = collector::exchange(
                    Exchange::EvalEq,
                    &portable,
                    &result,
                    &[
                        collector::coupon(coupon.clone())?,
                        collector::coupon(reverse)?,
                    ],
                )?;
                match storage::persist_hint(&portable) {
                    Err(Error::OutOfBounds) => self.keep_local(coupon),
                    result => result.map(drop),
                }
            }
            _ => self.keep_local(coupon),
        }
    }

    fn keep_local(&self, coupon: &Value) -> Result<(), Error> {
        self.report_unavailable();
        storage::cache(coupon).map(drop)
    }

    fn report_unavailable(&self) {
        let _ = fixscheduler::io::log("canonicalization advice could only retain a local result");
    }

    fn retention_key(&self, input: &Value) -> Result<[u8; 32], Error> {
        if input.value_type() == ValueType::Encode
            && let Some((replay, _)) = storage::application_recovery(input)?
        {
            return subject_key(&replay);
        }
        subject_key(input)
    }
}

fn subject_key(value: &Value) -> Result<[u8; 32], Error> {
    let mut key = value.raw_handle_bytes()?;
    key[31] = (key[31] & 0xe0) | 0x10;
    Ok(key)
}

impl CouponPolicy for CanonicalizationHints {
    fn linear_continuations(&self) -> bool {
        true
    }

    fn next_durable_apply(&self, context: &mut Context<'_>) -> Poll<Option<([u8; 32], Value)>> {
        let mut durable = self.durable_applies.borrow_mut();
        if let Some(request) = durable.queued.pop_first() {
            durable.active += 1;
            Poll::Ready(Some(request))
        } else if durable.active == 0 {
            Poll::Ready(None)
        } else {
            if !durable
                .waiters
                .iter()
                .any(|waker| waker.will_wake(context.waker()))
            {
                durable.waiters.push(context.waker().clone());
            }
            Poll::Pending
        }
    }

    fn finish_durable_apply(&self, key: [u8; 32], retry: Option<Value>) {
        let mut durable = self.durable_applies.borrow_mut();
        durable.active -= 1;
        if let Some(input) = retry {
            durable.queued.insert(key, input);
        }
        let waiters = core::mem::take(&mut durable.waiters);
        drop(durable);
        for waker in waiters {
            waker.wake();
        }
    }

    fn on_advice(&self, advice: &Advice) -> Result<(), Error> {
        if let Some(observe) = self.observe_advice {
            observe(advice);
        }
        if !advice.key_is(fixwasm::advice::CANONICALIZE)? {
            return Ok(());
        }
        let target = match advice_subject(&advice.target) {
            Ok(Some(target)) => target,
            Ok(None) => return Ok(()),
            Err(Error::OutOfBounds) => {
                self.report_unavailable();
                return Ok(());
            }
            Err(error) => return Err(error),
        };
        let key = subject_key(&target)?;
        if matches!(
            self.retention.borrow().get(&key),
            Some(Retention::Requested(_))
        ) {
            return Ok(());
        }
        let canonical = match storage::canonical_value(&target) {
            Ok(canonical) => canonical,
            Err(Error::OutOfBounds) => {
                self.report_unavailable();
                return Ok(());
            }
            Err(error) => return Err(error),
        };
        for subject in [target, canonical.clone()] {
            let pending = self.retention.borrow_mut().insert(
                subject_key(&subject)?,
                Retention::Requested(canonical.clone()),
            );
            if let Some(Retention::Pending(coupons)) = pending {
                for coupon in coupons {
                    self.persist(&coupon, &canonical)?;
                }
            }
        }
        Ok(())
    }

    fn retain(&self, operation: u64, input: &Value, coupon: &Coupon) -> Result<(), Error> {
        if !onepass::saved(operation, input)? {
            return Ok(());
        }
        let key = self.retention_key(input)?;
        let coupon = coupon.force()?;
        let mut hints = self.retention.borrow_mut();
        match hints
            .entry(key)
            .or_insert_with(|| Retention::Pending(Vec::new()))
        {
            Retention::Requested(public_input) => return self.persist(&coupon, public_input),
            Retention::Pending(coupons) => coupons.push(coupon.clone()),
        }
        drop(hints);
        storage::cache(&coupon).map(drop)
    }
}

pub type Placement = fn(
    &Node,
    &BTreeMap<Node, Job>,
    &[Worker],
    &mut BTreeMap<Node, (usize, u64)>,
) -> Result<(), Node>;

pub struct Hint<'a> {
    graph: &'a Graph,
    onepass: onepass::OnePass<'a>,
    memoize_by_rate: Option<fn(u64, u64) -> bool>,
    placement: Placement,
}

impl Scheduler for Hint<'_> {
    fn complete(&self, result: &Value) -> Result<(), Error> {
        if self.memoize_by_rate.is_none() {
            storage::persist_completion(result)?;
        }
        Ok(())
    }

    /// Resolve eval using this scheduler's evaluation and placement choices.
    async fn eval(&self, input: &Value) -> Result<Coupon, Error> {
        self.evaluate(&Node::eval(input)?).await
    }

    async fn think(&self, input: &Value) -> Result<Coupon, Error> {
        self.evaluate(&Node::think(input)?).await
    }

    async fn force(&self, input: &Value) -> Result<Coupon, Error> {
        self.evaluate(&Node::force(input)?).await
    }

    async fn apply(&self, input: Value) -> Result<Coupon, Error> {
        self.evaluate(&Node::apply(&input)?).await
    }

    async fn select(&self, input: &Value) -> Result<Coupon, Error> {
        self.evaluate(&Node::select(input)?).await
    }

    async fn apply_coupon(&self, input: &Value) -> Result<Value, Error> {
        self.onepass.apply_coupon(input).await
    }

    fn linear_continuations(&self) -> bool {
        self.onepass.linear_continuations()
    }

    async fn finish_private_step(&self) -> Result<(), Error> {
        self.onepass.finish_private_step().await
    }

    /// Retrieve data using the composed scheduler's source order.
    async fn load(&self, value: &Value) -> Result<Value, Error> {
        self.onepass.load(value).await
    }
    fn discovering(&self) -> bool {
        self.onepass.discovering()
    }

    /// Forward advisory notifications to the composed scheduler.
    fn on_advice(&self, advice: &Advice) -> Result<(), Error> {
        self.onepass.on_advice(advice)
    }
}

/// Start with OnePass, reconsider parents around their children, then distribute excess local work.
pub fn assign(
    root: &Node,
    jobs: &BTreeMap<Node, Job>,
    workers: &[Worker],
    assignments: &mut BTreeMap<Node, (usize, u64)>,
) -> Result<(), Node> {
    onepass::assign(root, jobs, workers, assignments)?;
    pull_back_outputs(root, jobs, workers, assignments);
    spread_independent(root, jobs, workers, assignments);
    Ok(())
}

/// Pull back expensive outputs; after visiting children, reconsider a parent's destination and score.
pub fn pull_back_outputs(
    root: &Node,
    jobs: &BTreeMap<Node, Job>,
    workers: &[Worker],
    assignments: &mut BTreeMap<Node, (usize, u64)>,
) {
    let mut pending = vec![(root.clone(), false)];
    let mut seen = BTreeSet::new();
    while let Some((request, visited)) = pending.pop() {
        let job = &jobs[&request];
        let Some(&(worker, score)) = assignments.get(&request) else {
            if seen.insert(request) {
                pending.extend(job.dependencies.iter().map(|child| (child.clone(), false)));
            }
            continue;
        };
        if !visited {
            if !seen.insert(request.clone()) {
                continue;
            }
            let remote_parallelism = job.parallel.min(u64::from(workers[worker].parallelism));
            let local_parallelism = job.parallel.min(u64::from(workers[0].parallelism));
            if worker != 0 && remote_parallelism <= local_parallelism && candidate(job, 0, workers)
            {
                if job.cached.contains(&0) {
                    assignments.insert(request.clone(), (0, job.output_bytes));
                } else if job.cached.is_empty() && score <= job.output_bytes {
                    assignments.insert(request.clone(), (0, job.output_bytes - score));
                }
            }
            if assignments[&request].0 == 0 {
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
        let tree = request.is_eval()
            && request.input().value_type() == ValueType::Object
            && request.input().data_type().ok() == Some(DataType::Tree);
        let undo = score
            == if tree {
                64 * job.dependencies.len() as u64
            } else {
                0
            };
        if undo {
            let choice = if job.dependencies.len() == 1 {
                let child = job.dependencies.first().unwrap();
                assignments.get(child).copied().or_else(|| {
                    if jobs[child].cached.contains(&0) {
                        None
                    } else {
                        jobs[child]
                            .cached
                            .iter()
                            .find(|worker| workers[**worker].parallelism > 0)
                            .map(|worker| (*worker, 0))
                    }
                })
            } else {
                let mut choices = job
                    .dependencies
                    .iter()
                    .filter_map(|child| assignments.get(child));
                choices.next().and_then(|&(worker, _)| {
                    choices
                        .all(|(other, _)| *other == worker)
                        .then_some((worker, 0))
                })
            };
            if let Some((worker, score)) = choice
                && candidate(job, worker, workers)
            {
                assignments.insert(request, (worker, score));
            }
        } else if candidate(job, 0, workers) {
            let score = job
                .dependencies
                .iter()
                .filter_map(|child| assignments.get(child))
                .filter(|(worker, _)| *worker == 0)
                .fold(score, |sum, (_, score)| sum.saturating_add(*score));
            assignments.insert(request, (0, score));
        }
    }
}

/// Retain twice the local parallelism and send lower-locality siblings round-robin to a sufficient remote prefix.
pub fn spread_independent(
    root: &Node,
    jobs: &BTreeMap<Node, Job>,
    workers: &[Worker],
    assignments: &mut BTreeMap<Node, (usize, u64)>,
) {
    let remotes: Vec<_> = (1..workers.len())
        .filter(|worker| workers[*worker].parallelism > 0)
        .collect();
    if remotes.is_empty() {
        return;
    }
    let local_jobs = workers[0].parallelism as usize * 2;
    let mut pending = vec![root.clone()];
    let mut seen = BTreeSet::new();
    while let Some(request) = pending.pop() {
        if !seen.insert(request.clone())
            || assignments
                .get(&request)
                .is_some_and(|(worker, _)| *worker != 0)
        {
            continue;
        }
        let dependencies = &jobs[&request].dependencies;
        if dependencies.len() >= local_jobs {
            let mut local: Vec<_> = dependencies
                .iter()
                .filter_map(|child| {
                    assignments
                        .get(child)
                        .filter(|(worker, _)| *worker == 0)
                        .map(|(_, score)| (*score, child))
                })
                .collect();
            local.sort_by_key(|(score, _)| *score);
            let mut assigned = local.len();
            let mut capacity = workers[0].parallelism as usize;
            let mut count = 0;
            while count < remotes.len() {
                capacity += workers[remotes[count]].parallelism as usize;
                count += 1;
                if capacity > assigned {
                    break;
                }
            }
            let mut next = 0;
            for (score, child) in local {
                if assigned <= local_jobs {
                    break;
                }
                if let Some(offset) = (0..count).find(|offset| {
                    candidate(&jobs[child], remotes[(next + offset) % count], workers)
                }) {
                    let index = (next + offset) % count;
                    assignments.insert(child.clone(), (remotes[index], score));
                    assigned -= 1;
                    next = (index + 1) % count;
                }
            }
        }
        pending.extend(dependencies.iter().rev().cloned());
    }
}

impl<'a> Hint<'a> {
    pub fn new(graph: &'a Graph, hints: &'a CanonicalizationHints) -> Result<Self, Error> {
        Self::with_options(graph, hints, None, assign)
    }

    fn with_options(
        graph: &'a Graph,
        hints: &'a CanonicalizationHints,
        memoize_by_rate: Option<fn(u64, u64) -> bool>,
        placement: Placement,
    ) -> Result<Self, Error> {
        Ok(Self {
            graph,
            onepass: onepass::OnePass::new(
                graph,
                if memoize_by_rate.is_none() {
                    hints
                } else {
                    &()
                },
            )?,
            memoize_by_rate,
            placement,
        })
    }

    pub fn finish(&self, result: &Value, io: &fixscheduler::io::Io) -> Result<(), Error> {
        fixscheduler::executor::block_on(self.onepass.drain_durable_applies(), io)??;
        worker::finish(result)
    }

    pub async fn placements(
        &self,
        inputs: &[Value],
    ) -> Result<Option<(alloc::rc::Rc<fixscheduler::remote::Cluster>, Vec<usize>)>, Error> {
        let (cluster, workers) = self.workers().await?;
        if workers.iter().skip(1).all(|worker| worker.parallelism == 0) {
            return Ok(None);
        }
        let mut placements = Vec::with_capacity(inputs.len());
        for input in inputs {
            let node = Node::eval(input)?;
            let jobs = self
                .onepass
                .discover(&node, &workers, || self.compute(&node))?;
            let mut assignments = BTreeMap::new();
            let worker = if (self.placement)(&node, &jobs, &workers, &mut assignments).is_ok() {
                assignments.get(&node).map_or(0, |&(worker, _)| worker)
            } else {
                0
            };
            placements.push(worker);
        }
        Ok(placements
            .iter()
            .any(|&worker| worker != 0)
            .then_some((cluster, placements)))
    }

    pub async fn workers(
        &self,
    ) -> Result<
        (
            alloc::rc::Rc<fixscheduler::remote::Cluster>,
            Vec<fixscheduler::remote::Worker>,
        ),
        Error,
    > {
        let cluster = self.onepass.cluster().await?;
        let workers = onepass::OnePass::worker_information(&cluster)?;
        Ok((cluster, workers))
    }

    async fn evaluate(&self, node: &Node) -> Result<Coupon, Error> {
        if self.graph.current().is_none() {
            let result = self
                .onepass
                .schedule_with(
                    node,
                    || self.compute(node),
                    self.placement,
                    |request, coupon| {
                        self.onepass
                            .retain(request.code(), request.input(), &coupon.clone().into())
                    },
                )
                .await?;
            self.onepass.drain_durable_applies().await?;
            Ok(result)
        } else {
            self.onepass.get(node, || self.compute(node)).await
        }
    }

    async fn compute(&self, node: &Node) -> Result<Coupon, Error> {
        let discover = self.discovering();
        let measurement = match self.memoize_by_rate {
            Some(memoize) if !discover => Some((memoize, worker::monotonic_nanos()?)),
            _ => None,
        };
        let input = node.input();
        let retain = &mut |_: &Coupon| Ok(());
        let coupon = match node.code() {
            1 => Parallel::eval_using(self, input, retain).await,
            2 => collector::apply(self, input, retain).await,
            3 => collector::force(self, input, retain).await,
            4 => collector::think(self, input, retain).await,
            5 => collector::select(self, input, retain).await,
            _ => unreachable!(),
        }?;
        if !discover {
            self.onepass.retain(node.code(), input, &coupon)?;
            let persist = match measurement {
                Some((memoize, start)) => {
                    let elapsed = worker::monotonic_nanos()?.saturating_sub(start);
                    memoize(storage::byte_size(&coupon.result()?)?, elapsed)
                }
                None => false,
            };
            if persist {
                match storage::persist_hint(&coupon.force()?) {
                    Ok(_) | Err(Error::OutOfBounds) => {}
                    Err(error) => return Err(error),
                }
            }
        }
        Ok(coupon)
    }
}

pub fn run(combination: &fixwasm::Handle<fixwasm::Object<fixwasm::Tree>>) -> Result<Value, Error> {
    run_with(combination, None)
}

pub fn run_with(
    combination: &fixwasm::Handle<fixwasm::Object<fixwasm::Tree>>,
    memoize_by_rate: Option<fn(u64, u64) -> bool>,
) -> Result<Value, Error> {
    run_with_placement(combination, memoize_by_rate, assign, None)
}

pub fn run_with_placement(
    combination: &fixwasm::Handle<fixwasm::Object<fixwasm::Tree>>,
    memoize_by_rate: Option<fn(u64, u64) -> bool>,
    placement: Placement,
    observe_advice: Option<fn(&Advice)>,
) -> Result<Value, Error> {
    let graph = Graph::default();
    let io = fixscheduler::io::Io;
    let hints = CanonicalizationHints {
        observe_advice,
        ..Default::default()
    };
    let policy = Hint::with_options(&graph, &hints, memoize_by_rate, placement)?;
    let result = fixscheduler::executor::run(combination, &policy, &graph, &io)?;
    policy.finish(&result, &io)?;
    Ok(result)
}
