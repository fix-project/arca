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
use fixwasm::{Error, ffi};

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

struct Held(RefCell<BTreeMap<Node, (GraphPhase, u64)>>);
// One kernel thread polls this scheduler instance.
unsafe impl Sync for Held {}
static HELD: Held = Held(RefCell::new(BTreeMap::new()));

/// Report a graph change after any held change for the same node.
pub(crate) fn graph(node: &Node, phase: GraphPhase, parent: Option<&Node>) {
    let held = HELD.0.borrow_mut().remove(node);
    if let Some((held, stamp)) = held {
        send(node, held, None, stamp);
    }
    send(node, phase, parent, clock());
}

/// Hold a change until `release`. A change that undoes the held change for
/// the same node cancels it; callers alternate changes for a node.
pub(crate) fn hold(node: &Node, phase: GraphPhase) {
    let mut held = HELD.0.borrow_mut();
    if held.remove(node).is_none() {
        held.insert(node.clone(), (phase, clock()));
    }
}

type ProgressMap = BTreeMap<(u64, [u8; 32]), (Value, u64, u64)>;

struct HeldProgress(RefCell<ProgressMap>);
// One kernel thread polls this scheduler instance.
unsafe impl Sync for HeldProgress {}
static PROGRESS: HeldProgress = HeldProgress(RefCell::new(BTreeMap::new()));

/// Record all held graph changes and the latest held progress.
pub(crate) fn release() {
    let held = core::mem::take(&mut *HELD.0.borrow_mut());
    for (node, (phase, stamp)) in held {
        send(&node, phase, None, stamp);
    }
    let progress = core::mem::take(&mut *PROGRESS.0.borrow_mut());
    for ((operation, _), (input, completed, total)) in progress {
        send_progress(&input, operation, completed, total);
    }
}

fn clock() -> u64 {
    unsafe { ffi::clock() }
}

#[derive(Clone, Copy)]
enum Kind {
    Graph,
    Start,
    Progress,
    Finish,
}

const RECORD: usize = 40;
const NO_PARENT: u32 = u32::MAX;
/// Records hold their handles until reported; this bounds that set.
const HANDLES: usize = 1024;

struct Report {
    records: Vec<u8>,
    handles: Vec<Value>,
    indices: BTreeMap<[u8; 32], u32>,
    deadline: u64,
}

impl Report {
    fn index(&mut self, value: &Value) -> Result<u32, Error> {
        let next = u32::try_from(self.handles.len())?;
        let index = *self
            .indices
            .entry(value.raw_handle_bytes()?)
            .or_insert(next);
        if index == next {
            self.handles.push(value.clone());
        }
        Ok(index)
    }
}

struct Reports(RefCell<Report>);
// One kernel thread polls this scheduler instance.
unsafe impl Sync for Reports {}
static REPORT: Reports = Reports(RefCell::new(Report {
    records: Vec::new(),
    handles: Vec::new(),
    indices: BTreeMap::new(),
    deadline: 0,
}));

fn record(
    kind: Kind,
    stamp: u64,
    input: &Value,
    operation: u64,
    code: u8,
    parent: Option<(&Value, u64)>,
    values: [u64; 2],
) {
    let full = (|| -> Result<bool, Error> {
        let mut report = REPORT.0.borrow_mut();
        let input = report.index(input)?;
        let (parent, parent_operation) = match parent {
            Some((parent, operation)) => (report.index(parent)?, operation),
            None => (NO_PARENT, 0),
        };
        let mut entry = [0; RECORD];
        entry[0] = kind as u8;
        entry[1] = u8::try_from(operation)?;
        entry[2] = u8::try_from(parent_operation)?;
        entry[3] = code;
        entry[4..8].copy_from_slice(&input.to_le_bytes());
        entry[8..12].copy_from_slice(&parent.to_le_bytes());
        entry[16..24].copy_from_slice(&stamp.to_le_bytes());
        entry[24..32].copy_from_slice(&values[0].to_le_bytes());
        entry[32..40].copy_from_slice(&values[1].to_le_bytes());
        report.records.extend_from_slice(&entry);
        Ok(report.handles.len() >= HANDLES)
    })();
    if full.unwrap_or(false) {
        flush();
    }
}

/// Send recorded changes if the runtime's reporting deadline has passed.
pub(crate) fn report_due() {
    if clock() >= REPORT.0.borrow().deadline {
        flush();
    }
}

/// Send all recorded changes.
pub(crate) fn flush() {
    let (records, handles) = {
        let mut report = REPORT.0.borrow_mut();
        if report.records.is_empty() {
            return;
        }
        report.indices.clear();
        (
            core::mem::take(&mut report.records),
            core::mem::take(&mut report.handles),
        )
    };
    let deadline = (|| -> Result<u64, Error> {
        let arguments = [
            capture(fixwasm::Blob::create(&records[..]))?,
            capture(fixwasm::Tree::from_iter(&handles))?,
        ];
        match coordinate(b"evaluation_report", &arguments)? {
            (0, deadline) => deadline.read_u64(),
            _ => Err(Error::WrongType),
        }
    })();
    REPORT.0.borrow_mut().deadline = deadline.unwrap_or(0);
}

fn send_progress(input: &Value, operation: u64, completed: u64, total: u64) {
    record(
        Kind::Progress,
        clock(),
        input,
        operation,
        0,
        None,
        [completed, total],
    );
}

fn send(node: &Node, phase: GraphPhase, parent: Option<&Node>, stamp: u64) {
    record(
        Kind::Graph,
        stamp,
        node.input(),
        node.code(),
        phase as u8,
        parent.map(|parent| (parent.input(), parent.code())),
        [0; 2],
    );
}

#[derive(Clone, Copy)]
enum Outcome {
    Completed,
    Failed,
    Cancelled,
    Cached,
}

fn finish(input: &Value, operation: u64, outcome: Outcome) {
    record(
        Kind::Finish,
        clock(),
        input,
        operation,
        outcome as u8,
        None,
        [0; 2],
    );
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
                let held = PROGRESS.0.borrow_mut().remove(&(*operation, *name));
                if let Some((input, completed, total)) = held {
                    send_progress(&input, *operation, completed, total);
                }
                let outcome = match self.success {
                    Some(true) => Outcome::Completed,
                    Some(false) => Outcome::Failed,
                    None => Outcome::Cancelled,
                };
                finish(input, *operation, outcome);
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
            record(Kind::Start, clock(), &input, operation, 0, None, [0; 2]);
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
        let Some((input, operation, name)) = &self.evaluation.task else {
            return;
        };
        PROGRESS.0.borrow_mut().insert(
            (*operation, *name),
            (input.clone(), self.completed.get(), self.total),
        );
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
    finish(input, operation, Outcome::Cached);
    Ok(())
}
