extern crate alloc;

use super::{Result, Rules, claim};
use crate::{
    Blob, EncodeView, ExecutionError, Handle, HandleView, ObjectView, Runtime, Storage,
    StorageError, Thunk, ThunkView, Tree,
    arca::{FixOnArca, OwnedExecution, SavedClaims},
    coupon::Exchange,
    storage::repository::RepositoryStorage,
    user_scheduler_driver::Outcome,
};
use alloc::{collections::BTreeSet, string::String, sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicUsize, Ordering};
use kernel::kthread::{self, KCondvar, KMutex};

struct State {
    runtime: Arc<FixOnArca<Arc<RepositoryStorage>>>,
    saved: SavedClaims,
    idle: AtomicUsize,
}

pub(crate) struct Local(Arc<State>);

impl Local {
    pub(crate) fn new(runtime: Arc<FixOnArca<Arc<RepositoryStorage>>>, workers: usize) -> Self {
        Self(Arc::new(State {
            runtime,
            saved: SavedClaims::default(),
            idle: AtomicUsize::new(workers.saturating_sub(1)),
        }))
    }

    pub(crate) fn schedule(
        &self,
        repository: &RepositoryStorage,
        combination: Tree,
    ) -> core::result::Result<Outcome, String> {
        let storage = self.runtime().storage();
        let fields = storage.get_tree(combination).map_err(crate::api::debug)?;
        let [_, _, mode, input] = *fields else {
            return Err("the in-kernel evaluator expects a scheduler operation and input".into());
        };
        let mode = Blob::try_from(mode).map_err(crate::api::debug)?;
        let mode = storage.get_blob(mode).map_err(crate::api::debug)?;
        let operation = match mode.as_ref() {
            b"load" => {
                return Ok(self
                    .load_graph(input)
                    .map_err(|error| error.request(storage, input)));
            }
            b"todo" => return self.todo(repository, input).map(Ok),
            b"eval" => 1,
            b"apply" => 2,
            b"force" => 3,
            b"think" => 4,
            b"select" => 6,
            _ => return Err("unsupported in-kernel scheduler operation".into()),
        };
        let result = if let Some(result) = self.cached(operation, input) {
            Ok(result)
        } else {
            let thunk = || Thunk::try_from(input).map_err(|_| ExecutionError::InvalidApplication);
            let tree = || Tree::try_from(input).map_err(|_| ExecutionError::InvalidApplication);
            match operation {
                1 => self.eval(input),
                2 => tree().and_then(|tree| self.apply(tree)),
                3 => thunk().and_then(|thunk| self.force(thunk)),
                4 => thunk().and_then(|thunk| self.think(thunk)),
                6 => tree().and_then(|tree| self.select(tree)),
                _ => unreachable!(),
            }
        };
        let result = result.map(|result| storage.certificate(operation, input, result).into());
        if let Ok(coupon) = result {
            self.0
                .runtime
                .index_claim(coupon)
                .map_err(crate::api::debug)?;
            if self
                .0
                .runtime
                .preserve_persistence_input(coupon)
                .map_err(crate::api::debug)?
            {
                repository.save(coupon).map_err(crate::api::debug)?;
            }
        }
        Ok(result.map_err(|error| error.request(storage, input)))
    }

    fn load_graph(&self, input: Handle) -> Result<Handle> {
        let storage = self.runtime().storage();
        let mut seen = BTreeSet::new();
        let mut pending = alloc::vec![input];
        while let Some(handle) = pending.pop() {
            let object = handle.object_descriptor();
            if !seen.insert(*object.as_handle().as_bytes()) {
                continue;
            }
            self.load(object.into())?;
            if let ObjectView::Tree(tree) = object.view() {
                pending.extend(
                    storage
                        .get_tree(*tree)?
                        .iter()
                        .skip(usize::from(tree.is_tag()))
                        .copied(),
                );
            }
        }
        Ok(input)
    }

