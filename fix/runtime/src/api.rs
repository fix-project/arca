extern crate alloc;

pub mod shell;
pub use shell::{Error as ShellError, Shell};

use crate::{
    ExecutionError,
    handle::*,
    repository::{Repository, RepositoryError},
    runtime::arca::{EffectAction, Execution, FixOnArca, trust::Trust},
    storage::{Storage, memory, repository::RepositoryStorage},
    user_scheduler_driver::{Outcome, admitted_memory, application_limit},
};
use alloc::{boxed::Box, format, string::String, sync::Arc, vec::Vec};
use bytes::Buf;
use common::protocol::control::{
    EvaluationMemory, EvaluationOperation, EvaluationOutcome, EvaluationPhase, EvaluationStep,
    EvaluationTask,
};
use core::sync::atomic::{AtomicU64, Ordering};
use fix::FailureKind;

pub type Result<T> = core::result::Result<T, String>;

pub struct Backend {
    storage: Arc<RepositoryStorage>,
    runtime: Arc<FixOnArca<Arc<RepositoryStorage>>>,
    profile: bool,
    workers: usize,
    remotes: Arc<fixremote::Config>,
    session: Option<Arc<crate::session::Scheduler>>,
    stdio: Option<u64>,
    command: Option<(common::protocol::session::Id, u64)>,
}

impl Backend {
    pub fn new(storage: Arc<RepositoryStorage>, trust: Trust) -> Self {
        Self {
            runtime: Arc::new(FixOnArca::with_saved_claims(storage.clone()).with_trust(trust)),
            storage,
            profile: false,
            workers: kernel::ncores(),
            remotes: Arc::new(fixremote::Config::default()),
            session: None,
            stdio: None,
            command: None,
        }
    }

    pub fn with_session(
        mut self,
        session: Option<Arc<crate::session::Scheduler>>,
        stdio: Option<u64>,
        command: Option<(common::protocol::session::Id, u64)>,
    ) -> Self {
        self.session = session;
        self.stdio = stdio;
        self.command = command;
        self
    }

    pub fn with_workers(mut self, workers: usize) -> Self {
        self.workers = workers;
        self
    }

    pub fn with_profile(mut self, enabled: bool) -> Self {
        self.profile = enabled;
        if enabled {
            self.runtime.enable_profile();
        }
        self
    }

    pub fn with_remotes(mut self, config: fixremote::Config) -> Self {
        self.remotes = Arc::new(config);
        self
    }

    pub fn storage(&self) -> &Arc<RepositoryStorage> {
        &self.storage
    }

    pub fn memory(&self) -> &memory::MemoryStorage {
        AsRef::<memory::MemoryStorage>::as_ref(&*self.storage)
    }

    pub fn repository(&self) -> &Repository {
        self.storage.repository()
    }

    pub fn lookup(&self, name: &str) -> core::result::Result<Handle, RepositoryError> {
        resolve(self.repository(), name)
    }

    pub fn blob(&self, bytes: &[u8]) -> Handle {
        self.storage.add_blob(bytes).into()
    }

    pub fn tree(&self, children: &[Handle]) -> Handle {
        self.storage.add_tree(children).into()
    }

    pub fn get(&self, tree: Handle, index: usize) -> Result<Handle> {
        let tree = Tree::try_from(tree).map_err(debug)?;
        if index >= tree.len() {
            return Err("Tree index out of bounds".into());
        }
        let backing = self.storage.get_tree_backing(tree).map_err(debug)?;
        let mut bytes = [0; HANDLE_SIZE];
        backing.read(index * HANDLE_SIZE, &mut bytes);
        unsafe { Handle::parse(bytes) }.map_err(debug)
    }

    pub fn read_blob(&self, blob: Handle) -> Result<Box<[u8]>> {
        self.storage
            .get_blob(Blob::try_from(blob).map_err(debug)?)
            .map_err(debug)
    }

    pub fn read(&self, blob: Handle, offset: usize, out: &mut [u8]) -> Result<()> {
        let blob = Blob::try_from(blob).map_err(debug)?;
        let end = offset.checked_add(out.len()).ok_or("Blob range overflow")?;
        if end > blob.len() {
            return Err("Blob range out of bounds".into());
        }
        if let Some(bytes) = blob.literal_bytes() {
            out.copy_from_slice(&bytes[offset..end]);
        } else {
            let mut backing = self
                .storage
                .get_blob_backing(blob)
                .map_err(debug)?
                .into_buf();
            backing.advance(offset);
            backing.copy_to_slice(out);
        }
        Ok(())
    }

