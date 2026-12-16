pub use super::node::Node;
use super::node::NodeKey;
use crate::collector::Coupon;
use crate::io::{self, EvaluationParent};
use crate::progress::{self, GraphPhase};
use alloc::{
    boxed::Box,
    collections::{BTreeMap, VecDeque},
    rc::{Rc, Weak},
    string::String,
    vec::Vec,
};
use core::cell::RefCell;
use core::{
    fmt::Write,
    future::{Future, poll_fn},
    task::{Poll, Waker},
};
use fixwasm::{Error, Value as _};

const RUNNING: u64 = 1;
const READY: u64 = 2;
const BLOCKED: u64 = 3;

struct State {
    phase: u64,
    evaluation: Option<Rc<EvaluationParent>>,
}

pub enum Claim {
    Owned,
    Done(Coupon),
    Busy,
}

type WakerSlot = RefCell<Option<Waker>>;

#[derive(Clone)]
pub(crate) struct Failure {
    pub code: Error,
    pub detail: Option<Rc<str>>,
}

impl From<Error> for Failure {
    fn from(code: Error) -> Self {
        Self { code, detail: None }
    }
}

#[derive(Default)]
pub struct Graph {
    nodes: RefCell<BTreeMap<Node, State>>,
    ready: RefCell<VecDeque<Node>>,
    completed: RefCell<BTreeMap<NodeKey, Result<Coupon, Failure>>>,
    failures: RefCell<BTreeMap<Node, Failure>>,
    current: RefCell<Option<Node>>,
    executing: RefCell<Option<Node>>,
    wakers: RefCell<BTreeMap<Node, Vec<Weak<WakerSlot>>>>,
}

impl Graph {
    pub fn fail(&self, code: Error, detail: String) -> Error {
        self.propagate(Failure {
            code,
            detail: Some(Rc::from(detail)),
        })
    }

    fn propagate(&self, failure: Failure) -> Error {
        let code = failure.code;
        if failure.detail.is_some()
            && let Some(parent) = self.current().or_else(|| self.executing.borrow().clone())
        {
            self.failures.borrow_mut().insert(parent, failure);
        }
        code
    }

    fn failure(&self, node: &Node, code: Error) -> Failure {
        let failure = self.failures.borrow_mut().remove(node);
        if let Some(failure) = failure.filter(|failure| failure.code == code) {
            return failure;
        }
        let detail = if node.is_apply() {
            node.application_description().ok().map(|application| {
                Rc::from(if code == Error::MemoryUnavailable {
                    alloc::format!("memory admission rejected for {application}")
                } else {
                    alloc::format!(
                        "scheduler request failed: {code:?} while applying {application}"
                    )
                })
            })
        } else {
            None
        }
        .or_else(|| {
            let bytes = node.input().raw_handle_bytes().ok()?;
            let mut input = String::new();
            for byte in bytes {
                let _ = write!(input, "{byte:02x}");
            }
            Some(Rc::from(alloc::format!(
                "scheduler request failed: {code:?} in operation {} on {input}",
                node.code(),
            )))
        });
        Failure { code, detail }
    }

    /// Return the parent established by the active dependency traversal.
    pub fn current(&self) -> Option<Node> {
        self.current.borrow().clone()
    }

    fn poll_state(&self, node: &Node, from: u64, to: u64, phase: GraphPhase) {
        let mut nodes = self.nodes.borrow_mut();
        if let Some(state) = nodes.get_mut(node)
            && state.phase == from
        {
            state.phase = to;
            progress::hold(node, phase);
        }
    }

    /// Establish the dependency parent only while polling the supplied future.
    pub async fn within<T>(&self, node: &Node, evaluate: impl Future<Output = T>) -> T {
        let mut future = Box::pin(evaluate);
        poll_fn(|cx| {
            self.poll_state(node, BLOCKED, RUNNING, GraphPhase::Running);
            let previous = self.current.replace(Some(node.clone()));
            let result = io::with_operation(node.key, || future.as_mut().poll(cx));
            self.current.replace(previous);
            if result.is_pending() {
                self.poll_state(node, RUNNING, BLOCKED, GraphPhase::Blocked);
            }
            result
        })
        .await
    }

