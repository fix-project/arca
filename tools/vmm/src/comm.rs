use crate::doorbell::{HostToVMDoorBell, VMToHostDoorBell, new_vm_to_host_door_bell};
use crate::pipe::{FilePipe, GuestPipe, ListenerPipe};
use crate::session::Session;
use common::BuddyAllocator;
use common::buffer::Region;
use common::protocol::control::{FileMode, FileWithLink, PipeData};
use kvm_ioctls::VmFd;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::fd::{AsFd, AsRawFd};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Mutex, RwLock};

fn decompose_pipe(pipe: common::pipe::Pipe<VMToHostDoorBell>) -> PipeData {
    let (rx, tx, rx_avail, tx_avail) = pipe.into_inner();
    let rx = rx.into_inner();
    let tx = tx.into_inner();
    let (rx_ptr, rx_len) = Arc::into_raw_with_allocator(rx).0.to_raw_parts();
    let rx_ptr = BuddyAllocator.to_offset(rx_ptr);
    let (tx_ptr, tx_len) = Arc::into_raw_with_allocator(tx).0.to_raw_parts();
    let tx_ptr = BuddyAllocator.to_offset(tx_ptr);
    PipeData {
        rx_ptr,
        rx_len,
        tx_ptr,
        tx_len,
        rx_avail: rx_avail.into_raw_parts(),
        tx_avail: tx_avail.into_raw_parts(),
    }
}

pub fn new_pipe(
    vm: &VmFd,
    len: usize,
    next_pipe_idx: &Arc<AtomicUsize>,
    doorbell: &HostToVMDoorBell,
) -> (common::pipe::Pipe<VMToHostDoorBell>, GuestPipe) {
    let pipe_idx = next_pipe_idx.fetch_add(1, std::sync::atomic::Ordering::Release);
    let (rx_avail_vm, rx_avail_waiter) = new_vm_to_host_door_bell(vm, pipe_idx as u64 * 2);
    let (tx_avail_vm, tx_avail_waiter) = new_vm_to_host_door_bell(vm, pipe_idx as u64 * 2 + 1);

    let rx_avail_host = doorbell.clone();
    let tx_avail_host = doorbell.clone();

    let (p0, p1) = common::pipe::pipe(len, rx_avail_vm, tx_avail_vm, rx_avail_host, tx_avail_host);
    let p1 =
        GuestPipe::new(p1, rx_avail_waiter, tx_avail_waiter).with_session(doorbell.session.clone());
    (p0, p1)
}

/// State shared by the threads that answer control requests.
struct Control {
    vm: Arc<VmFd>,
    next_pipe_idx: Arc<AtomicUsize>,
    doorbell: HostToVMDoorBell,
    argv: Vec<String>,
    session: Arc<Session>,
    directory: RwLock<PathBuf>,
}

/// Answers control requests concurrently; each response carries its request's id.
pub fn control_thread(
    vm: Arc<VmFd>,
    next_pipe_idx: Arc<AtomicUsize>,
    doorbell: HostToVMDoorBell,
    argv: Vec<String>,
    pipe: GuestPipe,
    session: Arc<Session>,
    directory: PathBuf,
) {
    use common::protocol::control::*;
    let (mut reader, writer) = pipe.split();
    let writer = Arc::new(Mutex::new(writer));
    let control = Arc::new(Control {
        vm,
        next_pipe_idx,
        doorbell,
        argv,
        session: session.clone(),
        directory: RwLock::new(directory),
    });
    let (requests, queue) = std::sync::mpsc::channel::<Tagged<Request>>();
    let queue = Arc::new(Mutex::new(queue));
    let threads = std::thread::available_parallelism().map_or(1, usize::from);
    for _ in 0..threads {
        let (control, writer, queue) = (control.clone(), writer.clone(), queue.clone());
        session.spawn(move || {
            loop {
                let Ok(request) = queue.lock().unwrap().recv() else {
                    return;
                };
                if control.session.stopped() {
                    return;
                }
                if matches!(
                    request.message,
                    Request::StreamReceive { .. }
                        | Request::StreamSend { .. }
                        | Request::SessionNext
                ) {
                    let (control, writer) = (control.clone(), writer.clone());
                    control.session.clone().spawn(move || {
                        let response = Tagged {
                            id: request.id,
                            message: control.respond(request.message),
                        };
                        let _ = writer.lock().unwrap().send(&response);
                    });
                    continue;
                }
                if let Request::Sleep(milliseconds) = request.message {
                    let (control, writer) = (control.clone(), writer.clone());
                    control.session.clone().spawn(move || {
                        control
                            .session
                            .wait_for_stop(std::time::Duration::from_millis(
                                milliseconds.min(1000),
                            ));
                        let response = Tagged {
                            id: request.id,
                            message: Response::Ack,
                        };
                        let _ = writer.lock().unwrap().send(&response);
                    });
                    continue;
                }
                let message = control.respond(request.message);
                let response = Tagged {
                    id: request.id,
                    message,
                };
                if writer.lock().unwrap().send(&response).is_err() {
                    return;
                }
            }
        });
    }
    loop {
        let Ok(request) = reader.recv::<Tagged<Request>>() else {
            return;
        };
        if requests.send(request).is_err() {
            return;
        }
    }
}