    pub fn read_tree(&self, tree: Handle) -> Result<Box<[Handle]>> {
        self.storage
            .get_tree(Tree::try_from(tree).map_err(debug)?)
            .map_err(debug)
    }

    pub fn save(&self, value: Handle) -> core::result::Result<Handle, RepositoryError> {
        self.storage.save(value)
    }

    pub fn label(&self, name: &str, value: Handle) -> core::result::Result<(), RepositoryError> {
        let value = self.save(value)?;
        self.repository().write_label(name, value)
    }

    pub fn call(&self, combination: Tree) -> Outcome {
        let result = if self.session.is_some() {
            self.call_observed(combination)
        } else {
            self.runtime
                .execute_with_effects(combination, false, &mut |_| EffectAction::Unhandled)
        };
        result.map_err(|error| error.request(&*self.storage, combination.into()))
    }

    fn call_observed(&self, combination: Tree) -> core::result::Result<Handle, ExecutionError> {
        static NEXT_CALL: AtomicU64 = AtomicU64::new(0);
        let input = combination.into();
        let sequence = NEXT_CALL.fetch_add(1, Ordering::Relaxed);
        let started = kernel::tsc::read();
        let repository = self.repository();
        let labels: Vec<_> = repository
            .labels()
            .ok()
            .into_iter()
            .flatten()
            .filter_map(|label| Some((repository.label_name(&label).ok()?, label)))
            .collect();
        let id = *combination.as_handle().as_bytes();
        let mut task = EvaluationTask {
            id,
            name: labels
                .iter()
                .find_map(|(name, label)| (*name == id).then(|| label.clone()))
                .unwrap_or_default(),
            operation: Some(EvaluationOperation::Apply),
            ..EvaluationTask::default()
        };
        let report = |task: &EvaluationTask, phase| {
            kernel::host::os::evaluation_step(EvaluationStep {
                cause: None,
                node: None,
                sequence,
                parents: Vec::new(),
                location: Vec::new(),
                task: task.clone(),
                phase,
            })
        };
        if let Some(requested) = application_limit(&*self.storage, input) {
            report(
                &task,
                EvaluationPhase::Memory(EvaluationMemory::Pending { requested }),
            );
        } else {
            report(&task, EvaluationPhase::Started);
        }
        let counters = kernel::host::os::evaluation_counters();
        let mut memory = None;
        let mut execution =
            self.runtime
                .call_observed(combination, &mut |origin, resumed_from, admission| {
                    if let Some(counters) = counters {
                        counters.busy.fetch_add(1, Ordering::Relaxed);
                    }
                    task.callable = self
                        .runtime
                        .application_callable(origin.unwrap_or(combination))
                        .map(|callable| {
                            let id = *callable.as_bytes();
                            let label = labels
                                .iter()
                                .find_map(|(name, label)| {
                                    (name[..31] == id[..31] && name[31] & 0xe0 == id[31] & 0xe0)
                                        .then(|| label.clone())
                                })
                                .unwrap_or_default();
                            (id, label)
                        });
                    task.resumed_from = resumed_from;
                    let admitted = admitted_memory(admission.usage());
                    memory = Some(admitted);
                    report(&task, EvaluationPhase::Memory(admitted));
                });
        let mut issued_advice = Vec::new();
        let result = loop {
            match execution {
                Ok(Execution::Complete(value)) => break Ok(value),
                Err(error) => break Err(error),
                Ok(Execution::Advice { event, suspended }) => {
                    event.trace(&mut issued_advice);
                    let admitted = admitted_memory(suspended.admission_usage());
                    if memory != Some(admitted) {
                        memory = Some(admitted);
                        report(&task, EvaluationPhase::Memory(admitted));
                    }
                    if event.key == b"fix::log" && !event.payload.is_empty() {
                        report(
                            &EvaluationTask::default(),
                            EvaluationPhase::Log(
                                String::from_utf8_lossy(&event.payload).into_owned(),
                            ),
                        );
                    } else if matches!(event.key.as_slice(), b"fix::title" | b"fix::progress")
                        && self.runtime.advice_matches(input, event.target)
                    {
                        if let Some(title) = event.title() {
                            task.title = title.into();
                            report(&task, EvaluationPhase::Started);
                        } else if let Some((completed, total)) = event.units() {
                            report(&task, EvaluationPhase::Progress { completed, total });
                        }
                    }
                    drop(event);
                    execution = self.runtime.resume_observed(suspended);
                }
            }
        };
        if memory.is_some()
            && let Some(counters) = counters
        {
            counters.busy.fetch_sub(1, Ordering::Relaxed);
        }
        task.issued_advice = issued_advice;
        report(
            &task,
            EvaluationPhase::Finished {
                elapsed_ns: kernel::tsc::read().saturating_sub(started).as_nanos() as u64,
                outcome: if result.is_ok() {
                    EvaluationOutcome::Completed
                } else {
                    EvaluationOutcome::Failed
                },
                bytes: None,
            },
        );
        result
    }

