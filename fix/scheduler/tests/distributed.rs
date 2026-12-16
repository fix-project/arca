use fixcertificates::Policy;
use fixhandle::{Blob, Handle, Object, Tree};
use fixremote::Remote;
use fixremote_testing::Agent;
use fixrepository::Repository;
use std::{
    io::{BufRead, BufReader, Read},
    path::{Path, PathBuf},
    process::{Child, ChildStderr, Command, Stdio},
};

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(std::env::var_os("TEST_SRCDIR").unwrap())
        .join(std::env::var_os("TEST_WORKSPACE").unwrap())
        .join(name)
}

fn seed(directory: &Path, scheduler: &str) -> Repository {
    seed_with(directory, scheduler, &[])
}

fn seed_with(directory: &Path, scheduler: &str, programs: &[(&str, &str)]) -> Repository {
    std::fs::create_dir_all(directory.join("toolchain")).unwrap();
    let output = Command::new(fixture(env!("SEED")))
        .args(["create", "."])
        .arg(fixture(env!("COMPILER")))
        .arg(fixture(env!("ADD")))
        .arg(fixture(env!("ADD")))
        .arg("toolchain")
        .arg(format!("scheduler={}", fixture(scheduler).display()))
        .arg(format!("add={}", fixture(env!("ADD")).display()))
        .arg(format!("advisor={}", fixture(env!("ADVISOR")).display()))
        .arg(format!("fanout={}", fixture(env!("FANOUT")).display()))
        .arg(format!("work={}", fixture(env!("WORK")).display()))
        .args(
            programs
                .iter()
                .map(|(label, path)| format!("{label}={}", fixture(path).display())),
        )
        .arg(format!(
            "continuation={}",
            fixture(env!("CONTINUATION")).display()
        ))
        .current_dir(directory)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Repository::open(directory.join(".fix").to_str().unwrap()).unwrap()
}

struct Worker {
    child: Child,
    logs: BufReader<ChildStderr>,
    startup: String,
}
impl Drop for Worker {
    fn drop(&mut self) {
        self.child.kill().unwrap();
        self.child.wait().unwrap();
        let mut logs = std::mem::take(&mut self.startup);
        self.logs.read_to_string(&mut logs).unwrap();
        if !logs.is_empty() {
            eprintln!("worker: {logs}");
        }
    }
}

fn configuration(path: &Path, agent: &Agent, compiler: &str, peers: &[String]) {
    std::fs::create_dir_all(path).unwrap();
    fixcertificates::linux::write_config(
        &path.join("config"),
        &fixcertificates::linux::Config {
            identities: agent.public_keys.clone(),
            ..Default::default()
        },
    )
    .unwrap();
    std::fs::write(
        path.join("authorized_keys"),
        agent
            .public_keys
            .iter()
            .chain(peers)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n"),
    )
    .unwrap();
    std::fs::write(path.join("trusted_compilers"), compiler).unwrap();
}

fn sign_seed(directory: &Path, agent: &Agent, sign_on_import: bool) {
    let archive = directory.join("unsigned.tar");
    assert!(
        Command::new("tar")
            .args(["-cf"])
            .arg(&archive)
            .args([".fix"])
            .current_dir(directory)
            .status()
            .unwrap()
            .success()
    );
    let command = |arguments: &[&str]| {
        Command::new(fixture(env!("FIX")))
            .args(arguments)
            .current_dir(directory)
            .env("FIX_CONFIG_DIR", directory.join("user"))
            .env("SSH_AUTH_SOCK", &agent.socket)
            .env_remove("FIX_UNSIGNED")
            .env_remove("FIX_TRUST")
            .output()
            .unwrap()
    };
    let mut arguments = vec!["import", archive.to_str().unwrap()];
    if sign_on_import {
        arguments.push("--sign");
    }
    let imported = command(&arguments);
    assert!(
        imported.status.success(),
        "{}",
        String::from_utf8_lossy(&imported.stderr)
    );
    if !sign_on_import {
        assert!(!command(&["plumbing", "read-tree", "add"]).status.success());
        let signed = command(&["sign", "add"]);
        assert!(
            signed.status.success(),
            "{}",
            String::from_utf8_lossy(&signed.stderr)
        );
        assert!(command(&["plumbing", "read-tree", "add"]).status.success());
        let signed = command(&["sign", "--all"]);
        assert!(
            signed.status.success(),
            "{}",
            String::from_utf8_lossy(&signed.stderr)
        );
    }
}

struct Directory(PathBuf);
impl Drop for Directory {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).unwrap();
    }
}

fn run(
    source: &Path,
    agent: &Agent,
    request: Handle,
    remote: Option<(&str, &str)>,
) -> std::process::Output {
    run_with_resources(source, agent, request, remote, 2, 4096)
}

fn run_with_resources(
    source: &Path,
    agent: &Agent,
    request: Handle,
    remote: Option<(&str, &str)>,
    jobs: u64,
    memory_mib: u64,
) -> std::process::Output {
    let mut command = Command::new(fixture(env!("FIX")));
    if let Some((name, address)) = remote {
        command
            .arg("--config")
            .arg(format!("remote.{name}.url={address}"));
    }
    command
        .args([
            "--config",
            "summarize=true",
            "--config",
            &format!("memory={memory_mib}"),
            "--config",
            &format!("jobs={jobs}"),
            "plumbing",
            "schedule",
        ])
        .arg(request.to_string())
        .current_dir(source)
        .env("SSH_AUTH_SOCK", &agent.socket)
        .env("FIX_CONFIG_DIR", source.join("user"))
        .env_remove("FIX_TRUST")
        .env_remove("FIX_UNSIGNED")
        .env_remove("BUILD_WORKSPACE_DIRECTORY")
        .output()
        .unwrap()
}

fn returned(repository: &Repository, output: std::process::Output) -> Tree {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let name = String::from_utf8(output.stdout).unwrap();
    let mut bytes = [0; 32];
    hex::decode_to_slice(name.trim(), &mut bytes).unwrap();
    Tree::try_from(repository.lookup(&bytes).unwrap()).unwrap()
}

fn start_worker(
    worker_dir: &Path,
    worker_agent: &Agent,
    jobs: u64,
    memory: u64,
) -> (Worker, String) {
    let mut child = Command::new(fixture(env!("FIX")))
        .args([
            "--config",
            &format!("memory={memory}"),
            "--config",
            &format!("jobs={jobs}"),
            "serve",
            "--listen",
            "127.0.0.1:0",
        ])
        .current_dir(worker_dir)
        .env("SSH_AUTH_SOCK", &worker_agent.socket)
        .env("FIX_CONFIG_DIR", worker_dir.join("user"))
        .env_remove("FIX_TRUST")
        .env_remove("FIX_UNSIGNED")
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut logs = BufReader::new(child.stderr.take().unwrap());
    let mut line = String::new();
    let mut startup = String::new();
    let address = loop {
        line.clear();
        assert!(
            logs.read_line(&mut line).unwrap() > 0,
            "worker exited before listening: {startup}"
        );
        startup.push_str(&line);
        if let Some(address) = line.trim().strip_prefix("listening on ") {
            break address.to_string();
        }
    };
    (
        Worker {
            child,
            logs,
            startup,
        },
        address,
    )
}