impl Control {
    fn respond(
        &self,
        request: common::protocol::control::Request,
    ) -> common::protocol::control::Response {
        use common::protocol::control::*;
        match request {
            Request::StreamReceive { id, length } => match self
                .session
                .streams
                .get(id)
                .and_then(|stream| stream.receive(length))
            {
                Ok(bytes) => Response::StreamBytes(bytes),
                Err(error) => Response::Err(error.kind().into()),
            },
            Request::StreamSend { id, bytes } => match self
                .session
                .streams
                .get(id)
                .and_then(|stream| stream.send(&bytes))
            {
                Ok(length) => Response::Length(length),
                Err(error) => Response::Err(error.kind().into()),
            },
            Request::StreamClose(id) => {
                self.session.streams.close(id);
                Response::Ack
            }
            Request::SessionNext => Response::SessionCommand(
                self.session
                    .broker
                    .as_ref()
                    .and_then(|broker| broker.next()),
            ),
            Request::SessionReply {
                connection,
                request,
                status,
                output,
            } => {
                if let Some(broker) = &self.session.broker {
                    broker.reply(connection, request, status, output);
                }
                Response::Ack
            }
            Request::NodeIdentity => {
                Response::NodeIdentity(self.session.node_identity, self.session.hostname.clone())
            }
            Request::PeerHostname { node, hostname } => {
                #[cfg(feature = "tracing")]
                if let Some(broker) = self
                    .session
                    .broker
                    .as_ref()
                    .filter(|_| self.session.trace.is_some())
                {
                    broker.trace_hostname(node, &hostname);
                }
                #[cfg(not(feature = "tracing"))]
                let _ = (node, hostname);
                Response::Ack
            }
            Request::GetArgs => Response::Args(self.argv.clone()),
            Request::CpuTime => Response::CpuTime(cpu_time()),
            Request::SystemCpuTime => Response::SystemCpuTime(system_cpu_time()),
            Request::EvaluationCounters { offset } => {
                if let Some(broker) = &self.session.broker {
                    broker.register_counters(offset);
                }
                Response::Ack
            }
            Request::EvaluationStatusPipe | Request::EvaluationTracePipe => {
                let tracing = matches!(request, Request::EvaluationTracePipe);
                let Some(broker) = self.session.broker.clone() else {
                    return Response::Err(std::io::ErrorKind::Unsupported.into());
                };
                let capacity = if tracing { 256 << 10 } else { 8192 };
                let (p, q) = new_pipe(&self.vm, capacity, &self.next_pipe_idx, &self.doorbell);
                let node = self.session.node_identity;
                self.session.spawn(move || {
                    let (mut reader, _writer) = q.split();
                    while let Ok(message) = reader.recv::<EvaluationStatus>() {
                        match message {
                            EvaluationStatus::Snapshot(snapshot) => broker.progress(snapshot),
                            EvaluationStatus::Activity {
                                sample_ns,
                                id,
                                operation,
                                cause,
                                graph,
                                task,
                            } => {
                                let task = task.map(|task| *task);
                                let identity = common::protocol::control::EvaluationIdentity {
                                    node,
                                    id,
                                    operation,
                                };
                                if tracing {
                                    #[cfg(feature = "tracing")]
                                    broker.trace_activity(identity, sample_ns, task, cause, graph);
                                } else {
                                    broker.activity(identity, sample_ns, task);
                                }
                            }
                            EvaluationStatus::TraceDelegation {
                                remote,
                                parent,
                                started,
                            } => {
                                #[cfg(feature = "tracing")]
                                broker.trace_delegation(remote, parent, started);
                                #[cfg(not(feature = "tracing"))]
                                let _ = (remote, parent, started);
                            }
                            EvaluationStatus::EvaluationRequested { input, application } => {
                                #[cfg(feature = "tracing")]
                                broker.trace_evaluation_request(node, input, application);
                                #[cfg(not(feature = "tracing"))]
                                let _ = (input, application);
                            }
                            EvaluationStatus::EvaluationDependency { parent, child } => {
                                #[cfg(feature = "tracing")]
                                broker.trace_dependency(parent, child);
                                #[cfg(not(feature = "tracing"))]
                                let _ = (parent, child);
                            }
                        }
                    }
                });
                Response::Pipe(decompose_pipe(p))
            }
            Request::EvaluationStep(step) => {
                if let Some(broker) = &self.session.broker {
                    broker.step(*step, &self.session);
                } else {
                    common::progress::evaluation_step(*step);
                }
                Response::Ack
            }
            Request::ObserveEvaluation => Response::Bool(
                self.session.broker.is_some() || common::progress::observing_evaluation(),
            ),
            Request::EvaluationProgress(snapshot) => {
                if let Some(broker) = &self.session.broker {
                    broker.progress(snapshot);
                } else {
                    common::progress::evaluation_progress(snapshot);
                }
                Response::Ack
            }
            Request::Sleep(_) => unreachable!("sleep is dispatched separately"),
            Request::SshSign {
                identity,
                namespace,
                message,
            } => match sshagent::sign(&identity, &namespace, unsafe { message.as_slice() }) {
                Ok(signature) => Response::Signature(signature),
                Err(error) => Response::SignatureError(error.to_string()),
            },
            Request::Exit(code) => {
                self.session.stop(code as u8);
                Response::Ack
            }
            Request::Open(path, mode) => {
                let f = open_file(self.directory.read().unwrap().join(&path), mode);
                file_response(f, &self.vm, &self.next_pipe_idx, &self.doorbell)
            }
            Request::Exists(path) => {
                match std::fs::exists(self.directory.read().unwrap().join(path)) {
                    Ok(exists) => Response::Bool(exists),
                    Err(error) => Response::Err(error.kind().into()),
                }
            }
            Request::ReadFile(path) => match read_file(self.directory.read().unwrap().join(path)) {
                Ok(bytes) => Response::Bytes(common::buffer::Region::from_owned(bytes)),
                Err(error) => Response::Err(error.kind().into()),
            },
            Request::WriteFile(path, buffer, mode) => {
                let path = self.directory.read().unwrap().join(path);
                io_response(write_file(&path, unsafe { buffer.as_slice() }, mode))
            }
            Request::InstallFilesWithLinks {
                temporary_directory,
                files,
            } => {
                let directory = self.directory.read().unwrap().clone();
                io_response(install_files_with_links(
                    &directory,
                    &temporary_directory,
                    files,
                ))
            }
            Request::Stdio(StandardStream::Stdout) if self.session.captures_output() => {
                let (p, q) = new_pipe(&self.vm, 1024, &self.next_pipe_idx, &self.doorbell);
                let output = CapturedOutput(self.session.clone());
                self.session
                    .spawn(move || unsafe { file_thread(output, FilePipe::new(q)) });
                Response::Pipe(decompose_pipe(p))
            }
            Request::Stdio(StandardStream::Stderr) => {
                let (p, q) = new_pipe(&self.vm, 1024, &self.next_pipe_idx, &self.doorbell);
                self.session.spawn(move || unsafe {
                    file_thread(
                        Diagnostics(common::progress::Stderr::default()),
                        FilePipe::new(q),
                    )
                });
                Response::Pipe(decompose_pipe(p))
            }
            Request::Stdio(stream) => {
                let fd = match stream {
                    StandardStream::Stdin | StandardStream::Stdout if self.session.has_stdio() => {
                        self.session.stdio().unwrap()
                    }
                    StandardStream::Stdin => std::io::stdin().as_fd().try_clone_to_owned(),
                    StandardStream::Stdout => std::io::stdout().as_fd().try_clone_to_owned(),
                    StandardStream::Stderr => std::io::stderr().as_fd().try_clone_to_owned(),
                };
                file_response(
                    fd.map(File::from),
                    &self.vm,
                    &self.next_pipe_idx,
                    &self.doorbell,
                )
            }
            Request::IsDirectory(path) => {
                match std::fs::metadata(self.directory.read().unwrap().join(path)) {
                    Ok(metadata) => Response::Bool(metadata.is_dir()),
                    Err(e) => Response::Err(e.kind().into()),
                }
            }
            Request::ReadDirectory(path) => {
                let names = std::fs::read_dir(self.directory.read().unwrap().join(path)).and_then(
                    |entries| {
                        entries
                            .map(|entry| {
                                entry?.file_name().into_string().map_err(|_| {
                                    std::io::Error::from(std::io::ErrorKind::InvalidData)
                                })
                            })
                            .collect::<std::io::Result<Vec<_>>>()
                    },
                );
                match names {
                    Ok(names) => Response::Names(names),
                    Err(e) => Response::Err(e.kind().into()),
                }
            }
            Request::ReadDirectoryUri(uri) => match read_directory_uri(&uri) {
                Ok(entries) => Response::DirectoryEntries(entries),
                Err(error) => Response::Err(error.kind().into()),
            },
            Request::Canonicalize(path) => {
                match std::fs::canonicalize(self.directory.read().unwrap().join(path)) {
                    Ok(path) => match path.into_os_string().into_string() {
                        Ok(path) => Response::Path(path),
                        Err(_) => Response::Err(IoErrorKind::InvalidData),
                    },
                    Err(e) => Response::Err(e.kind().into()),
                }
            }
            Request::SetCurrentDirectory(path) => io_response((|| {
                let path = std::fs::canonicalize(self.directory.read().unwrap().join(path))?;
                if !path.is_dir() {
                    return Err(std::io::ErrorKind::NotADirectory.into());
                }
                *self.directory.write().unwrap() = path;
                Ok(())
            })()),
            Request::Rename(from, to) => io_response(std::fs::rename(
                self.directory.read().unwrap().join(from),
                self.directory.read().unwrap().join(to),
            )),
            Request::Symlink(target, path) => io_response(std::os::unix::fs::symlink(
                target,
                self.directory.read().unwrap().join(path),
            )),
            Request::RemoveFile(path) => io_response(std::fs::remove_file(
                self.directory.read().unwrap().join(path),
            )),
            Request::ReadLink(path) => {
                match std::fs::read_link(self.directory.read().unwrap().join(path)) {
                    Ok(target) => match target.into_os_string().into_string() {
                        Ok(target) => Response::Path(target),
                        Err(_) => Response::Err(IoErrorKind::InvalidData),
                    },
                    Err(e) => Response::Err(e.kind().into()),
                }
            }
            Request::Mkdir(path) => {
                match std::fs::create_dir_all(self.directory.read().unwrap().join(path)) {
                    Ok(()) => Response::Ack,
                    Err(e) => Response::Err(e.kind().into()),
                }
            }
            Request::Listen { ip, port } => {
                let listener = match TcpListener::bind(SocketAddr::from((ip, port))) {
                    Ok(listener) => listener,
                    Err(error) => return Response::Err(error.kind().into()),
                };
                let (p, q) = new_pipe(&self.vm, 1024, &self.next_pipe_idx, &self.doorbell);
                let doorbell = self.doorbell.clone();
                self.session.spawn(move || {
                    listener_thread(doorbell, listener, ListenerPipe::new(q));
                });
                Response::Pipe(decompose_pipe(p))
            }
            Request::StdioStream => match self.session.stdio() {
                Some(Ok(fd)) => {
                    let stream = std::os::unix::net::UnixStream::from(fd);
                    self.stream_response(stream.try_clone().and_then(|reader| {
                        crate::stream::Stream::new(reader, stream, self.session.clone(), None)
                    }))
                }
                Some(Err(error)) => Response::Err(error.kind().into()),
                None => Response::Err(IoErrorKind::Unsupported),
            },
            Request::SshConnect {
                host,
                repository,
                scheduler,
            } => {
                if host.is_empty() || host.starts_with('-') || repository.is_empty() {
                    return Response::Err(IoErrorKind::InvalidInput);
                }
                let path = quote_remote_path(&repository);
                let mut command = Command::new("ssh");
                command
                    .arg("-T")
                    .arg("--")
                    .arg(&host)
                    .args(["fix", "-C", &path]);
                let session_id = self
                    .session
                    .session_id
                    .iter()
                    .map(|byte| format!("{byte:02x}"))
                    .collect::<String>();
                if let Some(scheduler) = scheduler {
                    command
                        .arg("--config")
                        .arg(quote_remote_path(&format!("scheduler={scheduler}")));
                }
                match command
                    .args(["serve", "--stdio", "--session-id", &session_id])
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()
                {
                    Ok(mut child) => {
                        let stderr = Cancellable {
                            inner: child.stderr.take().unwrap(),
                            session: self.session.clone(),
                        };
                        common::progress::forward_stderr(stderr);
                        let input = child.stdin.take().unwrap();
                        let output = child.stdout.take().unwrap();
                        self.stream_response(crate::stream::Stream::new(
                            output,
                            input,
                            self.session.clone(),
                            Some(child),
                        ))
                    }
                    Err(error) => Response::Err(error.kind().into()),
                }
            }
            Request::OpenUri(uri) => match open_uri(&uri) {
                Ok(body) => self.stream_response(crate::stream::Stream::read_only(body)),
                Err(error) => Response::Err(error.kind().into()),
            },
            Request::Connect { host, port } => match TcpStream::connect((host.as_str(), port)) {
                Ok(stream) => {
                    self.stream_response(crate::stream::Stream::tcp(stream, self.session.clone()))
                }
                Err(error) => Response::Err(error.kind().into()),
            },
        }
    }
    fn stream_response(
        &self,
        stream: std::io::Result<crate::stream::Stream>,
    ) -> common::protocol::control::Response {
        use common::protocol::control::Response;
        match stream {
            Ok(stream) => Response::Stream(self.session.streams.insert(stream)),
            Err(error) => Response::Err(error.kind().into()),
        }
    }
}