    fn todo(
        &self,
        repository: &RepositoryStorage,
        input: Handle,
    ) -> core::result::Result<Handle, String> {
        let input = Tree::try_from(input).map_err(crate::api::debug)?;
        let fields = repository.get_tree(input).map_err(crate::api::debug)?;
        let [action, value, arguments] = *fields else {
            return Err("the in-kernel evaluator supports recording local Todo metadata".into());
        };
        let action = repository
            .get_blob(Blob::try_from(action).map_err(crate::api::debug)?)
            .map_err(crate::api::debug)?;
        let reference = value.object_descriptor().into_ref();
        let previous = repository
            .get_todo(reference)
            .map_err(crate::api::debug)?
            .unwrap_or_else(|| Tree::empty().into());
        if action.as_ref() == b"list" {
            return Ok(previous);
        }
        if action.as_ref() != b"add" {
            return Err("the in-kernel evaluator does not fetch Todo sources".into());
        }
        let hints = |value| {
            let tree = Tree::try_from(value).map_err(crate::api::debug)?;
            let fields = repository.get_tree(tree).map_err(crate::api::debug)?;
            fields
                .into_vec()
                .into_iter()
                .map(|value| {
                    repository
                        .get_blob(Blob::try_from(value).map_err(crate::api::debug)?)
                        .map_err(crate::api::debug)
                })
                .collect::<core::result::Result<Vec<_>, String>>()
        };
        let mut uris = hints(previous)?;
        uris.extend(hints(arguments)?);
        uris.sort_unstable();
        uris.dedup();
        let entries: Vec<_> = uris
            .iter()
            .map(|uri| repository.add_blob(uri).into())
            .collect();
        let result = repository
            .save(repository.add_tree(&entries).into())
            .map_err(crate::api::debug)?;
        repository
            .set_todo(reference, result)
            .map_err(crate::api::debug)?;
        Ok(result)
    }

    fn cached(&self, operation: u64, input: Handle) -> Option<Handle> {
        let storage = self.runtime().storage();
        let requested = Blob::literal(&operation.to_le_bytes()).unwrap().into();
        self.0
            .runtime
            .cached_claims_in(&[requested, input], &self.0.saved)
            .ok()?
            .into_iter()
            .find_map(|coupon| {
                let [_, result] = claim(storage, coupon, operation).ok()?;
                Some(result)
            })
    }

    fn on_advice(&self, advice: &crate::arca::Advice) {
        if advice.key == b"fix::canonicalize" {
            self.0
                .runtime
                .canonicalize_present(advice.target.object_descriptor().into());
        } else {
            crate::arca::report_advice_log(&advice.key, &advice.payload);
        }
    }

    fn complete(&self, mut execution: OwnedExecution) -> Result<Tree> {
        let runtime = &*self.0.runtime;
        loop {
            match execution {
                OwnedExecution::Complete(value) => {
                    let value = runtime.publish(value.handle())?;
                    return Tree::try_from(value).map_err(|_| StorageError::InvalidValueBit.into());
                }
                OwnedExecution::Advice { event, suspended } => {
                    self.on_advice(&event);
                    drop(event);
                    execution = runtime.resume_owned(suspended)?;
                }
            }
        }
    }

    fn execute(&self, combination: Tree) -> Result<Tree> {
        self.complete(self.0.runtime.observe(combination, false, true, None)?)
    }

    fn admitted<T>(&self, mut attempt: impl FnMut() -> Result<T>) -> Result<T> {
        loop {
            match attempt() {
                Err(ExecutionError::Admission(error)) => {
                    kernel::memory::wait_until_available(error.required)
                        .map_err(ExecutionError::Admission)?;
                }
                result => return result,
            }
        }
    }

    fn prove(
        &self,
        exchange: Exchange,
        left: Thunk,
        right: Thunk,
        coupons: &[Tree],
    ) -> Option<Tree> {
        let runtime = &*self.0.runtime;
        let storage = runtime.storage();
        let witnesses = coupons
            .iter()
            .map(|&coupon| {
                let claim = storage.certificate_claim(coupon).ok()?;
                Some(storage.add_tree(&[coupon.into(), claim.into()]).into())
            })
            .collect::<Option<Vec<_>>>()?;
        runtime.collect(
            storage.add_tree(&[
                Blob::literal(&(exchange as u64).to_le_bytes())
                    .unwrap()
                    .into(),
                left.into(),
                right.into(),
                storage.add_tree(&witnesses).into(),
            ]),
        )
    }

    fn recovery_witness(&self, replay: Thunk, current: Thunk, next: Thunk) -> Option<Tree> {
        let runtime = &*self.0.runtime;
        let storage = runtime.storage();
        let same = |left: Thunk, right: Thunk| Handle::from(left).same_encoding(&right.into());
        if same(replay, current) {
            let thought = storage.certificate(4, current.into(), next.into());
            return self.prove(Exchange::ThunkEq, current, next, &[thought]);
        }
        if let Some((origin, proof)) = runtime.application_recovery(current)
            && same(replay, origin)
        {
            let thought = storage.certificate(4, current.into(), next.into());
            let step = self.prove(Exchange::ThunkEq, current, next, &[thought])?;
            return self.prove(Exchange::Transitivity, replay, next, &[proof, step]);
        }
        let ThunkView::Application(reference) = replay.view() else {
            return None;
        };
        let combination = reference.object_descriptor();
        if !combination.as_handle().is_value()
            || !self
                .cached(2, combination.into())?
                .same_encoding(&next.into())
        {
            return None;
        }
        let thought = storage.certificate(4, replay.into(), next.into());
        self.prove(Exchange::ThunkEq, replay, next, &[thought])
    }