#[test]
fn remote_evaluation_requires_trust_and_returns_a_coupon_for_the_original_input() {
    let directory = std::env::temp_dir().join(format!("fix-distributed-{}", std::process::id()));
    std::fs::create_dir(&directory).unwrap();
    let _cleanup = Directory(directory.clone());
    let source_dir = directory.join("coordinator");
    let worker_dir = directory.join("worker");
    seed(&source_dir, env!("DISTRIBUTED"));
    seed(&worker_dir, env!("SERIAL"));
    let client_agent = Agent::with_keys(&directory.join("client-agent"), &[31, 32]);
    let worker_agent = Agent::with_keys(&directory.join("worker-agent"), &[37, 38]);
    let compiler = std::fs::read_to_string(source_dir.join(".fix/trust")).unwrap();
    configuration(&source_dir.join("user"), &client_agent, &compiler, &[]);
    configuration(
        &worker_dir.join("user"),
        &worker_agent,
        &compiler,
        &[client_agent.public_keys[1].clone()],
    );
    sign_seed(&source_dir, &client_agent, false);
    sign_seed(&worker_dir, &worker_agent, true);
    let source_policy = Policy {
        authorized_keys: client_agent
            .public_keys
            .iter()
            .chain(&worker_agent.public_keys)
            .cloned()
            .collect(),
        ..Policy::default()
    };
    let source = Repository::open(source_dir.join(".fix").to_str().unwrap())
        .unwrap()
        .with_policy(source_policy);
    let destination = Repository::open(worker_dir.join(".fix").to_str().unwrap())
        .unwrap()
        .with_policy(Policy {
            authorized_keys: worker_agent
                .public_keys
                .iter()
                .chain(&client_agent.public_keys)
                .cloned()
                .collect(),
            ..Policy::default()
        });
    let (worker, address) = start_worker(&worker_dir, &worker_agent, 1, 2048);

    source
        .set_remotes(vec![Remote {
            name: "worker".into(),
            address: format!("tcp://{address}"),
            scheduler: None,
        }])
        .unwrap();

    let empty: Handle = source
        .create_blob(&(512u64 << 20).to_le_bytes())
        .unwrap()
        .into();
    let add = source.read_label("add").unwrap();
    let first: Handle = source.create_blob(&20u64.to_le_bytes()).unwrap().into();
    let second: Handle = source.create_blob(&22u64.to_le_bytes()).unwrap().into();
    let combination = source.create_tree(&[empty, add, first, second]).unwrap();
    let input: Handle = combination.into_ref().application().strict().into();
    let scheduler = source.read_label("scheduler").unwrap();
    let mode: Handle = source.create_blob(b"eval").unwrap().into();
    let request: Handle = source
        .create_tree(&[empty, scheduler, mode, input])
        .unwrap()
        .into();
    assert!(
        destination
            .lookup(combination.as_handle().as_bytes())
            .is_err()
    );

    let untrusted = run(&source_dir, &client_agent, request, None);
    assert!(!returned(&source, untrusted).is_tag());
    let prefix = [Blob::literal(&1u64.to_le_bytes()).unwrap().into(), input];
    assert!(source.claims(&prefix).unwrap().is_empty());
    assert!(!destination.claims(&prefix).unwrap().is_empty());
    configuration(
        &source_dir.join("user"),
        &client_agent,
        &compiler,
        &[worker_agent.public_keys[1].clone()],
    );
    source
        .set_remotes(vec![Remote {
            name: "worker".into(),
            address: "tcp://127.0.0.1:0".into(),
            scheduler: None,
        }])
        .unwrap();
    let result = run(
        &source_dir,
        &client_agent,
        request,
        Some(("worker", &format!("tcp://{address}"))),
    );
    let coupon = returned(&source, result);
    assert!(
        coupon.is_tag(),
        "{:?}",
        source.read_tree(coupon).map(|fields| fields
            .iter()
            .map(|field| source
                .read_blob(Blob::try_from(*field).unwrap())
                .unwrap()
                .into_vec())
            .collect::<Vec<_>>())
    );
    assert_eq!(source.remotes().unwrap()[0].address, "tcp://127.0.0.1:0");
    let fields = source.read_tree(coupon).unwrap();
    assert!(fields[0].same_encoding(&Tree::empty().into()));
    let claim = fixhandle::Ref::try_from(fields[1])
        .unwrap()
        .object_descriptor();
    let fields = source
        .read_tree(Tree::try_from(Handle::from(claim)).unwrap())
        .unwrap();
    assert!(fields[0].same_encoding(&Blob::literal(&1u64.to_le_bytes()).unwrap().into()));
    assert!(fields[1].same_encoding(&input));
    assert_eq!(
        source
            .read_blob(Blob::try_from(fields[2]).unwrap())
            .unwrap()
            .as_ref(),
        &42u64.to_le_bytes()
    );
    assert!(
        destination
            .lookup(combination.as_handle().as_bytes())
            .is_ok()
    );
    assert!(
        destination
            .has_backing(Object::try_from(Handle::from(combination)).unwrap())
            .unwrap()
    );

    use fixremote::protocol::{self, Message, Task};
    let mut stream = fixremote::linux::Connection(std::net::TcpStream::connect(&address).unwrap());
    stream
        .0
        .set_read_timeout(Some(std::time::Duration::from_secs(15)))
        .unwrap();
    let keys = &worker_agent.public_keys;
    let input = *combination.as_handle().as_bytes();
    let result = *Blob::literal(&42u64.to_le_bytes())
        .unwrap()
        .as_handle()
        .as_bytes();
    protocol::send(&mut stream, Message::RequestTransfer(input)).unwrap();
    let proposal = protocol::receive(&mut stream, protocol::MAX_MESSAGE_SIZE)
        .unwrap()
        .unwrap();
    assert!(matches!(&proposal, Message::ProposeTransfer { coupons, .. }
        if coupons.iter().any(|coupon| coupon.operation == 2 && coupon.input == input
            && coupon.result == result && coupon.author == *Tree::empty().as_handle().as_bytes())));
    fixremote::transport::complete(protocol::asynchronous::receive_transfer_with_info_from(
        &mut fixremote::transport::Blocking(&mut stream),
        protocol::MAX_MESSAGE_SIZE,
        &protocol::Information::default(),
        keys,
        |offers| fixremote::missing(&source, offers).ok(),
        Some(proposal),
    ))
    .unwrap()
    .unwrap();

    let task = Task {
        operation: 2,
        input,
    };
    protocol::send(
        &mut stream,
        Message::RequestCoupon {
            task: task.clone(),
            result: *first.as_bytes(),
        },
    )
    .unwrap();
    assert_eq!(
        protocol::receive(&mut stream, protocol::MAX_MESSAGE_SIZE).unwrap(),
        Some(Message::Rejected),
    );
    for task in [
        task,
        Task {
            operation: 1,
            input: *prefix[1].as_bytes(),
        },
    ] {
        protocol::send(
            &mut stream,
            Message::RequestCoupon {
                task: task.clone(),
                result,
            },
        )
        .unwrap();
        let incoming = protocol::receive_transfer(
            &mut stream,
            protocol::MAX_MESSAGE_SIZE,
            1,
            keys,
            |offers| fixremote::missing(&source, offers).ok(),
        )
        .unwrap()
        .unwrap();
        assert_eq!(incoming.task.as_ref(), Some(&task));
        let roots = fixremote::import(
            &source,
            &incoming.transfer.encode().unwrap(),
            &fixremote::Config {
                policy: source.policy().unwrap(),
                ..fixremote::Config::default()
            },
        )
        .unwrap();
        let coupon = Tree::try_from(roots[0]).unwrap();
        let fields = source.read_tree(coupon).unwrap();
        let claim = fixhandle::TreeRef::try_from(fields[1])
            .unwrap()
            .object_descriptor();
        let claim = source
            .read_tree(Tree::try_from(Handle::from(claim)).unwrap())
            .unwrap();
        let operation: Handle = Blob::literal(&task.operation.to_le_bytes()).unwrap().into();
        assert_eq!(claim[0].as_bytes(), operation.as_bytes());
        assert_eq!(claim[1].as_bytes(), &task.input);
        assert_eq!(claim[2].as_bytes(), &result);
    }
    let reference = combination.into_ref();
    let thunk = reference.application();
    for value in [Handle::from(reference), thunk.into(), thunk.strict().into()] {
        let name = *value.as_bytes();
        protocol::send(&mut stream, Message::RequestTransfer(name)).unwrap();
        let incoming = protocol::receive_transfer(
            &mut stream,
            protocol::MAX_MESSAGE_SIZE,
            1,
            keys,
            |offers| fixremote::missing(&source, offers).ok(),
        )
        .unwrap()
        .unwrap();
        assert_eq!(incoming.result, Some(name));
        assert_eq!(incoming.transfer.roots, vec![name]);
        assert!(
            !incoming
                .transfer
                .records
                .iter()
                .any(|record| record.data.is_some())
        );
    }
    drop(worker);
}

