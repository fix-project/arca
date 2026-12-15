extern crate alloc;
use alloc::boxed::Box;
use alloc::vec::Vec;
use alloc::{collections::BTreeMap, string::String};
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering, fence};

use crate::buffer::Region;
use serde::{Deserialize, Serialize};

pub use embedded_io::ErrorKind;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum EvaluationOperation {
    Evaluate,
    Think,
    Force,
    Apply,
    Select,
    Load,
    Schedule,
}

impl core::fmt::Display for EvaluationOperation {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            Self::Evaluate => "Evaluate",
            Self::Think => "Think",
            Self::Force => "Force",
            Self::Apply => "Apply",
            Self::Select => "Select",
            Self::Load => "Load",
            Self::Schedule => "Schedule",
        })
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct EvaluationSnapshot {
    pub machines: Vec<MachineProgress>,
    pub steps: Vec<EvaluationStep>,
    pub tasks: Option<Vec<ActiveEvaluation>>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct TopSnapshot {
    pub machines: Vec<MachineProgress>,
    pub tasks: Vec<ActiveEvaluation>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct EvaluationIdentity {
    pub node: [u8; 16],
    pub id: [u8; 32],
    pub operation: EvaluationOperation,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum EvaluationState {
    Pending,
    Running,
    Blocked,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ActiveEvaluation {
    pub node: [u8; 16],
    pub location: Vec<String>,
    pub task: EvaluationTask,
    pub elapsed_ns: u64,
    pub state: EvaluationState,
    pub parents: Vec<EvaluationIdentity>,
    pub progress: Option<(u64, u64)>,
    pub anonymous: bool,
    pub memory: Option<EvaluationMemory>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum EvaluationMemory {
    Pending { requested: u64 },
    Admitted { used: u64, reserved: u64 },
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct MachineProgress {
    pub node: Option<[u8; 16]>,
    pub location: Vec<String>,
    pub availability: Option<RemoteAvailability>,
    pub used: bool,
    pub runtime: Option<RuntimeStats>,
}

impl MachineProgress {
    pub fn merge(&mut self, other: &Self) {
        if self
            .node
            .zip(other.node)
            .is_some_and(|(old, new)| old != new)
        {
            *self = other.clone();
            return;
        }
        let location =
            if (&other.location.len(), &other.location) < (&self.location.len(), &self.location) {
                other.location.clone()
            } else {
                self.location.clone()
            };
        let used = self.used || other.used;
        let node = other.node.or(self.node);
        let availability = other.availability.clone().or(self.availability.clone());
        if other.runtime.as_ref().is_some_and(|incoming| {
            self.runtime.as_ref().is_none_or(|previous| {
                (incoming.sample_ns, incoming.elapsed_ns)
                    >= (previous.sample_ns, previous.elapsed_ns)
            })
        }) {
            *self = other.clone();
        }
        self.location = location;
        self.used = used;
        self.node = node;
        self.availability = availability;
    }
}

pub fn location_path<'a>(segments: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    segments
        .into_iter()
        .flat_map(|segment| segment.split('!'))
        .filter(|segment| !segment.is_empty())
        .map(String::from)
        .collect()
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum RemoteAvailability {
    Configured,
    Connecting,
    Available {
        workers: u64,
        memory_bytes: Option<u64>,
    },
    Unavailable(String),
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct RuntimeStats {
    pub sample_ns: u64,
    pub elapsed_ns: u64,
    pub workers: u64,
    pub busy_workers: u64,
    pub queued: u64,
    pub peak_busy_workers: u64,
    pub peak_queued: u64,
    pub completed: u64,
    pub coupons_collected: u64,
    pub cpu_ns: Option<u64>,
    pub system_cpu_ns: Option<u64>,
    pub bytes_sent: u64,
    pub bytes_received: u64,
    pub peak_memory: u64,
    pub memory_total: u64,
    pub memory_used: u64,
    pub memory_reserved: u64,
    pub memory_reserved_used: u64,
    pub memory_unreserved_used: u64,
}

#[repr(C)]
#[derive(Default)]
pub struct EvaluationCounters {
    pub observed: AtomicBool,
    pub busy: AtomicU64,
    pub queued: AtomicU64,
    pub reserved_used: AtomicU64,
    pub trace_arca_intervals: AtomicU64,
    pub trace_arca_ns: AtomicU64,
    pub trace_fix_ns: AtomicU64,
    reserved: AtomicU64,
    unreserved_used: AtomicU64,
    revision: AtomicU64,
}

impl EvaluationCounters {
    /// Writers serialize capacity updates with the kernel's admission lock.
    pub fn set_capacity(&self, reserved: u64, unreserved_used: u64) {
        let revision = self.revision.load(Ordering::Relaxed);
        self.revision
            .store(revision.wrapping_add(1), Ordering::Relaxed);
        fence(Ordering::Release);
        self.reserved.store(reserved, Ordering::Relaxed);
        self.unreserved_used
            .store(unreserved_used, Ordering::Relaxed);
        self.revision
            .store(revision.wrapping_add(2), Ordering::Release);
    }

    pub fn capacity(&self) -> Option<(u64, u64, u64)> {
        let start = self.revision.load(Ordering::Acquire);
        if !start.is_multiple_of(2) {
            return None;
        }
        let reserved = self.reserved.load(Ordering::Relaxed);
        let reserved_used = self.reserved_used.load(Ordering::Relaxed);
        let unreserved_used = self.unreserved_used.load(Ordering::Relaxed);
        fence(Ordering::Acquire);
        (start == self.revision.load(Ordering::Relaxed)).then_some((
            reserved,
            reserved_used,
            unreserved_used,
        ))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EvaluationStep {
    pub node: Option<[u8; 16]>,
    pub sequence: u64,
    pub location: Vec<String>,
    pub task: EvaluationTask,
    pub phase: EvaluationPhase,
    pub cause: Option<EvaluationIdentity>,
    pub parents: Vec<EvaluationIdentity>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum EvaluationPhase {
    Started,
    Finished {
        elapsed_ns: u64,
        outcome: EvaluationOutcome,
        bytes: Option<u64>,
    },
    Log(String),
    Progress {
        completed: u64,
        total: u64,
    },
    Memory(EvaluationMemory),
    ScheduleStarted {
        root: Option<([u8; 32], EvaluationOperation)>,
        command: Option<(super::session::Id, u64)>,
    },
    ScheduleTiming {
        prepare_ns: u64,
        queued_ns: u64,
        running_ns: Option<u64>,
    },
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub enum EvaluationOutcome {
    Completed,
    Failed,
    Stopped,
}

impl core::fmt::Display for EvaluationOutcome {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            Self::Completed => "END",
            Self::Failed => "FAILED",
            Self::Stopped => "STOPPED",
        })
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct EvaluationTask {
    pub id: [u8; 32],
    pub title: String,
    pub operation: Option<EvaluationOperation>,
    pub transfer: Option<(Vec<String>, Vec<String>)>,
    pub transfer_peer: Option<[u8; 16]>,
    pub transfer_size: Option<u64>,
    pub name: String,
    pub callable: Option<([u8; 32], String)>,
    pub advice: BTreeMap<Vec<u8>, KnownAdvice>,
    pub issued_advice: Vec<AdviceEvent>,
    pub resumed_from: Option<[u8; 32]>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AdviceEvent {
    pub timestamp_ns: u64,
    pub target: [u8; 32],
    pub key: Vec<u8>,
    pub payload: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct KnownAdvice {
    pub payload: Vec<u8>,
    pub source: [u8; 32],
}

impl EvaluationTask {
    pub fn record_advice(&mut self, key: &[u8], payload: &[u8], source: [u8; 32]) {
        if !key.is_empty()
            && key.len() <= 128
            && (self.advice.len() < 32 || self.advice.contains_key(key))
        {
            self.advice.insert(
                key.to_vec(),
                KnownAdvice {
                    payload: payload[..payload.len().min(512)].to_vec(),
                    source,
                },
            );
        }
    }
}

/// A control message and the id that pairs a response with its request.
#[derive(Debug, Serialize, Deserialize)]
pub struct Tagged<T> {
    pub id: u64,
    pub message: T,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct FileWithLink<B> {
    pub destination: String,
    pub bytes: B,
    pub link: String,
    pub target: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub enum Request<B = Region> {
    NodeIdentity,
    SessionNext,
    SessionReply {
        connection: super::session::Id,
        request: u64,
        status: u8,
        output: Vec<u8>,
    },
    GetArgs,
    ObserveEvaluation,
    CpuTime,
    EvaluationStep(Box<EvaluationStep>),
    EvaluationProgress(EvaluationSnapshot),
    Sleep(u64),
    Exit(i32),
    Open(String, FileMode),
    Mkdir(String),
    IsDirectory(String),
    Canonicalize(String),
    SetCurrentDirectory(String),
    Rename(String, String),
    Symlink(String, String),
    ReadLink(String),
    RemoveFile(String),
    Stdio(StandardStream),
    Listen {
        ip: [u8; 4],
        port: u16,
    },
    Connect {
        host: String,
        port: u16,
    },
    OpenUri(String),
    StdioStream,
    StreamReceive {
        id: u64,
        length: usize,
    },
    StreamSend {
        id: u64,
        bytes: Vec<u8>,
    },
    StreamClose(u64),
    SshConnect {
        host: String,
        repository: String,
        scheduler: Option<String>,
    },
    ReadDirectory(String),
    Exists(String),
    /// Returns the file's contents as [`Response::Bytes`].
    ReadFile(String),
    WriteFile(String, B, FileMode),
    ReadDirectoryUri(String),
    SshSign {
        identity: String,
        namespace: String,
        message: B,
    },
    SystemCpuTime,
    EvaluationCounters {
        offset: usize,
    },
    EvaluationStatusPipe,
    EvaluationTracePipe,
    PeerHostname {
        node: [u8; 16],
        hostname: String,
    },
    /// Installs each missing file atomically, then creates its link. Stops at the first error.
    InstallFilesWithLinks {
        temporary_directory: String,
        files: Vec<FileWithLink<B>>,
    },
}

#[derive(Debug, Serialize, Deserialize)]
pub enum EvaluationStatus {
    Snapshot(EvaluationSnapshot),
    Activity {
        sample_ns: u64,
        id: [u8; 32],
        operation: EvaluationOperation,
        cause: Option<EvaluationIdentity>,
        graph: bool,
        task: Option<Box<ActiveEvaluation>>,
    },
    TraceDelegation {
        remote: EvaluationIdentity,
        parent: EvaluationIdentity,
        started: bool,
    },
    EvaluationRequested {
        input: [u8; 32],
        application: [u8; 32],
    },
    EvaluationDependency {
        parent: EvaluationIdentity,
        child: EvaluationIdentity,
    },
}

#[derive(Debug, Serialize, Deserialize)]
pub enum Response {
    NodeIdentity([u8; 16], String),
    SessionCommand(Option<super::session::Command>),
    Stream(u64),
    StreamBytes(Vec<u8>),
    Args(Vec<String>),
    Pipe(PipeData),
    Ack,
    Bool(bool),
    CpuTime(Option<u64>),
    Path(String),
    Err(IoErrorKind),
    Names(Vec<String>),
    Length(usize),
    /// A Buddy allocation whose ownership passes to the receiver.
    Bytes(Region),
    DirectoryEntries(Vec<DirectoryEntry>),
    Signature(String),
    SignatureError(String),
    SystemCpuTime(Option<u64>),
}

#[derive(Debug, Serialize, Deserialize)]
pub struct DirectoryEntry {
    pub name: Vec<u8>,
    pub kind: DirectoryEntryKind,
    pub mode: u32,
}

#[derive(Debug, Serialize, Deserialize)]
pub enum DirectoryEntryKind {
    File,
    Directory,
    Symlink(Vec<u8>),
    Unsupported,
}

/// Wire-serializable mirror of [`embedded_io::ErrorKind`], which is
/// `#[non_exhaustive]` and not `serde`-derivable. Carries a host I/O failure
/// back to the guest, where it converts into an `embedded_io::ErrorKind`.
#[derive(Debug, Copy, Clone, Serialize, Deserialize)]
pub enum IoErrorKind {
    NotFound,
    PermissionDenied,
    AlreadyExists,
    InvalidInput,
    InvalidData,
    Unsupported,
    OutOfMemory,
    Interrupted,
    Other,
}

impl From<IoErrorKind> for ErrorKind {
    fn from(e: IoErrorKind) -> Self {
        match e {
            IoErrorKind::NotFound => ErrorKind::NotFound,
            IoErrorKind::PermissionDenied => ErrorKind::PermissionDenied,
            IoErrorKind::AlreadyExists => ErrorKind::AlreadyExists,
            IoErrorKind::InvalidInput => ErrorKind::InvalidInput,
            IoErrorKind::InvalidData => ErrorKind::InvalidData,
            IoErrorKind::Unsupported => ErrorKind::Unsupported,
            IoErrorKind::OutOfMemory => ErrorKind::OutOfMemory,
            IoErrorKind::Interrupted => ErrorKind::Interrupted,
            IoErrorKind::Other => ErrorKind::Other,
        }
    }
}

#[cfg(feature = "std")]
impl From<std::io::ErrorKind> for IoErrorKind {
    fn from(e: std::io::ErrorKind) -> Self {
        match e {
            std::io::ErrorKind::NotFound => IoErrorKind::NotFound,
            std::io::ErrorKind::PermissionDenied => IoErrorKind::PermissionDenied,
            std::io::ErrorKind::AlreadyExists => IoErrorKind::AlreadyExists,
            std::io::ErrorKind::InvalidInput => IoErrorKind::InvalidInput,
            std::io::ErrorKind::InvalidData => IoErrorKind::InvalidData,
            std::io::ErrorKind::Unsupported => IoErrorKind::Unsupported,
            std::io::ErrorKind::OutOfMemory => IoErrorKind::OutOfMemory,
            std::io::ErrorKind::Interrupted => IoErrorKind::Interrupted,
            _ => IoErrorKind::Other,
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct VMToHostDoorBellData {
    pub datamatch: u64,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct PipeData {
    pub rx_ptr: usize,
    pub rx_len: usize,
    pub tx_ptr: usize,
    pub tx_len: usize,
    pub rx_avail: VMToHostDoorBellData,
    pub tx_avail: VMToHostDoorBellData,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct FileMode {
    pub read: bool,
    pub write: bool,
    pub create: bool,
    pub create_new: bool,
    pub append: bool,
    pub truncate: bool,
}

#[derive(Debug, Serialize, Deserialize)]
pub enum StandardStream {
    Stdin,
    Stdout,
    Stderr,
}