fn open_file(
    path: impl AsRef<Path>,
    mode: common::protocol::control::FileMode,
) -> std::io::Result<File> {
    OpenOptions::new()
        .read(mode.read)
        .write(mode.write)
        .create(mode.create)
        .create_new(mode.create_new)
        .append(mode.append)
        .truncate(mode.truncate)
        .open(path)
}

fn write_file(path: &Path, bytes: &[u8], mode: FileMode) -> std::io::Result<()> {
    let create_new = mode.create_new;
    let mut file = open_file(path, mode)?;
    let result = file.write_all(bytes);
    if create_new && result.is_err() {
        let _ = std::fs::remove_file(path);
    }
    result
}

fn install_files_with_links(
    directory: &Path,
    temporary_directory: &str,
    files: Vec<FileWithLink<Region>>,
) -> std::io::Result<()> {
    use std::io::ErrorKind;
    use std::os::unix::fs::symlink;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);
    let temporary_directory = directory.join(temporary_directory);
    for file in files {
        let destination = directory.join(file.destination);
        if !std::fs::exists(&destination)? {
            let bytes = unsafe { file.bytes.as_slice() };
            let temporary = loop {
                let index = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
                let temporary = temporary_directory.join(format!(".tmp-{index}"));
                let mode = FileMode {
                    write: true,
                    create_new: true,
                    ..Default::default()
                };
                match write_file(&temporary, bytes, mode) {
                    Ok(()) => break temporary,
                    Err(error) if error.kind() == ErrorKind::AlreadyExists => (),
                    Err(error) => return Err(error),
                }
            };
            if let Err(error) = std::fs::rename(&temporary, destination) {
                let _ = std::fs::remove_file(&temporary);
                return Err(error);
            }
        }
        let link = directory.join(file.link);
        if let Err(error) = symlink(&file.target, &link) {
            if error.kind() != ErrorKind::AlreadyExists {
                return Err(error);
            }
            let target = std::fs::read_link(&link)?;
            if target.to_str().ok_or(ErrorKind::InvalidData)? != file.target {
                return Err(error);
            }
        }
    }
    Ok(())
}