#[test]
fn delegated_resumption_loads_the_continuation_payload() {
    let directory =
        std::env::temp_dir().join(format!("fix-delegated-resume-{}", std::process::id()));
    std::fs::create_dir(&directory).unwrap();
    let _cleanup = Directory(directory.clone());
    let agent = Agent::new(&directory.join("agent"), 119);
    let source_dir = directory.join("source");
    let worker_dir = directory.join("worker");
    seed(&source_dir, env!("DISTRIBUTED"));
    seed(&worker_dir, env!("PARALLEL"));
    let compiler = std::fs::read_to_string(source_dir.join(".fix/trust")).unwrap();
    for path in [&source_dir, &worker_dir] {
        configuration(&path.join("user"), &agent, &compiler, &[]);
        sign_seed(path, &agent, true);
    }
    let open = |path: &Path| {
        Repository::open(path.join(".fix").to_str().unwrap())
            .unwrap()
            .with_policy(Policy {
                authorized_keys: agent.public_keys.clone(),
                ..Policy::default()
            })
    };
    let source = open(&source_dir);
    let worker = open(&worker_dir);
    let number = |value: u64| Handle::from(Blob::literal(&value.to_le_bytes()).unwrap());
    let limit = number(256 << 20);
    let capture = source
        .create_tree(&[limit, source.read_label("continuation").unwrap(), number(0)])
        .unwrap();
    let captured = Command::new(fixture(env!("FIX")))
        .args([
            "--config",
            "memory=4096",
            "--config",
            "jobs=1",
            "plumbing",
            "call",
        ])
        .arg(Handle::from(capture).to_string())
        .current_dir(&source_dir)
        .env("SSH_AUTH_SOCK", &agent.socket)
        .env("FIX_CONFIG_DIR", source_dir.join("user"))
        .env_remove("FIX_TRUST")
        .env_remove("FIX_UNSIGNED")
        .env_remove("BUILD_WORKSPACE_DIRECTORY")
        .output()
        .unwrap();
    let fields = source.read_tree(returned(&source, captured)).unwrap();
    assert!(fields[0].same_encoding(&number(123)));
    let continuation = Tree::try_from(fields[1]).unwrap();
    assert!(continuation.is_tag());
    let fields = source.read_tree(continuation).unwrap();
    let payload = fixhandle::Ref::try_from(fields[1])
        .unwrap()
        .object_descriptor();
    assert!(source.has_backing(payload).unwrap());
    assert!(!worker.has_backing(payload).unwrap());

    let application = source
        .create_tree(&[limit, continuation.into(), number(41)])
        .unwrap();
    let input: Handle = application.into_ref().application().strict().into();
    let request: Handle = source
        .create_tree(&[
            limit,
            source.read_label("scheduler").unwrap(),
            Blob::literal(b"eval").unwrap().into(),
            input,
        ])
        .unwrap()
        .into();
    let (_worker, address) = start_worker(&worker_dir, &agent, 2, 2048);
    let output = run_with_resources(
        &source_dir,
        &agent,
        request,
        Some(("worker", &format!("tcp://{address}"))),
        0,
        4096,
    );
    let diagnostics = String::from_utf8_lossy(&output.stderr).into_owned();
    let result = returned(&source, output);
    assert!(result.is_tag(), "{diagnostics}");
    let claim = source.read_tree(result).unwrap()[1];
    let claim = fixhandle::TreeRef::try_from(claim)
        .unwrap()
        .object_descriptor();
    let claim = source.read_tree(claim).unwrap();
    assert!(claim[1].same_encoding(&input), "{diagnostics}");
    assert!(claim[2].same_encoding(&number(42)), "{diagnostics}");
    assert!(worker.has_backing(payload).unwrap(), "{diagnostics}");
}

