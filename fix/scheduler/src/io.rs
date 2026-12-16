//! Asynchronous effects with completion-driven Rust wakers.
use crate::{
    abi::{coordinate, request},
    kernel::Advice,
    shell::{Value, as_tree, capture, fields},
};
use alloc::{boxed::Box, collections::BTreeMap, rc::Rc, vec::Vec};
use core::{
    cell::{Cell, OnceCell, RefCell},
    future::Future,
    future::poll_fn,
    pin::Pin,
    task::{Poll, Waker},
};
use fixwasm::{Blob, Error, Value as AsValue, tree};

struct CurrentOperation(Cell<Option<(u64, [u8; 32])>>);
// The scheduler instance is polled by one kernel thread.
unsafe impl Sync for CurrentOperation {}
static CURRENT_OPERATION: CurrentOperation = CurrentOperation(Cell::new(None));

pub(crate) fn with_operation<T>(operation: (u64, [u8; 32]), poll: impl FnOnce() -> T) -> T {
    let previous = CURRENT_OPERATION.0.replace(Some(operation));
    let result = poll();
    CURRENT_OPERATION.0.set(previous);
    result
}

pub(crate) struct EvaluationParent {
    input: [u8; 32],
    arguments: OnceCell<Result<[Value; 2], Error>>,
}

struct CurrentEvaluation(RefCell<Option<Rc<EvaluationParent>>>);
// The scheduler instance is polled by one kernel thread.
unsafe impl Sync for CurrentEvaluation {}
static CURRENT_EVALUATION: CurrentEvaluation = CurrentEvaluation(RefCell::new(None));

pub(crate) fn evaluation_parent() -> Option<Rc<EvaluationParent>> {
    CURRENT_EVALUATION.0.borrow().clone()
}

pub(crate) fn with_evaluation_parent<T>(
    parent: Option<&Rc<EvaluationParent>>,
    poll: impl FnOnce() -> T,
) -> T {
    let previous = CURRENT_EVALUATION.0.replace(parent.cloned());
    let result = poll();
    CURRENT_EVALUATION.0.replace(previous);
    result
}

pub(crate) async fn within_evaluation<T>(input: [u8; 32], future: impl Future<Output = T>) -> T {
    if CURRENT_EVALUATION.0.borrow().is_some() {
        return future.await;
    }
    let parent = Rc::new(EvaluationParent {
        input,
        arguments: OnceCell::new(),
    });
    let mut future = core::pin::pin!(future);
    poll_fn(|cx| with_evaluation_parent(Some(&parent), || future.as_mut().poll(cx))).await
}

/// Access this scheduler instance’s completion registrations.
#[derive(Default)]
pub struct Io;

pub struct Notification(crate::kernel::worker::Notification);
impl Notification {
    pub fn wait(self) -> Result<(), Error> {
        let ready = BACKGROUND
            .0
            .borrow()
            .iter()
            .any(|(active, task)| active.get() && task.is_ready());
        if !ready {
            crate::progress::report_due();
            self.0.wait()?;
        }
        Ok(())
    }
}
struct Registration {
    waker: Option<Waker>,
    result: Option<Value>,
    advice: Vec<Advice>,
}
struct Registrations(RefCell<BTreeMap<u64, Registration>>);
// A scheduler Wasm instance is accessed by one kernel thread.
unsafe impl Sync for Registrations {}
static REGISTRATIONS: Registrations = Registrations(RefCell::new(BTreeMap::new()));

type BackgroundFuture = Pin<Box<dyn Future<Output = ()>>>;
type BackgroundTask = (
    Rc<Cell<bool>>,
    crate::executor::task::Task<BackgroundFuture>,
);
struct BackgroundTasks(RefCell<Vec<BackgroundTask>>);
// One kernel thread polls this scheduler instance.
unsafe impl Sync for BackgroundTasks {}
static BACKGROUND: BackgroundTasks = BackgroundTasks(RefCell::new(Vec::new()));

pub(crate) struct Background(Rc<Cell<bool>>);
impl Drop for Background {
    fn drop(&mut self) {
        self.0.set(false);
    }
}

struct Pending {
    token: u64,
    consumed: bool,
    application: bool,
}
impl Drop for Pending {
    fn drop(&mut self) {
        let registration = REGISTRATIONS.0.borrow_mut().remove(&self.token);
        if !self.consumed {
            if let Some(result) = registration.and_then(|registration| registration.result) {
                if self.application {
                    let _ = (|| -> Result<(), Error> {
                        let reply = as_tree(&result)?;
                        if reply.get(0).read_u64()? == 2 {
                            let event = as_tree(&capture(reply.get(1))?)?;
                            coordinate(b"callable_discard", &[capture(event.get(0))?])?;
                        }
                        Ok(())
                    })();
                }
            } else {
                let _ = coordinate(b"effect_discard", &[capture(self.token).unwrap()]);
            }
        }
    }
}

impl Io {
    pub(crate) fn spawn(&self, future: impl Future<Output = ()> + 'static) -> Background {
        let active = Rc::new(Cell::new(true));
        BACKGROUND.0.borrow_mut().push((
            active.clone(),
            crate::executor::task::Task::new(Box::pin(future)),
        ));
        Background(active)
    }

