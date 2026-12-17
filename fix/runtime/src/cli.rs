extern crate alloc;

use crate::{
    handle::*,
    repository::{Repository, RepositoryError},
};
use alloc::sync::Arc;
use alloc::{format, string::String, vec::Vec};
use common::protocol::control::{ErrorKind, StandardStream};
use kernel::{host::fs::File, kthread::KMutex};

#[derive(Debug)]
pub enum CliError {
    Usage(&'static str),
    Backend(String),
    Repository(RepositoryError),
    Handle(Error),
    Io(ErrorKind),
    Trust(crate::arca::trust::TrustError),
}
impl core::fmt::Display for CliError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Trust(error) => write!(f, "{error}"),
            Self::Backend(error) => f.write_str(error),
            Self::Usage(message) => f.write_str(message),
            Self::Repository(RepositoryError::NotInitialized) => {
                f.write_str("no Fix repository found; run 'fix init'")
            }
            Self::Repository(RepositoryError::InvalidRepository) => {
                f.write_str("invalid Fix repository")
            }
            Self::Repository(RepositoryError::InvalidLabel) => f.write_str("invalid label name"),
            Self::Repository(RepositoryError::LabelConflict) => f.write_str("label changed"),
            Self::Repository(RepositoryError::MissingLabel { name, repository }) => {
                write!(f, "label {name:?} not found in repository {repository:?}")
            }
            Self::Repository(RepositoryError::MissingObject { name, repository }) => {
                write!(f, "value {name} not found in repository {repository:?}")
            }
            Self::Repository(RepositoryError::MissingBacking { name, repository }) => {
                write!(
                    f,
                    "backing data for {name} not found in repository {repository:?}"
                )
            }
            Self::Repository(RepositoryError::NonCanonical) => {
                f.write_str("expected a canonical handle")
            }
            Self::Repository(RepositoryError::Certificate(error)) => write!(f, "{error}"),
            Self::Repository(error @ RepositoryError::AmbiguousName { .. }) => write!(f, "{error}"),
            Self::Handle(Error::WrongType)
            | Self::Repository(RepositoryError::Handle(Error::WrongType)) => {
                f.write_str("value has the wrong Fix type")
            }
            Self::Io(error) | Self::Repository(RepositoryError::Io(error)) => {
                write!(f, "I/O error: {error:?}")
            }
            Self::Handle(error) | Self::Repository(RepositoryError::Handle(error)) => {
                write!(f, "invalid handle: {error:?}")
            }
            Self::Repository(RepositoryError::Storage(error)) => {
                write!(f, "store error: {error:?}")
            }
        }
    }
}
impl From<RepositoryError> for CliError {
    fn from(error: RepositoryError) -> Self {
        Self::Repository(error)
    }
}
impl From<Error> for CliError {
    fn from(error: Error) -> Self {
        Self::Handle(error)
    }
}
impl From<ErrorKind> for CliError {
    fn from(error: ErrorKind) -> Self {
        Self::Io(error)
    }
}

pub fn configure_directory(mut arguments: &[String]) -> Result<&[String], CliError> {
    while arguments.first().is_some_and(|argument| argument == "-C") {
        let directory = arguments
            .get(1)
            .ok_or(CliError::Usage("-C requires a directory"))?;
        kernel::host::os::set_current_dir(directory)?;
        arguments = &arguments[2..];
    }
    Ok(arguments)
}

/// Writes the handle of the result, or of the `Fix.error` request that replaced it, and
/// returns the exit status saying which.
fn report(
    backend: &crate::api::Backend,
    outcome: crate::user_scheduler_driver::Outcome,
) -> Result<(u8, String), CliError> {
    let (value, status) = match outcome {
        Ok(value) => (value, 0),
        Err(request) => (request.into(), fix::FIX_ERROR_STATUS),
    };
    let value = backend.save(value)?;
    Ok((status, format!("{value}\n")))
}

pub fn run(arguments: &[String]) -> Result<u8, CliError> {
    let (no_result, arguments) = if let [flag, rest @ ..] = arguments
        && flag == "--no-result"
    {
        (true, rest)
    } else {
        (false, arguments)
    };
    let (status, output) = execute(arguments, &KMutex::new(None), None, None, None)
        .unwrap_or_else(|error| (2, format!("{error}\n")));
    if !no_result || status == 2 {
        File::stdio(StandardStream::Stdout)?.try_write_all(output.as_bytes())?;
    }
    Ok(status)
}