#[test]
fn schedulers_evaluate_with_only_one_resource_eligible_node() {
    let directory = std::env::temp_dir().join(format!("fix-placement-{}", std::process::id()));
    std::fs::create_dir(&directory).unwrap();
    let _cleanup = Directory(directory.clone());
    let source_agent = Agent::new(&directory.join("source-agent"), 81);
    let worker_agent = Agent::new(&directory.join("placement-worker-agent"), 82);
    let worker_dir = directory.join("worker");
    seed(&worker_dir, env!("PARALLEL"));
    let compiler = std::fs::read_to_string(worker_dir.join(".fix/trust")).unwrap();
    configuration(
        &worker_dir.join("user"),
        &worker_agent,
        &compiler,
        std::slice::from_ref(&source_agent.public_key),
    );
    sign_seed(&worker_dir, &worker_agent, true);
    let (_worker, address) = start_worker(&worker_dir, &worker_agent, 2, 2048);
    for (index, scheduler) in [
        (0u64, env!("ONEPASS")),
        (1, env!("HINT")),
        (2, env!("WALI_SCHEDULER")),
    ] {
        let source_dir = directory.join(format!("source-{index}"));
        seed(&source_dir, scheduler);
        configuration(
            &source_dir.join("user"),
            &source_agent,
            &compiler,
            std::slice::from_ref(&worker_agent.public_key),
        );
        sign_seed(&source_dir, &source_agent, true);
        let source = Repository::open(source_dir.join(".fix").to_str().unwrap())
            .unwrap()
            .with_policy(Policy {
                authorized_keys: vec![
                    source_agent.public_key.clone(),
                    worker_agent.public_key.clone(),
                ],
                ..Policy::default()
            });
        source
            .set_remotes(vec![
                Remote {
                    name: "storage".into(),
                    address: format!("file://{}", worker_dir.join(".fix").display()),
                    scheduler: None,
                },
                Remote {
                    name: "worker".into(),
                    address: format!("tcp://{address}"),
                    scheduler: None,
                },
            ])
            .unwrap();
        let empty: Handle = Blob::literal(&(256u64 << 20).to_le_bytes()).unwrap().into();
        let mode: Handle = Blob::literal(b"eval").unwrap().into();
        let function = source.read_label("add").unwrap();
        for (case, budget, jobs) in [
            (0u64, 3u64 << 30, 1),
            (1, 256u64 << 20, 0),
            (2, 5u64 << 30, 1),
        ] {
            let limit = source.create_blob(&budget.to_le_bytes()).unwrap();
            let first: Handle = Blob::literal(&(20 + index * 10 + case).to_le_bytes())
                .unwrap()
                .into();
            let second: Handle = Blob::literal(&22u64.to_le_bytes()).unwrap().into();
            let call = source
                .create_tree(&[limit.into(), function, first, second])
                .unwrap();
            let input: Handle = call.into_ref().application().strict().into();
            let scheduler = source.read_label("scheduler").unwrap();
            let request = source
                .create_tree(&[empty, scheduler, mode, input])
                .unwrap();
            let output =
                run_with_resources(&source_dir, &source_agent, request.into(), None, jobs, 4096);
            if budget > 4u64 << 30 {
                assert!(!output.status.success());
                let error = String::from_utf8_lossy(&output.stderr);
                assert!(error.contains("memory admission rejected"), "{error}");
                assert!(
                    error.contains(&format!("requested {budget} bytes")),
                    "{error}"
                );
                assert!(error.contains(&Handle::from(call).to_string()), "{error}");
                continue;
            }
            let result = returned(&source, output);
            assert!(result.is_tag());
            let claim = source.read_tree(result).unwrap()[1];
            let claim = fixhandle::Ref::try_from(claim).unwrap().object_descriptor();
            let fields = source
                .read_tree(Tree::try_from(Handle::from(claim)).unwrap())
                .unwrap();
            assert_eq!(
                source
                    .read_blob(Blob::try_from(fields[2]).unwrap())
                    .unwrap()
                    .as_ref(),
                &(42 + index * 10 + case).to_le_bytes()
            );
        }
    }
}

#[test]
fn pending_transfer_does_not_block_other_requests_and_links_share_identity() {
    use fixremote::protocol::{self, Message, Packet, topology::LinkId};
    let directory = std::env::temp_dir().join(format!("fix-requests-{}", std::process::id()));
    std::fs::create_dir(&directory).unwrap();
    let _cleanup = Directory(directory.clone());
    let worker_dir = directory.join("worker");
    seed(&worker_dir, env!("PARALLEL"));
    let agent = Agent::new(&directory.join("agent"), 119);
    let compiler = std::fs::read_to_string(worker_dir.join(".fix/trust")).unwrap();
    configuration(&worker_dir.join("user"), &agent, &compiler, &[]);
    sign_seed(&worker_dir, &agent, true);
    let (_worker, address) = start_worker(&worker_dir, &agent, 2, 2048);
    let mut links = Vec::new();
    let mut identity = None;
    for sequence in 0..2 {
        let mut stream =
            fixremote::linux::Connection(std::net::TcpStream::connect(&address).unwrap());
        stream
            .0
            .set_read_timeout(Some(std::time::Duration::from_secs(15)))
            .unwrap();
        protocol::send(
            &mut stream,
            Message::Hello {
                link: LinkId {
                    initiator: [119; 16],
                    sequence,
                },
                node: [119; 16],
            },
        )
        .unwrap();
        let Some(Message::HelloAccepted(node)) =
            protocol::receive(&mut stream, protocol::MAX_MESSAGE_SIZE).unwrap()
        else {
            panic!("missing identity");
        };
        if let Some(previous) = identity {
            assert_eq!(node, previous);
        } else {
            identity = Some(node);
        }
        links.push(stream);
    }
    let stream = &mut links[0];
    fn request(stream: &mut fixremote::linux::Connection, id: u64, message: Message) {
        protocol::send_packet(stream, Packet::Start(id, message)).unwrap();
    }
    fn reply(stream: &mut fixremote::linux::Connection, id: u64) -> Message {
        while let Some(packet) =
            protocol::receive_packet(stream, protocol::MAX_MESSAGE_SIZE).unwrap()
        {
            if let Packet::Job(request, message) = packet
                && request == id
            {
                return message;
            }
        }
        panic!("connection closed before replying to request {id}");
    }
    request(stream, 0, Message::RequestLabels);
    assert!(matches!(reply(stream, 0), Message::ProposeTransfer { .. }));
    request(stream, 2, Message::RequestInfo { inventory: false });
    assert!(matches!(reply(stream, 2), Message::Info(info) if info.parallelism == 2));
    protocol::send_packet(stream, Packet::Stop(0)).unwrap();
    request(stream, 4, Message::RequestInfo { inventory: false });
    assert!(matches!(reply(stream, 4), Message::Info(info) if info.parallelism == 2));
    drop(links.remove(0));
    request(&mut links[0], 0, Message::RequestInfo { inventory: false });
    assert!(matches!(reply(&mut links[0], 0), Message::Info(info) if info.parallelism == 2));
}

#[test]
fn selection_loads_backing_created_after_the_peer_inventory() {
    use fixremote::protocol::{self, Message, Packet, topology::LinkId};
    let directory = std::env::temp_dir().join(format!("fix-late-backing-{}", std::process::id()));
    std::fs::create_dir(&directory).unwrap();
    let _cleanup = Directory(directory.clone());
    let coordinator_dir = directory.join("coordinator");
    let empty_dir = directory.join("empty");
    let worker_dir = directory.join("worker");
    let coordinator = seed(&coordinator_dir, env!("HINT"));
    seed(&empty_dir, env!("HINT"));
    let worker = seed(&worker_dir, env!("HINT"));
    let agent = Agent::new(&directory.join("agent"), 121);
    let compiler = std::fs::read_to_string(coordinator_dir.join(".fix/trust")).unwrap();
    for path in [&coordinator_dir, &empty_dir, &worker_dir] {
        configuration(&path.join("user"), &agent, &compiler, &[]);
        sign_seed(path, &agent, true);
    }
    let coordinator = coordinator.with_policy(Policy {
        authorized_keys: agent.public_keys.clone(),
        ..Policy::default()
    });
    let (_empty, empty_address) = start_worker(&empty_dir, &agent, 1, 2048);
    let (_worker, address) = start_worker(&worker_dir, &agent, 1, 2048);
    let mut stream = fixremote::linux::Connection(std::net::TcpStream::connect(&address).unwrap());
    stream
        .0
        .set_read_timeout(Some(std::time::Duration::from_secs(15)))
        .unwrap();
    let node = [121; 16];
    protocol::send(
        &mut stream,
        Message::Hello {
            link: LinkId {
                initiator: node,
                sequence: 0,
            },
            node,
        },
    )
    .unwrap();
    let Some(Message::HelloAccepted(peer)) =
        protocol::receive(&mut stream, protocol::MAX_MESSAGE_SIZE).unwrap()
    else {
        panic!("missing peer identity");
    };
    loop {
        let packet = protocol::receive_packet(&mut stream, protocol::MAX_MESSAGE_SIZE)
            .unwrap()
            .expect("peer did not publish its inventory");
        if matches!(packet, Packet::Inventory(node, _) if node == peer) {
            break;
        }
    }

    let selected: Handle = Blob::literal(b"late result").unwrap().into();
    let tree = worker.create_tree(&[selected]).unwrap();
    let selection = coordinator
        .create_tree(&[
            tree.into_ref().into(),
            Blob::literal(&0u64.to_le_bytes()).unwrap().into(),
        ])
        .unwrap();
    let input = selection.into_ref().selection().strict().into();
    let request = coordinator
        .create_tree(&[
            Blob::literal(&(256u64 << 20).to_le_bytes()).unwrap().into(),
            coordinator.read_label("scheduler").unwrap(),
            Blob::literal(b"eval").unwrap().into(),
            input,
        ])
        .unwrap();
    coordinator
        .set_remotes(vec![
            Remote {
                name: "empty".into(),
                address: format!("tcp://{empty_address}"),
                scheduler: None,
            },
            Remote {
                name: "worker".into(),
                address: format!("tcp://{address}"),
                scheduler: None,
            },
        ])
        .unwrap();
    let output = run(&coordinator_dir, &agent, request.into(), None);
    let diagnostics = String::from_utf8_lossy(&output.stderr).into_owned();
    let coupon = returned(&coordinator, output);
    assert!(coupon.is_tag(), "{diagnostics}");
    let fields = coordinator.read_tree(coupon).unwrap();
    let claim = fixhandle::TreeRef::try_from(fields[1])
        .unwrap()
        .object_descriptor();
    let fields = coordinator.read_tree(claim).unwrap();
    assert!(fields[1].same_encoding(&input));
    assert!(fields[2].same_encoding(&selected));
}