    #[cfg(feature = "no_user_scheduler")]
    pub fn schedule(&self, combination: Tree, todos: Vec<(Ref, Blob)>) -> Result<Outcome> {
        if !todos.is_empty() {
            return Err("the in-kernel evaluator only loads local backing".into());
        }
        if self.workers == 0 || self.workers > 256 {
            return Err("the in-kernel evaluator requires 1..=256 workers".into());
        }
        crate::evaluator::local::Local::new(self.runtime.clone(), self.workers)
            .schedule(&self.storage, combination)
    }

    #[cfg(not(feature = "no_user_scheduler"))]
    pub fn schedule(&self, combination: Tree, todos: Vec<(Ref, Blob)>) -> Result<Outcome> {
        if let Some(session) = &self.session {
            return session.execute(
                self.runtime.clone(),
                combination,
                self.workers,
                crate::user_scheduler_driver::RepositoryServices {
                    storage: self.storage.clone(),
                    todos,
                    remotes: self.remotes.clone(),
                },
                crate::session::ExecuteOptions {
                    profile: self.profile,
                    stdio: self.stdio,
                    command: self.command,
                },
            );
        }
        let report = crate::user_scheduler_driver::start_profiled(
            self.runtime.clone(),
            combination,
            self.workers,
            crate::user_scheduler_driver::RepositoryServices {
                storage: self.storage.clone(),
                todos,
                remotes: self.remotes.clone(),
            },
            self.profile,
        )?;
        Ok(report.result)
    }

    fn scheduler_result_error(&self, scheduler: Tree, result: Handle, reason: &str) -> String {
        let storage = &*self.storage;
        let name = |value| match storage.canonicalize(value) {
            Ok(value) => format!("{}", Handle::from(value)),
            Err(error) => format!("<canonical name unavailable: {error:?}>"),
        };
        let description = match result.view() {
            HandleView::Object(object) => match object.view() {
                ObjectView::Blob(blob) => match storage.get_blob(*blob) {
                    Ok(bytes) => {
                        let preview = String::from_utf8_lossy(&bytes[..bytes.len().min(256)]);
                        if bytes.len() > 256 {
                            format!("Blob {preview:?}… ({} bytes)", bytes.len())
                        } else {
                            format!("Blob {preview:?}")
                        }
                    }
                    Err(error) => format!("unreadable Blob: {error:?}"),
                },
                ObjectView::Tree(tree) => {
                    let detail = (|| {
                        let fields = storage.get_tree(*tree).ok()?;
                        if fields.len() != 2 {
                            return None;
                        }
                        let marker = storage.get_blob(Blob::try_from(fields[0]).ok()?).ok()?;
                        let kind = FailureKind::from_marker(&marker)?;
                        let detail = storage.get_blob(Blob::try_from(fields[1]).ok()?).ok()?;
                        kind.decode(&detail).map(|failure| format!("{failure}"))
                    })();
                    detail.unwrap_or_else(|| {
                        format!(
                            "{}Tree with {} fields",
                            if tree.is_tag() { "Tag " } else { "untagged " },
                            tree.len()
                        )
                    })
                }
            },
            HandleView::Ref(_) => "Ref".into(),
            HandleView::Thunk(_) => "Thunk".into(),
            HandleView::Encode(_) => "Encode".into(),
        };
        format!(
            "scheduler {} {reason}; returned {description} (Fix name {})",
            name(scheduler.into()),
            name(result)
        )
    }

    pub fn eval(&self, value: Handle, scheduler: Tree) -> Result<Outcome> {
        self.evaluate(value, scheduler, None)
            .map(|(outcome, _)| outcome)
    }