    /// Share an inline evaluation, awaiting the existing owner when already claimed.
    pub async fn evaluate(
        &self,
        node: &Node,
        evaluate: impl Future<Output = Result<Coupon, Error>>,
    ) -> Result<Coupon, Error> {
        if let Some(result) = self.completed(node)? {
            self.dependency(node);
            return Ok(result);
        }
        if self.executing.borrow().as_ref() == Some(node) {
            return self.shared(node, evaluate).await;
        }
        match self.claim(node)? {
            Claim::Done(result) => Ok(result),
            Claim::Busy => self.wait(node).await,
            Claim::Owned => {
                let mut owner = Owned {
                    graph: self,
                    node: node.clone(),
                    finished: false,
                };
                let result = self.shared(node, evaluate).await;
                let result = result.map_err(|code| self.failure(node, code));
                self.complete_result(node, &result)?;
                owner.finished = true;
                result.map_err(|failure| self.propagate(failure))
            }
        }
    }

    async fn shared(
        &self,
        node: &Node,
        evaluate: impl Future<Output = Result<Coupon, Error>>,
    ) -> Result<Coupon, Error> {
        let mut completed = Box::pin(self.wait(node));
        let mut evaluating = Box::pin(self.within(node, evaluate));
        poll_fn(|cx| {
            if let Poll::Ready(result) = completed.as_mut().poll(cx) {
                return Poll::Ready(result);
            }
            evaluating.as_mut().poll(cx)
        })
        .await
    }

    /// Submit work without tying its lifetime to any one waiter.
    pub fn submit(&self, node: &Node) -> Result<(), Error> {
        if matches!(
            self.claim_with_state(node, READY, GraphPhase::Pending)?,
            Claim::Owned
        ) {
            self.ready.borrow_mut().push_back(node.clone());
        }
        Ok(())
    }

    /// Submit a dependency and await its shared result.
    pub async fn defer(&self, node: &Node) -> Result<Coupon, Error> {
        self.defer_detailed(node)
            .await
            .map_err(|failure| self.propagate(failure))
    }

    pub(crate) async fn defer_detailed(&self, node: &Node) -> Result<Coupon, Failure> {
        if let Some(result) = self.completed.borrow().get(&node.key).cloned() {
            self.dependency(node);
            return result;
        }
        self.submit(node)?;
        self.wait_detailed(node).await
    }

    /// Own queued work until completion. Dropping this future requeues the operation.
    pub async fn execute(
        &self,
        node: Node,
        policy: &(impl super::Scheduler + ?Sized),
    ) -> Result<(), Error> {
        let mut owner = Owned {
            graph: self,
            node: node.clone(),
            finished: false,
        };
        let evaluation = self
            .nodes
            .borrow()
            .get(&node)
            .and_then(|state| state.evaluation.clone());
        let result = {
            let mut future = Box::pin(node.dispatch(policy));
            poll_fn(|cx| {
                self.poll_state(&node, BLOCKED, RUNNING, GraphPhase::Running);
                let previous = self.executing.replace(Some(node.clone()));
                let result = io::with_evaluation_parent(evaluation.as_ref(), || {
                    io::with_operation(node.key, || future.as_mut().poll(cx))
                });
                self.executing.replace(previous);
                if result.is_pending() {
                    self.poll_state(&node, RUNNING, BLOCKED, GraphPhase::Blocked);
                }
                result
            })
            .await
        };
        let result = result.map_err(|code| self.failure(&node, code));
        self.complete_result(&node, &result)?;
        owner.finished = true;
        Ok(())
    }

    pub fn claim(&self, request: &Node) -> Result<Claim, Error> {
        self.claim_with_state(request, RUNNING, GraphPhase::Running)
    }

    fn dependency_parent(&self, node: &Node) -> Option<Node> {
        self.current()
            .or_else(|| self.executing.borrow().clone())
            .filter(|parent| parent != node)
    }