#[test]
fn hint_places_a_strict_blob_argument_with_its_backing() {
    let directory = std::env::temp_dir().join(format!("fix-strict-backing-{}", std::process::id()));
    std::fs::create_dir(&directory).unwrap();
    let _cleanup = Directory(directory.clone());
    let coordinator_dir = directory.join("coordinator");
    let worker_dir = directory.join("worker");
    let coordinator = seed(&coordinator_dir, env!("HINT"));
    let worker = seed(&worker_dir, env!("PARALLEL"));
    let agent = Agent::new(&directory.join("agent"), 122);
    let compiler = std::fs::read_to_string(coordinator_dir.join(".fix/trust")).unwrap();
    for path in [&coordinator_dir, &worker_dir] {
        configuration(&path.join("user"), &agent, &compiler, &[]);
        sign_seed(path, &agent, true);
    }
    let policy = Policy {
        authorized_keys: agent.public_keys.clone(),
        ..Policy::default()
    };
    let coordinator = coordinator.with_policy(policy.clone());
    let worker = worker.with_policy(policy);
    let mut bytes = vec![0; 65536];
    bytes[..8].copy_from_slice(&20u64.to_le_bytes());
    let shard = worker.create_blob(&bytes).unwrap();
    assert!(coordinator.read_blob(shard).is_err());

    let limit = Blob::literal(&(256u64 << 20).to_le_bytes()).unwrap().into();
    let scheduler = coordinator.read_label("scheduler").unwrap();
    let identify_shard = coordinator
        .create_tree(&[
            limit,
            coordinator.read_label("fanout").unwrap(),
            shard.into_ref().into(),
        ])
        .unwrap()
        .into_ref()
        .application();
    let cache_ref = coordinator
        .create_tree(&[
            limit,
            scheduler,
            Blob::literal(b"force").unwrap().into(),
            identify_shard.into(),
        ])
        .unwrap();
    assert!(
        returned(
            &coordinator,
            run(&coordinator_dir, &agent, cache_ref.into(), None)
        )
        .is_tag()
    );

    let (_worker, address) = start_worker(&worker_dir, &agent, 2, 2048);
    let add = coordinator.read_label("add").unwrap();
    let rhs = Blob::literal(&22u64.to_le_bytes()).unwrap().into();
    let application = coordinator
        .create_tree(&[limit, add, identify_shard.strict().into(), rhs])
        .unwrap();
    let input = application.into_ref().application().strict().into();
    let request = coordinator
        .create_tree(&[
            limit,
            scheduler,
            Blob::literal(b"eval").unwrap().into(),
            input,
        ])
        .unwrap();
    let output = run(
        &coordinator_dir,
        &agent,
        request.into(),
        Some(("worker", &format!("tcp://{address}"))),
    );
    let diagnostics = String::from_utf8_lossy(&output.stderr).into_owned();
    let coupon = returned(&coordinator, output);
    assert!(coupon.is_tag());
    let claim = fixhandle::TreeRef::try_from(coordinator.read_tree(coupon).unwrap()[1])
        .unwrap()
        .object_descriptor();
    let fields = coordinator.read_tree(claim).unwrap();
    assert!(fields[1].same_encoding(&input));
    assert_eq!(
        coordinator
            .read_blob(Blob::try_from(fields[2]).unwrap())
            .unwrap()
            .as_ref(),
        &42u64.to_le_bytes()
    );

    let eval = Blob::literal(&1u64.to_le_bytes()).unwrap().into();
    assert!(
        !worker.claims(&[eval, input]).unwrap().is_empty(),
        "{diagnostics}"
    );
}