    fn resume(&self, current: Thunk, next: Thunk) -> Result<Option<Handle>> {
        let runtime = &*self.0.runtime;
        let Some((replay, expression)) = runtime.private_replay(next) else {
            return Ok(None);
        };
        let Some(proof) = self.recovery_witness(replay, current, next) else {
            return Ok(None);
        };
        let reply = self.eval(expression)?;
        let evaluated = runtime.storage().certificate(1, expression, reply);
        let coupon = self.admitted(|| {
            runtime
                .think_private_application(next, proof, evaluated, None, None)?
                .map(|execution| self.complete(execution))
                .transpose()
        })?;
        let Some(coupon) = coupon else {
            return Ok(None);
        };
        runtime
            .index_claim(coupon.into())
            .map_err(|_| StorageError::InvalidValueBit)?;
        Ok(Some(claim(runtime.storage(), coupon, 4)?[1]))
    }
}

impl Rules for Local {
    fn runtime(&self) -> &dyn Runtime {
        &*self.0.runtime
    }

    fn eval(&self, input: Handle) -> Result<Handle> {
        if !input.is_value()
            && let Some(value) = self.cached(1, input)
        {
            return Ok(value);
        }
        self.eval_uncached(input)
    }

    fn force(&self, mut current: Thunk) -> Result<Handle> {
        let runtime = &*self.0.runtime;
        let mut prefetched = None;
        loop {
            let result = prefetched
                .take()
                .or_else(|| self.cached(4, current.into()))
                .map_or_else(|| self.think(current), Ok);
            let result = match result {
                Ok(value) => value,
                Err(error) => {
                    let Some((replay, _)) = runtime.application_recovery(current) else {
                        return Err(error);
                    };
                    let ThunkView::Application(reference) = replay.view() else {
                        return Err(error);
                    };
                    current = replay;
                    let coupon = self.admitted(|| self.execute(reference.object_descriptor()))?;
                    claim(runtime.storage(), coupon, 2)?[1]
                }
            };
            current = match result.view() {
                HandleView::Ref(_) | HandleView::Object(_) => return Ok(result),
                HandleView::Thunk(next) => {
                    prefetched = self.resume(current, *next)?;
                    *next
                }
                HandleView::Encode(encode) => match encode.view() {
                    EncodeView::Strict(thunk) | EncodeView::Shallow(thunk) => thunk,
                },
            };
        }
    }

    fn children(&self, children: &[Handle]) -> Result<Vec<Handle>> {
        if children
            .iter()
            .filter(|child| !child.is_value())
            .take(2)
            .count()
            < 2
            || self
                .0
                .idle
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |idle| {
                    idle.checked_sub(1)
                })
                .is_err()
        {
            return children.iter().map(|&child| self.eval(child)).collect();
        }

        let pending = Arc::new((KMutex::new(None), KCondvar::new()));
        let (left, right) = children.split_at(children.len() / 2);
        let right = Vec::from(right);
        let worker = Self(self.0.clone());
        let result = pending.clone();
        kthread::spawn(move || {
            let value = worker.children(&right);
            worker.0.idle.fetch_add(1, Ordering::Relaxed);
            *result.0.lock() = Some(value);
            result.1.notify_one();
        });
        let left = self.children(left);
        let mut right = pending.0.lock();
        while right.is_none() {
            right = pending.1.wait(right);
        }
        let mut result = left?;
        result.extend(right.take().unwrap()?);
        Ok(result)
    }

    fn apply(&self, combination: Tree) -> Result<Handle> {
        if !combination.as_handle().is_value() {
            return Err(ExecutionError::InvalidApplication);
        }
        let runtime = &*self.0.runtime;
        let storage = runtime.storage();
        let input = combination.into();
        if let Some(result) = self.cached(2, input) {
            return Ok(result);
        }
        if runtime.known_canonical(input).is_none()
            && storage
                .get_tree(combination)?
                .iter()
                .all(|&child| runtime.known_canonical(child).is_some())
            && storage.canonicalize(input).is_ok()
            && let Some(result) = self.cached(2, input)
        {
            return Ok(result);
        }
        let coupon = self.admitted(|| self.execute(combination))?;
        runtime
            .index_claim(coupon.into())
            .map_err(|_| StorageError::InvalidValueBit)?;
        Ok(claim(runtime.storage(), coupon, 2)?[1])
    }
}