    pub fn eval_in(
        &self,
        value: Handle,
        scheduler: Tree,
        theory: Handle,
    ) -> Result<(Outcome, Option<Handle>)> {
        self.evaluate(value, scheduler, Some(theory))
    }

    fn evaluate(
        &self,
        value: Handle,
        scheduler: Tree,
        theory: Option<Handle>,
    ) -> Result<(Outcome, Option<Handle>)> {
        let storage = &*self.storage;
        let (mode, input) = match theory {
            Some(theory) if !cfg!(feature = "no_user_scheduler") => (
                storage.add_blob(b"eval-in"),
                storage.add_tree(&[theory, value]).into(),
            ),
            _ => (storage.add_blob(b"eval"), value),
        };
        let combination = storage.add_tree(&[
            Blob::literal(&(1u64 << 30).to_le_bytes()).unwrap().into(),
            scheduler.into(),
            mode.into(),
            input,
        ]);
        let result = match self.schedule(combination, Vec::new())? {
            Ok(result) => result,
            failure => return Ok((failure, None)),
        };
        let invalid = |reason: &str| self.scheduler_result_error(scheduler, result, reason);
        let coupon =
            Tree::try_from(result).map_err(|_| invalid("did not return an evaluation coupon"))?;
        if !coupon.is_tag() {
            return Err(invalid("did not return an evaluation coupon"));
        }
        let fields = storage.get_tree(coupon).map_err(debug)?;
        if fields.len() != 2 {
            return Err(invalid(&format!(
                "returned an evaluation Tag with {} fields; expected 2",
                fields.len()
            )));
        }
        let scope = if crate::runtime::arca::trust::is_kernel_author(fields[0]) {
            None
        } else {
            let Some(theory) = theory else {
                return Err(invalid("returned a coupon with an untrusted author"));
            };
            let canonical: Handle = storage.canonicalize(theory).map_err(debug)?.into();
            if !fields[0].same_encoding(&theory) && !fields[0].same_encoding(&canonical) {
                let author: Handle = storage.canonicalize(fields[0]).map_err(debug)?.into();
                if !author.same_encoding(&canonical) {
                    return Err(invalid("returned a coupon from a different theory"));
                }
            }
            Some(canonical)
        };
        let reference = TreeRef::try_from(fields[1]).map_err(debug)?;
        let claim = storage
            .get_tree(reference.object_descriptor())
            .map_err(debug)?;
        if claim.len() != 3
            || storage
                .get_blob(Blob::try_from(claim[0]).map_err(debug)?)
                .map_err(debug)?
                .as_ref()
                != 1u64.to_le_bytes()
        {
            return Err(invalid(
                "returned a coupon whose claim is not [Eval, input, result]",
            ));
        }
        if !claim[1].same_encoding(&value) {
            let actual: Handle = storage.canonicalize(claim[1]).map_err(debug)?.into();
            let expected: Handle = storage.canonicalize(value).map_err(debug)?.into();
            if !actual.same_encoding(&expected) {
                return Err(invalid(&format!(
                    "returned a coupon for input {actual}; expected {expected}"
                )));
            }
        }
        if scope.is_some() {
            self.save(result).map_err(debug)?;
        }
        Ok((Ok(claim[2]), scope))
    }
}

pub fn resolve(
    repository: &Repository,
    name: &str,
) -> core::result::Result<Handle, RepositoryError> {
    if name.len() == 64 && name.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        let mut bytes = [0; HANDLE_SIZE];
        hex::decode_to_slice(name, &mut bytes)
            .map_err(|_| RepositoryError::Handle(Error::InvalidName))?;
        repository.lookup(&bytes)
    } else {
        repository.read_label(name)
    }
}

pub fn reference(value: Handle) -> core::result::Result<Ref, Error> {
    match value.view() {
        HandleView::Object(object) => Ok(object.into_ref()),
        _ => Ref::try_from(value),
    }
}

pub fn identification(value: Handle) -> core::result::Result<Handle, Error> {
    Ok(reference(value)?.identification().into())
}

pub fn application(value: Handle) -> core::result::Result<Handle, Error> {
    Ok(TreeRef::try_from(Handle::from(reference(value)?))?
        .application()
        .into())
}

pub fn selection(value: Handle) -> core::result::Result<Handle, Error> {
    Ok(TreeRef::try_from(Handle::from(reference(value)?))?
        .selection()
        .into())
}

pub(crate) fn debug(error: impl core::fmt::Debug) -> String {
    format!("{error:?}")
}
