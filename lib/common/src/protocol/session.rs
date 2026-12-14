extern crate alloc;
use alloc::{boxed::Box, string::String, vec::Vec};
use serde::{Deserialize, Serialize};

pub type Id = [u8; 16];

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Settings {
    pub id: Id,
    pub repository: String,
    pub workers: usize,
    pub memory: usize,
    pub scheduler: String,
    pub arguments: Vec<String>,
    pub profile: Option<String>,
    pub trace_file: Option<String>,
    pub telemetry: Option<String>,
}

impl Settings {
    pub fn recording_trace(&self) -> bool {
        self.trace_file.is_some() || self.telemetry.is_some()
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub enum Request {
    Create(Settings),
    Close,
    Join,
    Attach {
        session: Id,
        connection: Id,
    },
    Execute {
        request: u64,
        arguments: Vec<String>,
        stdio: bool,
        trace_invocation: Option<String>,
    },
    Compatible(Settings),
    Status,
}

#[derive(Debug, Serialize, Deserialize)]
pub enum Response {
    Opened {
        settings: Settings,
        connection: Id,
        node: Id,
    },
    Attached,
    Closing {
        last: bool,
    },
    Error(String),
    Finished {
        request: u64,
        status: u8,
        output: Vec<u8>,
    },
    Progress(super::control::EvaluationSnapshot),
    Step(Box<super::control::EvaluationStep>),
    Diagnostic(Vec<u8>),
    Status(super::control::TopSnapshot),
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Command {
    pub connection: Id,
    pub request: u64,
    pub arguments: Vec<String>,
    pub stdio: Option<u64>,
}