#[test]
fn word_count_delegates_a_reduction_to_each_shard_owner() {
    let directory =
        std::env::temp_dir().join(format!("fix-word-count-placement-{}", std::process::id()));
    std::fs::create_dir(&directory).unwrap();
    let _cleanup = Directory(directory.clone());
    let coordinator_dir = directory.join("coordinator");
    let worker_dirs = [directory.join("first"), directory.join("second")];
    let coordinator = seed_with(
        &coordinator_dir,
        env!("WORD_COUNT_SCHEDULER"),
        &[
            ("word-count", env!("WORD_COUNT")),
            ("word-count-mapper", env!("WORD_COUNT_MAPPER")),
            ("addblob-theory", env!("ADD_THEORY")),
        ],
    );
    let workers = worker_dirs
        .each_ref()
        .map(|dir| seed(dir, env!("PARALLEL")));
    let agent = Agent::new(&directory.join("agent"), 123);
    let compiler = std::fs::read_to_string(coordinator_dir.join(".fix/trust")).unwrap();
    for path in std::iter::once(&coordinator_dir).chain(&worker_dirs) {
        configuration(&path.join("user"), &agent, &compiler, &[]);
        sign_seed(path, &agent, true);
    }
    let policy = Policy {
        authorized_keys: agent.public_keys.clone(),
        ..Policy::default()
    };
    let coordinator = coordinator.with_policy(policy.clone());
    let workers = workers.map(|worker| worker.with_policy(policy.clone()));
    let shards = [2usize, 3, 4, 5].map(|count| {
        let mut bytes = vec![b'x'; 65536];
        bytes[..count].fill(b'e');
        workers[count % 2].create_blob(&bytes).unwrap()
    });
    assert!(
        shards
            .iter()
            .all(|&shard| coordinator.read_blob(shard).is_err())
    );
    let running = worker_dirs
        .each_ref()
        .map(|dir| start_worker(dir, &agent, 2, 2048));
    coordinator
        .set_remotes(
            running
                .iter()
                .enumerate()
                .map(|(index, (_, address))| Remote {
                    name: format!("worker-{index}"),
                    address: format!("tcp://{address}"),
                    scheduler: None,
                })
                .collect(),
        )
        .unwrap();

    let limit = Blob::literal(&(256u64 << 20).to_le_bytes()).unwrap().into();
    let planner = coordinator.read_label("word-count").unwrap();
    let mapper = coordinator.read_label("word-count-mapper").unwrap();
    let add = coordinator.read_label("add").unwrap();
    let theory = coordinator.read_label("addblob-theory").unwrap();
    let split = Blob::literal(&65536u64.to_le_bytes()).unwrap().into();
    let closure = coordinator
        .create_tree(&[limit, planner, mapper, add, split])
        .unwrap();
    let chunks = coordinator
        .create_tree(&shards.map(|shard| shard.into_ref().into()))
        .unwrap();
    let needle = Blob::literal(b"e").unwrap().into();
    let input = coordinator
        .create_tree(&[limit, closure.into(), chunks.into(), needle])
        .unwrap()
        .into_ref()
        .application()
        .strict()
        .into();
    let scoped = coordinator.create_tree(&[theory, input]).unwrap();
    let request = coordinator
        .create_tree(&[
            limit,
            coordinator.read_label("scheduler").unwrap(),
            Blob::literal(b"eval-in").unwrap().into(),
            scoped.into(),
        ])
        .unwrap();
    let coupon = returned(
        &coordinator,
        run(&coordinator_dir, &agent, request.into(), None),
    );
    assert!(coupon.is_tag());
    let [author, claim] = *coordinator.read_tree(coupon).unwrap() else {
        panic!("expected a coupon");
    };
    assert!(author.same_encoding(&theory));
    let claim = fixhandle::TreeRef::try_from(claim)
        .unwrap()
        .object_descriptor();
    let fields = coordinator.read_tree(claim).unwrap();
    assert!(fields[1].same_encoding(&input));
    assert_eq!(
        coordinator
            .read_blob(Blob::try_from(fields[2]).unwrap())
            .unwrap()
            .as_ref(),
        &14u64.to_le_bytes()
    );

    for (index, worker) in workers.iter().enumerate() {
        let [left, right] = [shards[index], shards[index + 2]].map(|shard| {
            worker
                .create_tree(&[
                    limit,
                    mapper,
                    shard.into_ref().identification().strict().into(),
                    needle,
                ])
                .unwrap()
                .into_ref()
                .application()
                .strict()
                .into()
        });
        let partial = worker
            .create_tree(&[limit, add, left, right])
            .unwrap()
            .into_ref()
            .application()
            .strict()
            .into();
        let eval = Blob::literal(&1u64.to_le_bytes()).unwrap().into();
        assert!(
            !worker.claims(&[eval, partial]).unwrap().is_empty(),
            "worker {index} did not reduce its local shards"
        );
    }
}

#[test]
fn matmul_reassociates_a_chain_on_the_worker_with_its_matrices() {
    let directory = std::env::temp_dir().join(format!("fix-matmul-{}", std::process::id()));
    std::fs::create_dir(&directory).unwrap();
    let _cleanup = Directory(directory.clone());
    let coordinator_dir = directory.join("coordinator");
    let worker_dir = directory.join("worker");
    let coordinator = seed_with(
        &coordinator_dir,
        env!("MATMUL_SCHEDULER"),
        &[
            ("matmul", env!("MATMUL")),
            ("matmul-theory", env!("MATMUL_THEORY")),
        ],
    );
    let worker = seed(&worker_dir, env!("PARALLEL"));
    let agent = Agent::new(&directory.join("agent"), 124);
    let compiler = std::fs::read_to_string(coordinator_dir.join(".fix/trust")).unwrap();
    for path in [&coordinator_dir, &worker_dir] {
        configuration(&path.join("user"), &agent, &compiler, &[]);
        sign_seed(path, &agent, true);
    }
    let policy = Policy {
        authorized_keys: agent.public_keys.clone(),
        ..Policy::default()
    };
    let coordinator = coordinator.with_policy(policy.clone());
    let worker = worker.with_policy(policy);

    let number = |value: u64| -> Handle { Blob::literal(&value.to_le_bytes()).unwrap().into() };
    let [a, b, c] = [(16, 256, 1u64), (256, 16, 2), (16, 2, 3)].map(|(rows, cols, value)| {
        let bytes = value.to_le_bytes().repeat(rows * cols);
        let data = worker.create_blob(&bytes).unwrap();
        assert!(coordinator.read_blob(data).is_err());
        let matrix = coordinator
            .create_tree(&[
                number(rows as u64),
                number(cols as u64),
                data.into_ref().identification().strict().into(),
            ])
            .unwrap()
            .into_ref();
        fixhandle::Ref::from(matrix)
            .identification()
            .strict()
            .into()
    });
    let (_worker, address) = start_worker(&worker_dir, &agent, 2, 2048);
    let address = format!("tcp://{address}");
    let limit = number(256 << 20);
    let matmul = coordinator.read_label("matmul").unwrap();
    let theory = coordinator.read_label("matmul-theory").unwrap();
    let product = |repository: &Repository, left, right| -> Handle {
        repository
            .create_tree(&[limit, matmul, left, right])
            .unwrap()
            .into_ref()
            .application()
            .strict()
            .into()
    };
    let requested = product(&coordinator, product(&coordinator, a, b), c);
    let scoped = coordinator.create_tree(&[theory, requested]).unwrap();
    let request = coordinator
        .create_tree(&[
            limit,
            coordinator.read_label("scheduler").unwrap(),
            Blob::literal(b"eval-in").unwrap().into(),
            scoped.into(),
        ])
        .unwrap();
    let coupon = returned(
        &coordinator,
        run(
            &coordinator_dir,
            &agent,
            request.into(),
            Some(("worker", &address)),
        ),
    );
    let [author, claim] = *coordinator.read_tree(coupon).unwrap() else {
        panic!("expected an Eval coupon")
    };
    assert!(author.same_encoding(&theory));
    let claim = fixhandle::TreeRef::try_from(claim)
        .unwrap()
        .object_descriptor();
    let fields = coordinator.read_tree(claim).unwrap();
    assert!(fields[1].same_encoding(&requested));
    let result = coordinator
        .read_tree(Tree::try_from(fields[2]).unwrap())
        .unwrap();
    assert!(result[0].same_encoding(&number(16)));
    assert!(result[1].same_encoding(&number(2)));
    let result = coordinator
        .read_blob(Blob::try_from(result[2]).unwrap())
        .unwrap();
    assert_eq!(result.as_ref(), &24576u64.to_le_bytes().repeat(32));

    let optimized = product(&worker, a, product(&worker, b, c));
    assert!(!worker.claims(&[number(1), optimized]).unwrap().is_empty());
}