    fn poll_background(&self) {
        let mut tasks = core::mem::take(&mut *BACKGROUND.0.borrow_mut());
        tasks.retain_mut(|(active, task)| active.get() && task.poll().is_pending());
        let mut spawned = BACKGROUND.0.borrow_mut();
        tasks.append(&mut spawned);
        *spawned = tasks;
    }

    /// Wake only the futures whose kernel effects have completed.
    pub fn wake_completed(&self) -> Result<(), Error> {
        let (status, completed) = coordinate(b"effect_ready", &[])?;
        if status != 0 {
            return Err(Error::WrongType);
        }
        self.complete(&completed)?;
        self.poll_background();
        Ok(())
    }

    /// Listen for new events and deliver completed effects before polling futures.
    pub fn listen(&self) -> Result<Notification, Error> {
        let (status, events) = coordinate(b"worker_events", &[])?;
        if status != 0 {
            return Err(Error::WrongType);
        }
        let events = as_tree(&events)?;
        let [epoch, completed] = events.get_range(0)?;
        let epoch = epoch.read_u64()?;
        self.complete(&capture(completed)?)?;
        self.poll_background();
        Ok(Notification(crate::kernel::worker::Notification(epoch)))
    }

    fn complete(&self, completed: &Value) -> Result<(), Error> {
        for event in fields(completed)? {
            let event = as_tree(&event)?;
            let token = event.get(0).read_u64()?;
            let waker = {
                let mut registrations = REGISTRATIONS.0.borrow_mut();
                let registration = registrations.get_mut(&token).ok_or(Error::WrongType)?;
                match event.len()? {
                    2 => registration.result = Some(capture(event.get(1))?),
                    4 => {
                        let [target, key, payload] = event.get_range(1)?;
                        registration.advice.push(Advice {
                            target: capture(target)?,
                            key: capture(key)?,
                            payload: capture(payload)?,
                        });
                    }
                    _ => return Err(Error::WrongType),
                }
                registration.waker.take()
            };
            if let Some(waker) = waker {
                waker.wake();
            }
        }
        Ok(())
    }

    /// Submit an effect to a kernel thread and await its result.
    /// The event loop must call `listen` or drain `wake_completed` to deliver results.
    pub async fn request(&self, effect: impl AsValue) -> Result<(u64, Value), Error> {
        self.start(b"effect_start", effect, &mut |_| Ok(())).await
    }

    pub(crate) async fn application(
        &self,
        effect: impl AsValue,
        on_advice: &mut dyn FnMut(&Advice) -> Result<(), Error>,
    ) -> Result<(u64, Value), Error> {
        self.start(b"application_start_live", effect, on_advice)
            .await
    }

    async fn start(
        &self,
        operation: &[u8],
        effect: impl AsValue,
        on_advice: &mut dyn FnMut(&Advice) -> Result<(), Error>,
    ) -> Result<(u64, Value), Error> {
        let (status, token) = if operation == b"application_start_live" {
            let effect = capture(effect)?;
            if let Some(parent) = evaluation_parent() {
                let [code, input] = parent
                    .arguments
                    .get_or_init(|| Ok([capture(1u64)?, capture(Blob::create(parent.input))?]))
                    .as_ref()
                    .map_err(|error| *error)?;
                coordinate(operation, &[effect, code.clone(), input.clone()])?
            } else if let Some((parent_operation, parent_input)) = CURRENT_OPERATION.0.get() {
                coordinate(
                    operation,
                    &[
                        effect,
                        capture(parent_operation)?,
                        capture(Blob::create(parent_input))?,
                    ],
                )?
            } else {
                coordinate(operation, &[effect])?
            }
        } else {
            request(tree![Blob::create(operation), effect])?
        };
        if status != 0 {
            return Err(Error::WrongType);
        }
        let mut pending = Pending {
            token: token.read_u64()?,
            consumed: false,
            application: operation == b"application_start_live",
        };
        REGISTRATIONS.0.borrow_mut().insert(
            pending.token,
            Registration {
                waker: None,
                result: None,
                advice: Vec::new(),
            },
        );
        poll_fn(|cx| {
            let advice = {
                let mut registrations = REGISTRATIONS.0.borrow_mut();
                let registration = registrations.get_mut(&pending.token).unwrap();
                registration.waker = Some(cx.waker().clone());
                core::mem::take(&mut registration.advice)
            };
            for event in advice {
                on_advice(&event)?;
            }
            let result = REGISTRATIONS
                .0
                .borrow_mut()
                .get_mut(&pending.token)
                .unwrap()
                .result
                .take();
            if let Some(value) = result {
                pending.consumed = true;
                Poll::Ready((|| {
                    let reply = as_tree(&value)?;
                    Ok((reply.get(0).read_u64()?, capture(reply.get(1))?))
                })())
            } else {
                Poll::Pending
            }
        })
        .await
    }
}

/// Write a diagnostic to the host's kernel log.
pub fn log(message: &str) -> Result<(), Error> {
    request(tree![Blob::create(b"log"), Blob::create(message)])?;
    Ok(())
}