fn execute(
    mut arguments: &[String],
    retained: &KMutex<Option<Arc<crate::storage::repository::RepositoryStorage>>>,
    session: Option<Arc<crate::session::Scheduler>>,
    stdio: Option<u64>,
    command_id: Option<(common::protocol::session::Id, u64)>,
) -> Result<(u8, String), CliError> {
    let trust = if let [flag, contents, rest @ ..] = arguments
        && flag == "--trust"
    {
        arguments = rest;
        crate::arca::trust::Trust::parse(contents).map_err(CliError::Trust)?
    } else {
        crate::arca::trust::Trust::default()
    };
    let remotes = if let [flag, contents, rest @ ..] = arguments
        && flag == "--remotes"
    {
        arguments = rest;
        fixremote::Config::parse(contents.as_bytes())
            .map_err(|_| CliError::Usage("invalid remote configuration"))?
    } else {
        fixremote::Config::default()
    };
    let workers = if let [flag, count, rest @ ..] = arguments
        && flag == "--workers"
    {
        arguments = rest;
        count
            .parse::<usize>()
            .map_err(|_| CliError::Usage("invalid application worker count"))?
    } else {
        kernel::ncores()
    };
    let profile = if arguments.first().is_some_and(|arg| arg == "--profile") {
        arguments = &arguments[1..];
        true
    } else {
        false
    };
    let Some(command) = arguments.first().map(String::as_str) else {
        return Err(CliError::Usage("expected a command"));
    };
    let mut arguments = arguments[1..].to_vec();
    let repository = Repository::discover(".")?.with_policy(remotes.policy.clone());
    let storage = {
        let mut retained = retained.lock();
        if retained.is_none() {
            let mut storage = crate::storage::repository::RepositoryStorage::new(repository);
            for remote in &remotes.remotes {
                if let Some(path) = remote.address.strip_prefix("file://") {
                    match Repository::open(path) {
                        Ok(source) if source.path() != storage.repository().path() => {
                            storage.add_source(source.with_policy(remotes.policy.clone()));
                        }
                        Ok(_) | Err(RepositoryError::NotInitialized) => (),
                        Err(error) => return Err(error.into()),
                    }
                }
            }
            *retained = Some(alloc::sync::Arc::new(storage));
        }
        retained.as_ref().unwrap().clone()
    };
    let repository = storage.repository();
    if command == "call" {
        if workers == 0 {
            return Err(CliError::Backend(
                "local application execution is disabled (jobs=0); use a distributed scheduler"
                    .into(),
            ));
        }
        let [combination] = arguments.as_slice() else {
            return Err(CliError::Usage("expected a callable combination"));
        };
        let combination = Tree::try_from(crate::api::resolve(repository, combination)?)?;
        let backend = crate::api::Backend::new(storage, trust)
            .with_workers(workers)
            .with_profile(profile)
            .with_remotes(remotes)
            .with_session(session, stdio, command_id);
        return report(&backend, backend.call(combination));
    }
    if command == "schedule" {
        let mut todos = Vec::new();
        while arguments.first().is_some_and(|value| value == "--todo") {
            let [_, name, uri, ..] = arguments.as_slice() else {
                return Err(CliError::Usage("--todo requires a reference and URI"));
            };
            if uri.is_empty() || uri.chars().any(char::is_control) {
                return Err(CliError::Usage("invalid Todo URI"));
            }
            todos.push((
                crate::api::reference(crate::api::resolve(repository, name)?)?,
                repository.create_blob(uri.as_bytes())?,
            ));
            arguments.drain(..3);
        }
        let [combination] = arguments.as_slice() else {
            return Err(CliError::Usage("expected a scheduler combination"));
        };
        let combination = Tree::try_from(crate::api::resolve(repository, combination)?)?;
        let backend = crate::api::Backend::new(storage, trust)
            .with_workers(workers)
            .with_profile(profile)
            .with_remotes(remotes)
            .with_session(session, stdio, command_id);
        let result = backend
            .schedule(combination, todos)
            .map_err(CliError::Backend)?;
        return report(&backend, result);
    }
    if command == "evaluate" {
        let [scheduler, value, theory @ ..] = arguments.as_slice() else {
            return Err(CliError::Usage(
                "expected scheduler, input, and optional theory",
            ));
        };
        let theory = match theory {
            [] => None,
            [theory] => Some(crate::api::resolve(repository, theory)?),
            _ => {
                return Err(CliError::Usage(
                    "expected scheduler, input, and optional theory",
                ));
            }
        };
        let scheduler = Tree::try_from(crate::api::resolve(repository, scheduler)?)?;
        let value = crate::api::resolve(repository, value)?;
        let backend = crate::api::Backend::new(storage, trust)
            .with_workers(workers)
            .with_profile(profile)
            .with_remotes(remotes)
            .with_session(session, stdio, command_id);
        let (result, theory) = match theory {
            Some(theory) => backend.eval_in(value, scheduler, theory),
            None => backend.eval(value, scheduler).map(|result| (result, None)),
        }
        .map_err(CliError::Backend)?;
        let (status, mut output) = report(&backend, result)?;
        if let Some(theory) = theory {
            output.push_str(&format!("{theory}\n"));
        }
        return Ok((status, output));
    }
    Err(CliError::Usage("expected call, schedule, or evaluate"))
}

pub fn daemon(arguments: &[String]) -> Result<(), CliError> {
    let [scheduler, prefix @ ..] = arguments else {
        return Err(CliError::Usage("expected a session scheduler"));
    };
    kernel::host::os::initialize_evaluation_counters();
    kernel::memory::publish_counters();
    let scheduler = crate::session::Scheduler::new(scheduler.clone());
    let storage = Arc::new(KMutex::new(None));
    loop {
        let Some(command) = kernel::host::session::next()? else {
            return Ok(());
        };
        let mut arguments = prefix.to_vec();
        arguments.extend(command.arguments);
        let scheduler = scheduler.clone();
        let storage = storage.clone();
        kernel::kthread::spawn(move || {
            let (status, output) = execute(
                &arguments,
                &storage,
                Some(scheduler),
                command.stdio,
                Some((command.connection, command.request)),
            )
            .unwrap_or_else(|error| (2, format!("{error}\n")));
            kernel::host::session::reply(
                command.connection,
                command.request,
                status,
                output.into_bytes(),
            );
        });
    }
}