#[test]
fn matmul_discovers_a_chain_returned_inside_an_ordinary_application() {
    let directory = std::env::temp_dir().join(format!("fix-matmul-driver-{}", std::process::id()));
    std::fs::create_dir(&directory).unwrap();
    let _cleanup = Directory(directory.clone());
    let source = seed_with(
        &directory,
        env!("MATMUL_SCHEDULER"),
        &[
            ("matmul", env!("MATMUL")),
            ("driver", env!("MATMUL_DRIVER")),
            ("matmul-theory", env!("MATMUL_THEORY")),
        ],
    );
    let agent = Agent::new(&directory.join("agent"), 125);
    let compiler = std::fs::read_to_string(directory.join(".fix/trust")).unwrap();
    configuration(&directory.join("user"), &agent, &compiler, &[]);
    sign_seed(&directory, &agent, true);
    let source = source.with_policy(Policy {
        authorized_keys: agent.public_keys.clone(),
        ..Policy::default()
    });
    let number = |value: u64| -> Handle { Blob::literal(&value.to_le_bytes()).unwrap().into() };
    let limit = number(256 << 20);
    let scheduler = source.read_label("scheduler").unwrap();
    let theory = source.read_label("matmul-theory").unwrap();
    let dimensions = source.create_tree(&[2, 1, 4, 1].map(number)).unwrap();
    let driver = source
        .create_tree(&[
            limit,
            source.read_label("driver").unwrap(),
            source.read_label("matmul").unwrap(),
            dimensions.into(),
        ])
        .unwrap()
        .into_ref()
        .application()
        .strict()
        .into();
    let input = source
        .create_tree(&[limit, source.read_label("fanout").unwrap(), driver])
        .unwrap()
        .into_ref()
        .application()
        .strict()
        .into();
    let evaluate = |mode: &[u8], argument| {
        let request = source
            .create_tree(&[
                limit,
                scheduler,
                Blob::literal(mode).unwrap().into(),
                argument,
            ])
            .unwrap();
        let coupon = returned(
            &source,
            run_with_resources(&directory, &agent, request.into(), None, 2, 8192),
        );
        let [author, claim] = *source.read_tree(coupon).unwrap() else {
            panic!("expected a coupon")
        };
        let claim = fixhandle::TreeRef::try_from(claim)
            .unwrap()
            .object_descriptor();
        let fields = source.read_tree(claim).unwrap();
        assert!(fields[1].same_encoding(&input));
        (author, fields[2])
    };
    let (_, ordinary) = evaluate(b"eval", input);
    let scoped = source.create_tree(&[theory, input]).unwrap();
    let (author, optimized) = evaluate(b"eval-in", scoped.into());
    assert!(author.same_encoding(&theory));
    assert!(ordinary.same_encoding(&optimized));
    let result = source
        .read_tree(Tree::try_from(optimized).unwrap())
        .unwrap();
    assert!(result[0].same_encoding(&number(2)));
    assert!(result[1].same_encoding(&number(1)));
    assert_eq!(
        source
            .read_blob(Blob::try_from(result[2]).unwrap())
            .unwrap()
            .as_ref(),
        &24u64.to_le_bytes().repeat(2)
    );
}

#[test]
fn force_returns_the_original_claim_with_a_cached_intermediate_and_a_remote() {
    let directory =
        std::env::temp_dir().join(format!("fix-force-placement-{}", std::process::id()));
    std::fs::create_dir(&directory).unwrap();
    let _cleanup = Directory(directory.clone());
    let source_dir = directory.join("source");
    let worker_dir = directory.join("worker");
    let source = seed(&source_dir, env!("HINT"));
    seed(&worker_dir, env!("HINT"));
    let agent = Agent::new(&directory.join("agent"), 142);
    let compiler = std::fs::read_to_string(source_dir.join(".fix/trust")).unwrap();
    for path in [&source_dir, &worker_dir] {
        configuration(&path.join("user"), &agent, &compiler, &[]);
        sign_seed(path, &agent, true);
    }
    let source = source.with_policy(Policy {
        authorized_keys: agent.public_keys.clone(),
        ..Policy::default()
    });
    let expected: Handle = source.create_blob(&[37; 64]).unwrap().into_ref().into();
    let middle = fixhandle::Ref::try_from(expected).unwrap().identification();
    let index = Blob::literal(&0u64.to_le_bytes()).unwrap().into();
    let limits = Blob::literal(&(1u64 << 30).to_le_bytes()).unwrap().into();
    let scheduler = source.read_label("scheduler").unwrap();
    let schedule = |mode, subject: Handle| {
        let request = source
            .create_tree(&[
                limits,
                scheduler,
                Blob::literal(mode).unwrap().into(),
                subject,
            ])
            .unwrap();
        let coupon = returned(&source, run(&source_dir, &agent, request.into(), None));
        assert!(coupon.is_tag());
        let fields = source.read_tree(coupon).unwrap();
        assert!(fields[0].same_encoding(Tree::empty().as_handle()));
        let claim = fixhandle::TreeRef::try_from(fields[1])
            .unwrap()
            .object_descriptor();
        let fields = source.read_tree(claim).unwrap();
        assert!(fields[1].same_encoding(&subject));
        (fields[0], fields[2])
    };

    let force = Blob::literal(&3u64.to_le_bytes()).unwrap().into();
    let (operation, result) = schedule(b"force", middle.into());
    assert!(operation.same_encoding(&force) && result.same_encoding(&expected));
    assert!(!source.claims(&[force, middle.into()]).unwrap().is_empty());

    let mut root = middle;
    for encoding in 0..3 {
        let next = match encoding {
            0 => root.into(),
            1 => root.strict().into(),
            _ => root.shallow().into(),
        };
        let target = source.create_tree(&[next]).unwrap().into_ref();
        root = source
            .create_tree(&[target.into(), index])
            .unwrap()
            .into_ref()
            .selection();
        let (_, result) = schedule(b"think", root.into());
        assert!(result.same_encoding(&next));
    }

    let (_worker, address) = start_worker(&worker_dir, &agent, 1, 2048);
    source
        .set_remotes(vec![Remote {
            name: "worker".into(),
            address: format!("tcp://{address}"),
            scheduler: None,
        }])
        .unwrap();
    let (operation, result) = schedule(b"force", root.into());
    assert!(operation.same_encoding(&force) && result.same_encoding(&expected));
}