fn read_file(path: impl AsRef<Path>) -> std::io::Result<Box<[u8], BuddyAllocator>> {
    let mut file = File::open(path)?;
    let length = usize::try_from(file.metadata()?.len())
        .map_err(|_| std::io::Error::from(std::io::ErrorKind::OutOfMemory))?;
    let mut bytes = Vec::new_in(BuddyAllocator);
    bytes
        .try_reserve_exact(length)
        .map_err(|_| std::io::Error::from(std::io::ErrorKind::OutOfMemory))?;
    loop {
        if bytes.len() == bytes.capacity() {
            let mut next = [0];
            match file.read(&mut next) {
                Ok(0) => return Ok(bytes.into_boxed_slice()),
                Ok(_) => {
                    bytes
                        .try_reserve(bytes.capacity().max(4096))
                        .map_err(|_| std::io::Error::from(std::io::ErrorKind::OutOfMemory))?;
                    bytes.push(next[0]);
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            }
        }
        let mut spare = std::io::BorrowedBuf::from(bytes.spare_capacity_mut());
        match file.read_buf(spare.unfilled()) {
            Ok(()) => (),
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
        let read = spare.len();
        if read == 0 {
            return Ok(bytes.into_boxed_slice());
        }
        unsafe { bytes.set_len(bytes.len() + read) };
    }
}

fn io_response(result: std::io::Result<()>) -> common::protocol::control::Response {
    use common::protocol::control::Response;
    match result {
        Ok(()) => Response::Ack,
        Err(e) => Response::Err(e.kind().into()),
    }
}

fn file_response(
    file: std::io::Result<File>,
    vm: &Arc<VmFd>,
    next_pipe_idx: &Arc<AtomicUsize>,
    doorbell: &HostToVMDoorBell,
) -> common::protocol::control::Response {
    use common::protocol::control::Response;
    match file {
        Ok(file) => {
            let (p, q) = new_pipe(vm, 1024, next_pipe_idx, doorbell);
            let session = doorbell.session.as_ref().unwrap();
            let file = Cancellable {
                inner: file,
                session: session.clone(),
            };
            session.spawn(move || unsafe { file_thread(file, FilePipe::new(q)) });
            Response::Pipe(decompose_pipe(p))
        }
        Err(e) => Response::Err(e.kind().into()),
    }
}

/// # Safety
/// The peer must hold each region alive until its response, exclusively for reads
/// and immutably for writes.
pub unsafe fn file_thread(mut file: impl Read + Write + Seek, mut pipe: FilePipe) {
    use common::protocol::file::*;
    loop {
        let Ok(request) = pipe.recv() else {
            return;
        };
        let response = match request {
            Request::Read(mut buffer) => match file.read(unsafe { buffer.as_mut_slice() }) {
                Ok(len) => Response::Length(len),
                Err(e) => Response::Err(e.kind().into()),
            },
            Request::Write(bytes) => match file.write(unsafe { bytes.as_slice() }) {
                Ok(len) => Response::Length(len),
                Err(e) => Response::Err(e.kind().into()),
            },
            Request::Seek(whence) => {
                let from = match whence {
                    Whence::Start(x) => SeekFrom::Start(x),
                    Whence::Current(x) => SeekFrom::Current(x),
                    Whence::End(x) => SeekFrom::End(x),
                };
                match file.seek(from) {
                    Ok(offset) => Response::Offset(offset),
                    Err(e) => Response::Err(e.kind().into()),
                }
            }
            Request::Close => {
                let _ = pipe.send(&Response::Ack);
                return;
            }
        };
        if pipe.send(&response).is_err() {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use common::{
        BuddyAllocator,
        buffer::{Buffer, Region},
        protocol::file::Request,
        refcnt::RefCnt,
    };

    #[test]
    fn publication_keeps_the_successful_prefix_and_can_be_retried() {
        use common::protocol::control::FileWithLink;
        use std::{fs, io::ErrorKind, os::unix::fs::symlink};

        let directory = std::env::var_os("TEST_TMPDIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(std::env::temp_dir)
            .join(format!("publication-{}", std::process::id()));
        fs::create_dir_all(directory.join("data")).unwrap();
        fs::create_dir_all(directory.join("objects")).unwrap();
        symlink("../data/wrong", directory.join("objects/second")).unwrap();

        let bytes = Buffer::from(Box::new_in(*b"object", BuddyAllocator));
        let files = || {
            ["first", "second", "third"]
                .into_iter()
                .map(|name| FileWithLink {
                    destination: format!("data/{name}"),
                    bytes: postcard::from_bytes(&postcard::to_allocvec(&bytes.slice(..)).unwrap())
                        .unwrap(),
                    link: format!("objects/{name}"),
                    target: format!("../data/{name}"),
                })
                .collect()
        };

        let error = super::install_files_with_links(&directory, "data", files()).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::AlreadyExists);
        assert_eq!(
            fs::read(directory.join("objects/first")).unwrap(),
            *b"object"
        );
        assert_eq!(fs::read(directory.join("data/second")).unwrap(), *b"object");
        assert!(!directory.join("data/third").exists());

        fs::remove_file(directory.join("objects/second")).unwrap();
        super::install_files_with_links(&directory, "data", files()).unwrap();
        for name in ["first", "second", "third"] {
            assert_eq!(
                fs::read(directory.join("objects").join(name)).unwrap(),
                *b"object",
            );
        }
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn buffers_lend_unique_and_shared_storage() {
        let mut unique = Buffer::from(Box::new_in([0u8; 4096], BuddyAllocator));
        let request = Request::Read(unique.slice_mut(..));
        let encoded = postcard::to_allocvec(&request).unwrap();
        let Request::Read(mut region) = postcard::from_bytes::<Request>(&encoded).unwrap() else {
            panic!("expected read");
        };
        unsafe { region.as_mut_slice() }.fill(0xa5);
        assert_eq!(*unique, [0xa5; 4096]);

        let shared: RefCnt<_> = unique.into_inner().into();
        let request = Request::Write(Buffer::from(shared.clone()));
        let encoded = postcard::to_allocvec(&request).unwrap();
        let Request::Write(region) = postcard::from_bytes::<Request>(&encoded).unwrap() else {
            panic!("expected write");
        };
        assert_eq!(unsafe { region.as_slice() }, &*shared);
        drop(request);

        let shared = Buffer::from(shared);
        let empty = postcard::to_allocvec(&shared.slice(..0)).unwrap();
        let region: Region = postcard::from_bytes(&empty).unwrap();
        assert!(unsafe { region.as_slice() }.is_empty());
    }

    #[test]
    fn buffer_ranges_are_checked_before_access() {
        for (offset, len) in [(BuddyAllocator.len(), 1), (usize::MAX, 2)] {
            let encoded = postcard::to_allocvec(&(offset, len)).unwrap();
            let region: Region = postcard::from_bytes(&encoded).unwrap();
            assert!(std::panic::catch_unwind(|| unsafe { region.as_slice() }).is_err());
        }
    }
}

pub fn listener_thread(doorbell: HostToVMDoorBell, listener: TcpListener, mut pipe: ListenerPipe) {
    use common::protocol::listener::*;
    loop {
        let Ok(request) = pipe.recv() else {
            return;
        };
        let response = match request {
            Request::Accept => {
                let session = doorbell.session.as_ref().unwrap();
                if session.wait(listener.as_raw_fd(), libc::POLLIN).is_err() {
                    return;
                }
                let (stream, _) = match listener.accept() {
                    Ok(connection) => connection,
                    Err(error) => {
                        if pipe.send(&Response::Err(error.kind().into())).is_err() {
                            return;
                        }
                        continue;
                    }
                };
                match crate::stream::Stream::tcp(stream, session.clone()) {
                    Ok(stream) => {
                        let stream = if let Some(broker) = &session.broker {
                            broker.observe_stream(stream, session)
                        } else {
                            stream
                        };
                        Response::Stream(session.streams.insert(stream))
                    }
                    Err(error) => Response::Err(error.kind().into()),
                }
            }
            Request::Close => {
                let _ = pipe.send(&Response::Ack);
                return;
            }
            Request::LocalAddress => match listener.local_addr() {
                Ok(SocketAddr::V4(address)) => {
                    Response::Address(address.ip().octets(), address.port())
                }
                Ok(SocketAddr::V6(_)) => Response::Err(std::io::ErrorKind::Unsupported.into()),
                Err(error) => Response::Err(error.kind().into()),
            },
        };
        if pipe.send(&response).is_err() {
            return;
        }
    }
}

fn open_uri(uri: &str) -> std::io::Result<Box<dyn Read + Send>> {
    if let Some((scheme, _)) = uri.split_once(':')
        && scheme.eq_ignore_ascii_case("file")
    {
        return Ok(Box::new(File::open(file_uri_path(uri)?)?));
    }
    let parsed: ureq::http::Uri = uri.parse().map_err(|_| std::io::ErrorKind::InvalidInput)?;
    if !matches!(parsed.scheme_str(), Some("http" | "https")) {
        return Err(std::io::ErrorKind::Unsupported.into());
    }
    let response = ureq::get(uri).call().map_err(std::io::Error::other)?;
    Ok(Box::new(response.into_body().into_reader()))
}

fn file_uri_path(uri: &str) -> std::io::Result<std::path::PathBuf> {
    use std::io::ErrorKind::{InvalidInput, Unsupported};
    use std::os::unix::ffi::OsStringExt;

    let (scheme, path) = uri.split_once(':').ok_or(InvalidInput)?;
    if !scheme.eq_ignore_ascii_case("file") {
        return Err(Unsupported.into());
    }
    let path = if let Some(authority) = path.strip_prefix("//") {
        let (host, _) = authority.split_once('/').ok_or(InvalidInput)?;
        if !host.is_empty() && !host.eq_ignore_ascii_case("localhost") {
            return Err(Unsupported.into());
        }
        &authority[host.len()..]
    } else {
        path
    };
    if !path.starts_with('/') || path.contains(['?', '#']) {
        return Err(InvalidInput.into());
    }
    let mut bytes = path.bytes();
    let mut decoded = Vec::with_capacity(path.len());
    while let Some(byte) = bytes.next() {
        decoded.push(if byte == b'%' {
            let high = char::from(bytes.next().ok_or(InvalidInput)?)
                .to_digit(16)
                .ok_or(InvalidInput)?;
            let low = char::from(bytes.next().ok_or(InvalidInput)?)
                .to_digit(16)
                .ok_or(InvalidInput)?;
            (high * 16 + low) as u8
        } else {
            byte
        });
    }
    Ok(std::ffi::OsString::from_vec(decoded).into())
}

fn read_directory_uri(
    uri: &str,
) -> std::io::Result<Vec<common::protocol::control::DirectoryEntry>> {
    use common::protocol::control::{DirectoryEntry, DirectoryEntryKind};
    use std::os::unix::{ffi::OsStringExt, fs::PermissionsExt};
    std::fs::read_dir(file_uri_path(uri)?)?
        .map(|entry| {
            let entry = entry?;
            let metadata = entry.metadata()?;
            let filetype = metadata.file_type();
            let kind = if filetype.is_symlink() {
                DirectoryEntryKind::Symlink(
                    std::fs::read_link(entry.path())?
                        .into_os_string()
                        .into_vec(),
                )
            } else if filetype.is_dir() {
                DirectoryEntryKind::Directory
            } else if filetype.is_file() {
                DirectoryEntryKind::File
            } else {
                DirectoryEntryKind::Unsupported
            };
            Ok(DirectoryEntry {
                name: entry.file_name().into_vec(),
                kind,
                mode: metadata.permissions().mode() & 0o7777,
            })
        })
        .collect()
}

fn quote_remote_path(path: &str) -> String {
    format!("'{}'", path.replace('\'', "'\\''"))
}

#[cfg(test)]
#[test]
fn ssh_repository_path_is_one_shell_argument() {
    let path = "/srv/Fix repo'; echo unexpected";
    let output = Command::new("sh")
        .arg("-c")
        .arg(format!("printf %s {}", quote_remote_path(path)))
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(output.stdout, path.as_bytes());
}

#[cfg(test)]
mod stream_tests {
    use crate::stream::Stream;
    use std::io::{Read, Write};

    #[test]
    fn uri_stream_decodes_http_and_reports_eof() {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut byte = [0];
            while !request.ends_with(b"\r\n\r\n") {
                stream.read_exact(&mut byte).unwrap();
                request.push(byte[0]);
            }
            stream.write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n").unwrap();
        });
        let stream =
            Stream::read_only(super::open_uri(&format!("http://{address}/source")).unwrap())
                .unwrap();
        let mut body = Vec::new();
        loop {
            let bytes = stream.receive(65536).unwrap();
            if bytes.is_empty() {
                break;
            }
            body.extend(bytes);
        }
        assert_eq!(body, b"hello world");
        assert!(stream.receive(16).unwrap().is_empty());
        assert!(stream.send(&[1]).is_err());
        server.join().unwrap();
        assert_eq!(
            super::open_uri("ftp://example.invalid/source")
                .err()
                .unwrap()
                .kind(),
            std::io::ErrorKind::Unsupported
        );
    }

    #[test]
    fn file_uri_stream_reads_encoded_local_paths() {
        let directory = std::env::var_os("TEST_TMPDIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(std::env::temp_dir)
            .join(format!("file-uri-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("source #%?.bin");
        let contents = [0, 255, 1, 2, 3];
        std::fs::write(&path, contents).unwrap();
        let encoded = path
            .to_str()
            .unwrap()
            .replace('%', "%25")
            .replace(' ', "%20")
            .replace('#', "%23")
            .replace('?', "%3F");
        for uri in [
            format!("file://{encoded}"),
            format!("file://localhost{encoded}"),
            format!("file:{encoded}"),
        ] {
            let stream = Stream::read_only(super::open_uri(&uri).unwrap()).unwrap();
            let mut bytes = Vec::new();
            loop {
                let part = stream.receive(65536).unwrap();
                if part.is_empty() {
                    break;
                }
                bytes.extend(part);
            }
            assert_eq!(bytes, contents);
            assert!(stream.receive(16).unwrap().is_empty());
            assert!(stream.send(&[1]).is_err());
        }
        for uri in [
            "file:relative",
            "file:///bad%",
            "file:///bad%zz",
            "file:///path#fragment",
            "file:///path?query",
        ] {
            assert_eq!(
                super::open_uri(uri).err().unwrap().kind(),
                std::io::ErrorKind::InvalidInput
            );
        }
        assert_eq!(
            super::open_uri("file://remote.invalid/path")
                .err()
                .unwrap()
                .kind(),
            std::io::ErrorKind::Unsupported
        );
        std::fs::remove_dir_all(directory).unwrap();
    }
}

struct Cancellable<T> {
    inner: T,
    session: Arc<Session>,
}
impl<T: Read + AsRawFd> Read for Cancellable<T> {
    fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
        if bytes.is_empty() {
            return Ok(0);
        }
        self.session.wait(self.inner.as_raw_fd(), libc::POLLIN)?;
        self.inner.read(bytes)
    }
}
impl<T: Write + AsRawFd> Write for Cancellable<T> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if bytes.is_empty() {
            return Ok(0);
        }
        self.session.wait(self.inner.as_raw_fd(), libc::POLLOUT)?;
        self.inner.write(bytes)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}
impl<T: Seek> Seek for Cancellable<T> {
    fn seek(&mut self, from: SeekFrom) -> std::io::Result<u64> {
        self.inner.seek(from)
    }
}
struct CapturedOutput(Arc<Session>);
impl Write for CapturedOutput {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.write_output(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
impl Read for CapturedOutput {
    fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
        Err(std::io::ErrorKind::Unsupported.into())
    }
}
impl Seek for CapturedOutput {
    fn seek(&mut self, _: SeekFrom) -> std::io::Result<u64> {
        Err(std::io::ErrorKind::Unsupported.into())
    }
}

struct Diagnostics(common::progress::Stderr);
impl Write for Diagnostics {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.write(bytes)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.0.flush()
    }
}
impl Read for Diagnostics {
    fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
        Err(std::io::ErrorKind::Unsupported.into())
    }
}
impl Seek for Diagnostics {
    fn seek(&mut self, _: SeekFrom) -> std::io::Result<u64> {
        Err(std::io::ErrorKind::Unsupported.into())
    }
}

pub(crate) fn cpu_time() -> Option<u64> {
    let mut time = core::mem::MaybeUninit::<libc::timespec>::uninit();
    unsafe {
        (libc::clock_gettime(libc::CLOCK_PROCESS_CPUTIME_ID, time.as_mut_ptr()) == 0).then(|| {
            let time = time.assume_init();
            time.tv_sec as u64 * 1_000_000_000 + time.tv_nsec as u64
        })
    }
}

pub(crate) fn system_cpu_time() -> Option<u64> {
    let mut usage = core::mem::MaybeUninit::<libc::rusage>::uninit();
    unsafe {
        (libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) == 0).then(|| {
            let time = usage.assume_init().ru_stime;
            time.tv_sec as u64 * 1_000_000_000 + time.tv_usec as u64 * 1_000
        })
    }
}

#[cfg(test)]
mod cpu_clock_tests {
    #[test]
    fn cpu_clock_counts_execution_and_excludes_sleep() {
        if std::env::var_os("FIX_CPU_CLOCK_PROBE").is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "comm::cpu_clock_tests::cpu_clock_counts_execution_and_excludes_sleep",
                    "--nocapture",
                ])
                .env("FIX_CPU_CLOCK_PROBE", "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        let before = super::cpu_time().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(250));
        let after = super::cpu_time().unwrap();
        assert!(
            after - before < 50_000_000,
            "sleep counted as CPU time: {} ns",
            after - before
        );
        while super::cpu_time().unwrap() - after < 40_000_000 {
            std::hint::spin_loop();
        }
        assert!(super::cpu_time().unwrap() - after >= 40_000_000);
    }
}
