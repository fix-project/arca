use crate::{
    abi::{coordinate, effect},
    shell::{Value, capture, fields, reference},
};
use alloc::{
    collections::{BTreeMap, BTreeSet},
    vec::Vec,
};
use core::cell::{Cell, RefCell};
use fixwasm::Value as AsValue;

use crate::executor::graph::Node;

pub(crate) enum GraphPhase {
    Finished,
    Pending,
    Running,
    Dependency,
    Blocked,
}

pub(crate) struct Scheduling(Option<Value>);

pub(crate) fn schedule(input: [u8; 32], operation: u64) -> Scheduling {
    let result = (|| {
        let (status, id) = coordinate(
            b"evaluation_schedule_start",
            &[
                capture(fixwasm::Blob::create(input)).ok()?,
                capture(operation).ok()?,
            ],
        )
        .ok()?;
        (status == 0).then_some(id)
    })();
    Scheduling(result)
}

impl Drop for Scheduling {
    fn drop(&mut self) {
        if let Some(id) = &self.0 {
            let _ = coordinate(b"evaluation_schedule_finish", core::slice::from_ref(id));
        }
    }
}

pub(crate) fn graph(node: &Node, phase: GraphPhase, parent: Option<&Node>) {
    let _ = (|| -> Result<(), fixwasm::Error> {
        let parent_input = parent.map_or(node.input(), Node::input);
        coordinate(
            b"evaluation_graph",
            &[
                node.input().clone(),
                capture(node.code())?,
                capture(phase as u64)?,
                parent_input.clone(),
                capture(parent.map_or(0, Node::code))?,
            ],
        )?;
        Ok(())
    })();
}

pub(crate) struct Delegation {
    arguments: [Value; 4],
}

impl Delegation {
    pub(crate) fn new(
        local: &Value,
        remote: &Value,
        operation: u64,
        node: [u8; 16],
    ) -> Option<Self> {
        let arguments = [
            capture(fixwasm::Blob::create(local.raw_handle_bytes().ok()?)).ok()?,
            capture(fixwasm::Blob::create(remote.raw_handle_bytes().ok()?)).ok()?,
            capture(operation).ok()?,
            capture(fixwasm::Blob::create(node)).ok()?,
        ];
        coordinate(b"evaluation_delegate", &arguments).ok()?;
        Some(Self { arguments })
    }
}

impl Drop for Delegation {
    fn drop(&mut self) {
        let _ = coordinate(b"evaluation_undelegate", &self.arguments);
    }
}

struct Labels(RefCell<Option<BTreeSet<[u8; 32]>>>);
struct Active(RefCell<BTreeMap<(u64, [u8; 32]), usize>>);
// One kernel thread polls this scheduler instance.
unsafe impl Sync for Labels {}
unsafe impl Sync for Active {}
static LABELS: Labels = Labels(RefCell::new(None));
static ACTIVE: Active = Active(RefCell::new(BTreeMap::new()));

#[derive(Default)]
pub struct Evaluation {
    task: Option<(Value, u64, [u8; 32])>,
    success: Option<bool>,
}

impl Evaluation {
    pub fn finish<T, E>(mut self, result: Result<T, E>) -> Result<T, E> {
        self.success = Some(result.is_ok());
        result
    }
}
impl Drop for Evaluation {
    fn drop(&mut self) {
        if let Some((input, operation, name)) = &self.task {
            let mut active = ACTIVE.0.borrow_mut();
            let count = active.get_mut(&(*operation, *name)).unwrap();
            *count -= 1;
            if *count == 0 {
                active.remove(&(*operation, *name));
                if let Ok(operation) = capture(*operation) {
                    let outcome = match self.success {
                        Some(true) => "completed",
                        Some(false) => "failed",
                        None => "cancelled",
                    };
                    if let Ok(outcome) = capture(fixwasm::Blob::create(outcome)) {
                        let _ =
                            coordinate(b"evaluation_finish", &[input.clone(), operation, outcome]);
                    }
                }
            }
        }
    }
}

pub(crate) fn named(mut name: [u8; 32]) -> Result<bool, fixwasm::Error> {
    if LABELS.0.borrow().is_none() {
        let values = effect(b"evaluation_labels", &[])?;
        let mut labels = BTreeSet::new();
        for value in fields(&values)? {
            let mut name = [0; 32];
            value.read_into(0, &mut name)?;
            name[31] &= 0xe0;
            labels.insert(name);
        }
        *LABELS.0.borrow_mut() = Some(labels);
    }
    name[31] &= 0xe0;
    Ok(LABELS.0.borrow().as_ref().unwrap().contains(&name))
}