    fn claim_with_state(
        &self,
        request: &Node,
        state: u64,
        phase: GraphPhase,
    ) -> Result<Claim, Error> {
        if let Some(result) = self.completed(request)? {
            return Ok(Claim::Done(result));
        }
        match self.nodes.borrow_mut().entry(request.clone()) {
            alloc::collections::btree_map::Entry::Occupied(_) => Ok(Claim::Busy),
            alloc::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(State {
                    phase: state,
                    evaluation: io::evaluation_parent(),
                });
                progress::graph(request, phase, self.dependency_parent(request).as_ref());
                Ok(Claim::Owned)
            }
        }
    }

    pub fn completed(&self, request: &Node) -> Result<Option<Coupon>, Error> {
        self.completed
            .borrow()
            .get(&request.key)
            .cloned()
            .transpose()
            .map_err(|failure| self.propagate(failure))
    }

    pub fn scheduled_elsewhere(&self, node: &Node) -> bool {
        self.executing.borrow().as_ref() != Some(node) && self.nodes.borrow().contains_key(node)
    }

    /// Claim delegated work and requeue it locally if the transfer is abandoned.
    pub fn reserve(&self, node: &Node) -> Result<Option<Owned<'_>>, Error> {
        Ok(matches!(self.claim(node)?, Claim::Owned).then(|| Owned {
            graph: self,
            node: node.clone(),
            finished: false,
        }))
    }

    /// Await a previously submitted request, registering the current task's waker.
    pub async fn wait(&self, request: &Node) -> Result<Coupon, Error> {
        self.wait_detailed(request)
            .await
            .map_err(|failure| self.propagate(failure))
    }

    fn dependency(&self, request: &Node) {
        if let Some(parent) = self.dependency_parent(request) {
            progress::graph(request, GraphPhase::Dependency, Some(&parent));
        }
    }

    async fn wait_detailed(&self, request: &Node) -> Result<Coupon, Failure> {
        self.dependency(request);
        let registration = Waiting {
            graph: self,
            node: request.clone(),
            waker: Rc::new(RefCell::new(None)),
        };
        self.wakers
            .borrow_mut()
            .entry(request.clone())
            .or_default()
            .push(Rc::downgrade(&registration.waker));
        poll_fn(|cx| {
            *registration.waker.borrow_mut() = Some(cx.waker().clone());
            match self.completed.borrow().get(&request.key).cloned() {
                Some(result) => Poll::Ready(result),
                None => Poll::Pending,
            }
        })
        .await
    }

    pub fn complete(&self, request: &Node, result: &Coupon) -> Result<(), Error> {
        self.complete_result(request, &Ok(result.clone()))
    }

    fn complete_result(
        &self,
        request: &Node,
        result: &Result<Coupon, Failure>,
    ) -> Result<(), Error> {
        if result.is_ok() {
            self.failures.borrow_mut().remove(request);
        }
        let wakers = self
            .wakers
            .borrow()
            .get(request)
            .cloned()
            .unwrap_or_default();
        if result.is_ok() || wakers.iter().any(|waker| waker.strong_count() != 0) {
            self.completed
                .borrow_mut()
                .entry(request.key)
                .or_insert_with(|| result.clone());
        }
        if self.nodes.borrow_mut().remove(request).is_some() {
            progress::graph(request, GraphPhase::Finished, None);
        }
        if result.is_ok() {
            self.wakers.borrow_mut().remove(request);
        }
        for registration in wakers {
            if let Some(waker) = registration
                .upgrade()
                .and_then(|slot| slot.borrow().clone())
            {
                waker.wake();
            }
        }
        Ok(())
    }

    /// Take a ready operation, acquiring its evaluation ownership.
    pub fn take(&self) -> Result<Option<Node>, Error> {
        while let Some(request) = self.ready.borrow_mut().pop_front() {
            if let Some(state) = self.nodes.borrow_mut().get_mut(&request)
                && state.phase == READY
            {
                state.phase = RUNNING;
                progress::graph(&request, GraphPhase::Running, None);
                return Ok(Some(request));
            }
        }
        Ok(None)
    }

    /// Offer an owned operation for execution.
    pub fn offer(&self, request: Node) -> Result<(), Error> {
        if let Some(state) = self.nodes.borrow_mut().get_mut(&request)
            && state.phase != READY
        {
            state.phase = READY;
            progress::graph(&request, GraphPhase::Pending, None);
            self.ready.borrow_mut().push_back(request);
        }
        Ok(())
    }
}

struct Waiting<'a> {
    graph: &'a Graph,
    node: Node,
    waker: Rc<RefCell<Option<Waker>>>,
}
impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        let mut entries = self.graph.wakers.borrow_mut();
        if let Some(wakers) = entries.get_mut(&self.node) {
            let weak = Rc::downgrade(&self.waker);
            wakers.retain(|entry| !entry.ptr_eq(&weak));
            if wakers.is_empty() {
                entries.remove(&self.node);
                let mut completed = self.graph.completed.borrow_mut();
                if completed.get(&self.node.key).is_some_and(Result::is_err) {
                    completed.remove(&self.node.key);
                }
            }
        }
    }
}

pub struct Owned<'a> {
    graph: &'a Graph,
    node: Node,
    finished: bool,
}
impl Drop for Owned<'_> {
    fn drop(&mut self) {
        if !self.finished {
            self.graph.failures.borrow_mut().remove(&self.node);
            let _ = self.graph.offer(self.node.clone());
        }
    }
}