#[test]
fn work_returns_through_the_coordinator() {
    for (index, scheduler) in [env!("ONEPASS"), env!("HINT")].into_iter().enumerate() {
        let directory =
            std::env::temp_dir().join(format!("fix-topology-{}-{index}", std::process::id()));
        std::fs::create_dir(&directory).unwrap();
        let _cleanup = Directory(directory.clone());
        let agent = Agent::new(&directory.join("agent"), 120);
        let coordinator_dir = directory.join("coordinator");
        let small_dir = directory.join("small");
        let large_dir = directory.join("large");
        for path in [&coordinator_dir, &small_dir, &large_dir] {
            seed(path, scheduler);
        }
        let compiler = std::fs::read_to_string(coordinator_dir.join(".fix/trust")).unwrap();
        for path in [&coordinator_dir, &small_dir, &large_dir] {
            configuration(&path.join("user"), &agent, &compiler, &[]);
            sign_seed(path, &agent, true);
        }
        let policy = Policy {
            authorized_keys: agent.public_keys.clone(),
            ..Policy::default()
        };
        let open = |path: &Path| {
            Repository::open(path.join(".fix").to_str().unwrap())
                .unwrap()
                .with_policy(policy.clone())
        };
        let coordinator = open(&coordinator_dir);
        let small = open(&small_dir);
        let large = open(&large_dir);
        let limit: Handle = Blob::literal(&(256u64 << 20).to_le_bytes()).unwrap().into();
        let add = small.read_label("work").unwrap();
        let mut calls: Vec<Handle> = Vec::new();
        for value in 0u64..4 {
            let arguments = [
                limit,
                add,
                Blob::literal(&value.to_le_bytes()).unwrap().into(),
                Blob::literal(&42u64.to_le_bytes()).unwrap().into(),
            ];
            let call = large.create_tree(&arguments).unwrap();
            calls.push(call.into());
        }
        let references: Vec<Handle> = calls
            .iter()
            .map(|call| Tree::try_from(*call).unwrap().into_ref().into())
            .collect();
        let parent_limit: Handle = Blob::literal(&(3u64 << 30).to_le_bytes()).unwrap().into();
        let parent = small
            .create_tree(&[
                parent_limit,
                small.read_label("fanout").unwrap(),
                references[0],
                references[1],
                references[2],
                references[3],
            ])
            .unwrap();
        let input: Handle = parent.into_ref().application().strict().into();
        let request: Handle = coordinator
            .create_tree(&[
                limit,
                coordinator.read_label("scheduler").unwrap(),
                Blob::literal(b"eval").unwrap().into(),
                input,
            ])
            .unwrap()
            .into();
        let (_small, small_address) = start_worker(&small_dir, &agent, 1, 4096);
        let (_large, large_address) = start_worker(&large_dir, &agent, 4, 2048);
        coordinator
            .set_remotes(vec![
                Remote {
                    name: "small".into(),
                    address: format!("tcp://{small_address}"),
                    scheduler: None,
                },
                Remote {
                    name: "large".into(),
                    address: format!("tcp://{large_address}"),
                    scheduler: None,
                },
                Remote {
                    name: "large-alias".into(),
                    address: format!("tcp://{large_address}"),
                    scheduler: None,
                },
            ])
            .unwrap();
        let output = run_with_resources(&coordinator_dir, &agent, request, None, 0, 4096);
        let diagnostics = String::from_utf8_lossy(&output.stderr).into_owned();
        assert!(output.status.success(), "{diagnostics}");
        let result = returned(&coordinator, output);
        assert!(result.is_tag(), "{diagnostics}");
        let claim = coordinator.read_tree(result).unwrap()[1];
        let claim = fixhandle::Ref::try_from(claim).unwrap().object_descriptor();
        let result = coordinator
            .read_tree(Tree::try_from(Handle::from(claim)).unwrap())
            .unwrap()[2];
        let results = coordinator
            .read_tree(Tree::try_from(result).unwrap())
            .unwrap();
        for (index, result) in results.iter().enumerate() {
            let mut expected = index as u64 + 42;
            for _ in 0..20_000_000 {
                expected = expected.wrapping_mul(1664525).wrapping_add(1013904223);
            }
            assert_eq!(
                coordinator
                    .read_blob(Blob::try_from(*result).unwrap())
                    .unwrap()
                    .as_ref(),
                expected.to_le_bytes()
            );
        }
    }
}

#[test]
fn locally_placed_applications_use_remote_memory_when_admission_is_blocked() {
    for (index, scheduler) in [env!("ONEPASS"), env!("HINT")].into_iter().enumerate() {
        let directory =
            std::env::temp_dir().join(format!("fix-memory-spill-{}-{index}", std::process::id()));
        std::fs::create_dir(&directory).unwrap();
        let _cleanup = Directory(directory.clone());
        let agent = Agent::new(&directory.join("agent"), 120);
        let local_dir = directory.join("local");
        let remote_dir = directory.join("remote");
        let local = seed(&local_dir, scheduler);
        seed(&remote_dir, scheduler);
        let compiler = std::fs::read_to_string(local_dir.join(".fix/trust")).unwrap();
        for path in [&local_dir, &remote_dir] {
            configuration(&path.join("user"), &agent, &compiler, &[]);
            sign_seed(path, &agent, true);
        }
        let local = local.with_policy(Policy {
            authorized_keys: agent.public_keys.clone(),
            ..Policy::default()
        });
        let blob = |value: u64| -> Handle { Blob::literal(&value.to_le_bytes()).unwrap().into() };
        let work = local.read_label("work").unwrap();
        let calls: Vec<Handle> = (0..4)
            .map(|value| {
                local
                    .create_tree(&[blob(3 << 30), work, blob(value), blob(42)])
                    .unwrap()
                    .into_ref()
                    .application()
                    .strict()
                    .into()
            })
            .collect();
        let request = local
            .create_tree(&[
                blob(256 << 20),
                local.read_label("scheduler").unwrap(),
                Blob::literal(b"eval").unwrap().into(),
                local.create_tree(&calls).unwrap().into(),
            ])
            .unwrap()
            .into();
        let (_remote, address) = start_worker(&remote_dir, &agent, 2, 4096);
        let output = run(
            &local_dir,
            &agent,
            request,
            Some(("spare", &format!("tcp://{address}"))),
        );
        let diagnostics = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{diagnostics}");
        for worker in ["local", "spare"] {
            assert!(
                diagnostics.lines().any(|line| {
                    let mut fields = line.split_whitespace();
                    fields.next() == Some(worker)
                        && fields
                            .next()
                            .and_then(|field| field.parse::<u64>().ok())
                            .is_some_and(|count| count > 0)
                }),
                "{worker} executed no applications: {diagnostics}"
            );
        }
    }
}

#[test]
fn an_idle_worker_opens_configured_links_when_it_joins() {
    use fixremote::protocol::{
        self, Message, Packet,
        topology::{LinkId, Topology},
    };
    let directory =
        std::env::temp_dir().join(format!("fix-idle-peer-links-{}", std::process::id()));
    std::fs::create_dir(&directory).unwrap();
    let _cleanup = Directory(directory.clone());
    let agent = Agent::new(&directory.join("agent"), 121);
    let idle_dir = directory.join("idle");
    let peer_dir = directory.join("peer");
    let idle = seed(&idle_dir, env!("HINT"));
    seed(&peer_dir, env!("HINT"));
    let compiler = std::fs::read_to_string(idle_dir.join(".fix/trust")).unwrap();
    for path in [&idle_dir, &peer_dir] {
        configuration(&path.join("user"), &agent, &compiler, &[]);
        sign_seed(path, &agent, true);
    }
    let (_peer, peer_address) = start_worker(&peer_dir, &agent, 2, 2048);
    idle.set_remotes(vec![Remote {
        name: "peer".into(),
        address: format!("tcp://{peer_address}"),
        scheduler: None,
    }])
    .unwrap();
    let (_idle, idle_address) = start_worker(&idle_dir, &agent, 2, 2048);
    let mut stream =
        fixremote::linux::Connection(std::net::TcpStream::connect(idle_address).unwrap());
    stream
        .0
        .set_read_timeout(Some(std::time::Duration::from_secs(5)))
        .unwrap();
    let initiator = [121; 16];
    protocol::send(
        &mut stream,
        Message::Hello {
            link: LinkId {
                initiator,
                sequence: 0,
            },
            node: initiator,
        },
    )
    .unwrap();
    let Some(Message::HelloAccepted(idle)) =
        protocol::receive(&mut stream, protocol::MAX_MESSAGE_SIZE).unwrap()
    else {
        panic!("idle worker did not join");
    };
    let mut topology = Topology::default();
    while let Some(packet) =
        protocol::receive_packet(&mut stream, protocol::MAX_MESSAGE_SIZE).unwrap()
    {
        if let Packet::Topology(update) = packet {
            topology.merge(&update);
            if topology
                .routes(idle)
                .iter()
                .any(|route| route.name == "peer")
            {
                return;
            }
        }
    }
    panic!("idle worker did not open its configured peer link");
}