/// Report the lifetime of an operation on a value named in the repository.
pub fn evaluation(operation: u64, input: &Value) -> Evaluation {
    let result = input.raw_handle_bytes().and_then(named);
    if result.unwrap_or(false) {
        self::operation(operation, input)
    } else {
        Evaluation::default()
    }
}

/// Report an operation even when its input has no repository label.
pub(crate) fn operation(operation: u64, input: &Value) -> Evaluation {
    if operation == 1 && input.is_value().unwrap_or(false) {
        return Evaluation::default();
    }
    let task = (|| -> Result<_, fixwasm::Error> {
        let name = input.raw_handle_bytes()?;
        let input = if operation == 2 {
            reference(input)?
        } else {
            input.clone()
        };
        let mut active = ACTIVE.0.borrow_mut();
        let count = active.entry((operation, name)).or_default();
        if *count == 0 {
            let (status, _) =
                coordinate(b"evaluation_start", &[input.clone(), capture(operation)?])?;
            if status != 0 {
                active.remove(&(operation, name));
                return Err(fixwasm::Error::WrongType);
            }
        }
        *count += 1;
        Ok((input, operation, name))
    })();
    Evaluation {
        task: task.ok(),
        success: None,
    }
}

pub struct TreeProgress {
    evaluation: Evaluation,
    completed: Cell<u64>,
    total: u64,
}

pub fn tree(input: &Value, children: usize, executing: bool) -> TreeProgress {
    let progress = TreeProgress {
        evaluation: if executing {
            operation(1, input)
        } else {
            Evaluation::default()
        },
        completed: Cell::new(0),
        total: children as u64,
    };
    progress.report();
    progress
}

impl TreeProgress {
    fn report(&self) {
        let Some((input, operation, _)) = &self.evaluation.task else {
            return;
        };
        let _ = (|| -> Result<(), fixwasm::Error> {
            coordinate(
                b"evaluation_progress",
                &[
                    input.clone(),
                    capture(*operation)?,
                    capture(self.completed.get())?,
                    capture(self.total)?,
                ],
            )?;
            Ok(())
        })();
    }

    pub fn completed(&self) {
        let completed = self.completed.get() + 1;
        self.completed.set(completed);
        if completed == self.total || completed.is_multiple_of(self.total.div_ceil(100).max(1)) {
            self.report();
        }
    }

    pub fn finish<T, E>(self, result: Result<T, E>) -> Result<T, E> {
        self.evaluation.finish(result)
    }
}

pub(crate) struct Load(Option<Value>);

impl Load {
    pub(crate) fn finish(mut self, success: bool, bytes: Option<u64>) {
        self.end(if success { "completed" } else { "failed" }, bytes);
    }

    fn end(&mut self, outcome: &str, bytes: Option<u64>) {
        if let Some(id) = self.0.take()
            && let (Ok(outcome), Ok(bytes)) = (
                capture(fixwasm::Blob::create(outcome)),
                capture(bytes.unwrap_or(u64::MAX)),
            )
        {
            let _ = coordinate(b"load_finish", &[id, outcome, bytes]);
        }
    }
}

impl Drop for Load {
    fn drop(&mut self) {
        self.end("cancelled", None);
    }
}

/// Report a transfer's value and endpoints without choosing a display format.
pub(crate) fn load(
    input: &Value,
    source: &str,
    destination: &str,
    peer: Option<[u8; 16]>,
    size: Option<u64>,
    description: Option<&str>,
) -> Load {
    let started = (|| {
        let arguments = [
            input.clone(),
            capture(fixwasm::Blob::create(source))?,
            capture(fixwasm::Blob::create(destination))?,
            capture(fixwasm::Blob::create(
                peer.as_ref().map_or(&[][..], |id| &id[..]),
            ))?,
            capture(size.unwrap_or(u64::MAX))?,
        ];
        if let Some(description) = description {
            let mut arguments = Vec::from(arguments);
            arguments.push(capture(fixwasm::Blob::create(description))?);
            effect(b"load_start", &arguments)
        } else {
            effect(b"load_start", &arguments)
        }
    })();
    Load(started.ok())
}

/// End a reported operation when its result was reused.
pub fn cached(operation: u64, input: &Value) -> Result<(), fixwasm::Error> {
    coordinate(
        b"evaluation_finish",
        &[
            input.clone(),
            capture(operation)?,
            capture(fixwasm::Blob::create(b"cached"))?,
        ],
    )?;
    Ok(())
}
