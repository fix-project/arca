use fix::{DataType, ValueType};
use fixcli::{Client, Options};
use std::{
    path::{Path, PathBuf},
    process::Command,
    sync::Once,
};

static CONFIGURE_TRUST: Once = Once::new();

fn input(name: &str) -> PathBuf {
    PathBuf::from(std::env::var("TEST_SRCDIR").unwrap())
        .join(std::env::var("TEST_WORKSPACE").unwrap())
        .join(name)
}
fn repository(name: &str) -> PathBuf {
    repository_with_programs(name, &[])
}

fn repository_with_programs(name: &str, programs: &[(&str, &str)]) -> PathBuf {
    let directory = PathBuf::from(std::env::var("TEST_TMPDIR").unwrap()).join(name);
    std::fs::create_dir(&directory).unwrap();
    let output = Command::new(input(env!("BACKEND")))
        .args(["init"])
        .current_dir(&directory)
        .output()
        .unwrap();
    assert!(output.status.success());
    std::fs::create_dir(directory.join("toolchain")).unwrap();
    let output = Command::new(input(env!("SEED")))
        .args(["create", "."])
        .arg(input(env!("COMPILER")))
        .arg(input(env!("ADD")))
        .arg(input(env!("ADD")))
        .arg("toolchain")
        .arg(format!("scheduler={}", input(env!("SCHEDULER")).display()))
        .arg(format!("add={}", input(env!("ADD")).display()))
        .args(
            programs
                .iter()
                .map(|(name, program)| format!("{name}={}", input(program).display())),
        )
        .arg(format!("fix-parser={}", input(env!("PARSER")).display()))
        .arg(format!(
            "scheduler-failure={}",
            input(env!("SCHEDULER_FAILURE")).display()
        ))
        .current_dir(&directory)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    CONFIGURE_TRUST.call_once(|| {
        let config = PathBuf::from(std::env::var("TEST_TMPDIR").unwrap()).join("api-config");
        std::fs::create_dir_all(&config).unwrap();
        unsafe { std::env::set_var("FIX_CONFIG_DIR", config) };
    });
    directory
}
fn client(directory: &Path) -> Client {
    Client::open(
        directory,
        Options {
            executable: input(env!("BACKEND")),
            trust: directory
                .join(".fix/trust")
                .exists()
                .then(|| directory.join(".fix/trust")),
            unsigned: true,
            memory_mib: 2048,
            ..Options::default()
        },
    )
    .unwrap()
}

#[test]
fn repository_sessions_join_once_and_keep_their_settings() {
    let directory = repository("shared-session");
    let mut options = client(&directory).options().clone();
    options.session_id = Some([17; 16]);
    let mut first = Client::open(&directory, options.clone()).unwrap();
    let node = first.node_identity().unwrap();
    let mut proposed = options.clone();
    proposed.jobs = 3;
    proposed.memory_mib = 4096;
    proposed.scheduler = "unused-proposed-scheduler".into();
    let mut repeated = Client::open(&directory, proposed.clone()).unwrap();
    assert_eq!(repeated.node_identity().unwrap(), node);
    assert_eq!(repeated.options().jobs, options.jobs);
    assert_eq!(repeated.options().memory_mib, options.memory_mib);
    assert_eq!(repeated.options().scheduler, options.scheduler);
    proposed.session_id = Some([29; 16]);
    let mut conflicting = Client::open(&directory, proposed.clone()).unwrap();
    assert!(
        conflicting
            .node_identity()
            .unwrap_err()
            .to_string()
            .contains("different session")
    );
    proposed.join_session = true;
    let mut joined = Client::open(&directory, proposed).unwrap();
    assert_eq!(joined.node_identity().unwrap(), node);
    drop(first);
    let expected = joined.blob(b"shared result").unwrap();
    let actual = joined.eval(&expected).unwrap();
    assert_eq!(
        joined.save(&actual).unwrap(),
        joined.save(&expected).unwrap()
    );
    drop(repeated);
    let actual = joined.eval(&expected).unwrap();
    assert_eq!(
        joined.save(&actual).unwrap(),
        joined.save(&expected).unwrap()
    );
    drop(joined);
    options.session_id = Some([31; 16]);
    let mut replacement = Client::open(&directory, options).unwrap();
    assert_ne!(replacement.node_identity().unwrap(), node);
}

#[test]
fn scheduler_failures_report_the_scheduler_and_guest_error() {
    let directory = repository("scheduler-errors");
    for (input, expected) in [
        (0u64, "Rust panic: named input cannot be loaded"),
        (1u64, "unexpected scheduler result"),
    ] {
        let scheduler = "scheduler-failure";
        let mut options = client(&directory).options().clone();
        options.scheduler = scheduler.into();
        let mut client = Client::open(&directory, options).unwrap();
        let program = client.lookup(scheduler).unwrap();
        let program = client.save(&program).unwrap();
        let input = client.blob(&input.to_le_bytes()).unwrap();
        let error = match client.eval(&input) {
            Ok(_) => panic!("expected the malformed scheduler invocation to fail"),
            Err(error) => error.to_string(),
        };
        assert!(error.contains(&program), "{error}");
        assert!(error.contains(expected), "{error}");
    }
}

#[test]
fn parser_failures_are_distinct_from_literal_error_values() {
    let directory = repository("parser-responses");
    let invoke = |source: &str, config: &Path| {
        Command::new(input(env!("BACKEND")))
            .args([
                "--config",
                "jobs=1",
                "--config",
                "memory=2048",
                "eval",
                source,
            ])
            .current_dir(&directory)
            .env("FIX_TRUST", directory.join(".fix/trust"))
            .env("FIX_UNSIGNED", "true")
            .env("FIX_CONFIG_DIR", config)
            .output()
            .unwrap()
    };
    let config = PathBuf::from(std::env::var_os("FIX_CONFIG_DIR").unwrap());
    let failed = invoke("(", &config);
    assert!(!failed.status.success());
    let diagnostic = String::from_utf8(failed.stderr).unwrap();
    assert!(
        diagnostic.contains("parser fix-parser failed for"),
        "{diagnostic}"
    );
    assert!(diagnostic.contains("unexpected"), "{diagnostic}");
    let output = invoke(r#"("Rust.panic" "valid data")"#, &config);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let name = String::from_utf8(output.stdout).unwrap();
    let mut client = client(&directory);
    let value = client.lookup(name.trim()).unwrap();
    let message = client.get(&value, 1).unwrap();
    let mut bytes = [0; 10];
    client.read(&message, 0, &mut bytes).unwrap();
    assert_eq!(&bytes, b"valid data");

    let name = name.trim();
    let output = invoke(
        &format!("@handle(\"{}.{}\")", &name[..12], &name[62..]),
        &config,
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(String::from_utf8(output.stdout).unwrap().trim(), name);
}

#[test]
fn an_empty_repository_uses_user_default_programs() {
    let root = PathBuf::from(std::env::var("TEST_TMPDIR").unwrap()).join("user-defaults");
    let user = repository("user-defaults");
    let data = root.join("data");
    std::fs::create_dir_all(data.join("fix/bootstrap")).unwrap();
    std::fs::rename(user.join(".fix"), data.join("fix/bootstrap/.fix")).unwrap();
    let bootstrap_repository =
        fixrepository::Repository::open(data.join("fix/bootstrap/.fix").to_str().unwrap())
            .unwrap()
            .unsigned();
    let scheduler = bootstrap_repository.read_label("scheduler").unwrap();
    bootstrap_repository
        .write_label("serial", scheduler)
        .unwrap();
    let user_repository = fixrepository::Repository::init(user.join(".fix").to_str().unwrap())
        .unwrap()
        .unsigned();
    let mut home_client = client(&user);
    let home_blob = home_client.blob(b"home").unwrap();
    home_client.label("payload", &home_blob).unwrap();
    std::fs::remove_file(data.join("fix/bootstrap/.fix/labels/scheduler")).unwrap();
    let project = root.join("project");
    std::fs::create_dir(&project).unwrap();
    let initialized = Command::new(input(env!("BACKEND")))
        .arg("init")
        .current_dir(&project)
        .env("FIX_CONFIG_DIR", user.join("config"))
        .env("XDG_DATA_HOME", &data)
        .output()
        .unwrap();
    assert!(
        initialized.status.success(),
        "{}",
        String::from_utf8_lossy(&initialized.stderr)
    );
    let repository =
        fixrepository::Repository::open(project.join(".fix").to_str().unwrap()).unwrap();
    let remotes = repository.remotes().unwrap();
    assert_eq!(remotes.len(), 1);
    assert_eq!(remotes[0].name, "bootstrap");
    assert_eq!(
        remotes[0].address,
        format!("file://{}", data.join("fix/bootstrap/.fix").display())
    );
    for (setting, name) in [
        (
            "scheduler",
            bootstrap_repository
                .read_label("serial")
                .unwrap()
                .to_string(),
        ),
        (
            "parser",
            bootstrap_repository
                .read_label("fix-parser")
                .unwrap()
                .to_string(),
        ),
        (
            "compiler",
            bootstrap_repository
                .read_label("compile")
                .unwrap()
                .to_string(),
        ),
    ] {
        let configured = Command::new(input(env!("BACKEND")))
            .args(["config", "--global", setting, &name])
            .current_dir(&project)
            .env("FIX_CONFIG_DIR", user.join("config"))
            .env("XDG_DATA_HOME", &data)
            .output()
            .unwrap();
        assert!(configured.status.success());
    }
    let todo = |arguments: &[&str]| {
        Command::new(input(env!("BACKEND")))
            .args(["--config", "jobs=1", "--config", "memory=2048", "todo"])
            .args(arguments)
            .current_dir(&project)
            .env("FIX_CONFIG_DIR", user.join("config"))
            .env("XDG_DATA_HOME", &data)
            .env("FIX_TRUST", data.join("fix/bootstrap/.fix/trust"))
            .env("FIX_UNSIGNED", "true")
            .output()
            .unwrap()
    };
    let uri = "file:///todo-source";
    let added = todo(&["add", "42u64", uri]);
    assert!(
        added.status.success(),
        "{}",
        String::from_utf8_lossy(&added.stderr)
    );
    let listed = todo(&["list", "42u64"]);
    assert!(
        listed.status.success(),
        "{}",
        String::from_utf8_lossy(&listed.stderr)
    );
    assert_eq!(String::from_utf8(listed.stdout).unwrap().trim(), uri);

    let output = Command::new(input(env!("BACKEND")))
        .args([
            "--config",
            "jobs=1",
            "--config",
            "memory=2048",
            "eval",
            "1u64",
        ])
        .current_dir(&project)
        .env("FIX_CONFIG_DIR", user.join("config"))
        .env("XDG_DATA_HOME", &data)
        .env("FIX_TRUST", data.join("fix/bootstrap/.fix/trust"))
        .env("FIX_UNSIGNED", "true")
        .env("FIX_TRUST", data.join("fix/bootstrap/.fix/trust"))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let repository = fixrepository::Repository::open(project.join(".fix").to_str().unwrap())
        .unwrap()
        .unsigned();
    assert!(repository.labels().unwrap().is_empty());
    assert!(
        std::fs::read_dir(project.join(".fix/objects"))
            .unwrap()
            .next()
            .is_some()
    );
    let mut project_client = client(&project);
    let project_blob = project_client.blob(b"project").unwrap();
    project_client.label("payload", &project_blob).unwrap();
    let project_value = repository.read_label("payload").unwrap();
    let file_url = format!("file://{}", user.join(".fix").display());
    let added = Command::new(input(env!("BACKEND")))
        .args(["remote", "add", "home", &file_url])
        .current_dir(&project)
        .env("FIX_CONFIG_DIR", user.join("config"))
        .env("XDG_DATA_HOME", &data)
        .output()
        .unwrap();
    assert!(added.status.success());
    let synced = Command::new(input(env!("BACKEND")))
        .args(["--config", "pull.mode=exact", "pull", "home", "payload"])
        .current_dir(&project)
        .env("FIX_CONFIG_DIR", user.join("config"))
        .env("XDG_DATA_HOME", &data)
        .env("FIX_UNSIGNED", "true")
        .env("FIX_TRUST", data.join("fix/bootstrap/.fix/trust"))
        .output()
        .unwrap();
    assert!(
        synced.status.success(),
        "{}",
        String::from_utf8_lossy(&synced.stderr)
    );
    let replacement = home_client.blob(b"new home").unwrap();
    home_client.label("payload", &replacement).unwrap();
    let pulled = Command::new(input(env!("BACKEND")))
        .args([
            "--config",
            "pull.mode=exact",
            "pull",
            "home",
            "payload",
            "from-home",
        ])
        .current_dir(&project)
        .env("FIX_CONFIG_DIR", user.join("config"))
        .env("XDG_DATA_HOME", &data)
        .env("FIX_UNSIGNED", "true")
        .env("FIX_TRUST", data.join("fix/bootstrap/.fix/trust"))
        .output()
        .unwrap();
    assert!(
        pulled.status.success(),
        "{}",
        String::from_utf8_lossy(&pulled.stderr)
    );
    assert_eq!(
        repository.read_label("payload").unwrap().as_bytes(),
        project_value.as_bytes()
    );
    assert_eq!(
        repository.read_label("from-home").unwrap().as_bytes(),
        user_repository.read_label("payload").unwrap().as_bytes()
    );
    let labels = Command::new(input(env!("BACKEND")))
        .args(["remote", "labels", "home"])
        .current_dir(&project)
        .env("FIX_CONFIG_DIR", user.join("config"))
        .env("XDG_DATA_HOME", &data)
        .env("FIX_UNSIGNED", "true")
        .env("FIX_TRUST", data.join("fix/bootstrap/.fix/trust"))
        .output()
        .unwrap();
    assert!(labels.status.success());
    assert!(
        String::from_utf8(labels.stdout)
            .unwrap()
            .contains("home:payload\t")
    );
    let pushed = Command::new(input(env!("BACKEND")))
        .args([
            "--config",
            "push.mode=exact",
            "push",
            "home",
            "payload",
            "project-copy",
        ])
        .current_dir(&project)
        .env("FIX_CONFIG_DIR", user.join("config"))
        .env("XDG_DATA_HOME", &data)
        .env("FIX_UNSIGNED", "true")
        .env("FIX_TRUST", data.join("fix/bootstrap/.fix/trust"))
        .output()
        .unwrap();
    assert!(
        pushed.status.success(),
        "{}",
        String::from_utf8_lossy(&pushed.stderr)
    );
    assert_eq!(
        user_repository
            .read_label("project-copy")
            .unwrap()
            .as_bytes(),
        project_value.as_bytes()
    );
}

#[test]
fn local_values_can_be_read_without_an_evaluator_and_saved() {
    let directory = PathBuf::from(std::env::var("TEST_TMPDIR").unwrap()).join("local-values");
    fixrepository::Repository::init(directory.join(".fix").to_str().unwrap()).unwrap();
    let mut client = Client::open(&directory, Options::default()).unwrap();
    let contents: Vec<u8> = (0..128).collect();
    let blob = client.blob(&contents).unwrap();
    let number = client.blob(&42u64.to_le_bytes()).unwrap();
    let tree = client.tree(&[blob.clone(), number]).unwrap();
    assert_eq!(client.value_type(&tree).unwrap(), ValueType::Object);
    assert_eq!(client.data_type(&tree).unwrap(), DataType::Tree);
    assert_eq!(client.len(&tree).unwrap(), 2);
    assert!(!client.is_tag(&tree).unwrap());
    assert!(client.is_comparable(&tree).unwrap());
    let reference = client.reference(&tree).unwrap();
    assert_eq!(client.value_type(&reference).unwrap(), ValueType::Ref);
    let child = client.get(&tree, 0).unwrap();
    assert!(client.equals(&child, &blob).unwrap());
    assert_eq!(client.data_type(&child).unwrap(), DataType::Blob);
    assert_eq!(client.len(&child).unwrap(), contents.len() as u64);
    let mut slice = [0; 17];
    client.read(&child, 31, &mut slice).unwrap();
    assert_eq!(slice, contents[31..48]);
    let name = client.save(&tree).unwrap();
    drop(tree);
    drop(blob);
    client.read(&child, 31, &mut slice).unwrap();
    assert_eq!(slice, contents[31..48]);
    client.close().unwrap();

    let mut client = Client::open(&directory, Options::default()).unwrap();
    let restored = client.lookup(&name).unwrap();
    let abbreviated = client
        .lookup(&format!("{}.{suffix}", &name[..12], suffix = &name[62..]))
        .unwrap();
    assert!(client.equals(&restored, &abbreviated).unwrap());
    let child = client.get(&restored, 0).unwrap();
    let mut result = vec![0; contents.len()];
    client.read(&child, 0, &mut result).unwrap();
    assert_eq!(result, contents);
}

#[test]
fn persistent_session_values_evaluation_and_storage() {
    let directory = repository("roundtrip");
    let mut session = client(&directory);
    let left = session.blob(&20u64.to_le_bytes()).unwrap();
    let right = session.blob(&22u64.to_le_bytes()).unwrap();
    let add = session.lookup("add").unwrap();
    let metadata = session.blob(&(512u64 << 20).to_le_bytes()).unwrap();
    let combination = session.tree(&[metadata, add, left, right]).unwrap();
    let application = session.application(&combination).unwrap();
    assert_eq!(session.value_type(&application).unwrap(), ValueType::Thunk);
    let request = session.strict(&application).unwrap();
    let result = session.eval(&request).unwrap();
    let invalid = session.blob(b"not a combination").unwrap();
    assert!(session.call(&invalid).is_err());
    let trust_path = directory.join(".fix/trust");
    let trust = std::fs::read(&trust_path).unwrap();
    std::fs::write(&trust_path, b"invalid trust configuration").unwrap();
    assert!(session.eval(&request).is_err());
    std::fs::write(&trust_path, trust).unwrap();
    let repeated = session.eval(&request).unwrap();
    assert_eq!(
        session.save(&repeated).unwrap(),
        session.save(&result).unwrap()
    );
    let mut bytes = [0; 8];
    session.read(&result, 0, &mut bytes).unwrap();
    assert_eq!(u64::from_le_bytes(bytes), 42);
    session.label("answer", &result).unwrap();
    let name = session.save(&result).unwrap();
    session.close().unwrap();
    let mut session = client(&directory);
    let result = session.lookup("answer").unwrap();
    assert_eq!(session.save(&result).unwrap(), name);
    session.close().unwrap();
}

fn assert_trap(client: &mut Client, result: &fixcli::Value, code: u32) {
    assert!(!client.is_tag(result).unwrap());
    assert_eq!(client.len(result).unwrap(), 2);
    let marker = client.get(result, 0).unwrap();
    let reason = client.get(result, 1).unwrap();
    assert_eq!(client.len(&marker).unwrap(), 9);
    assert_eq!(client.len(&reason).unwrap(), 4);
    let mut bytes = [0; 9];
    client.read(&marker, 0, &mut bytes).unwrap();
    assert_eq!(&bytes, b"Wasm.trap");
    let mut bytes = [0; 4];
    client.read(&reason, 0, &mut bytes).unwrap();
    assert_eq!(u32::from_le_bytes(bytes), code);
}

#[test]
fn a_trapped_invocation_does_not_terminate_the_host() {
    let directory = repository("failed-invocation");
    let mut session = client(&directory);
    let add = session.lookup("add").unwrap();
    let metadata = session.blob(&(512u64 << 20).to_le_bytes()).unwrap();
    let combination = session.tree(&[metadata, add]).unwrap();
    let result = session.call(&combination).unwrap();
    assert_trap(&mut session, &result, 1);
    for number in [20u64, 21] {
        let metadata = session.blob(&(512u64 << 20).to_le_bytes()).unwrap();
        let add = session.lookup("add").unwrap();
        let argument = session.blob(&number.to_le_bytes()).unwrap();
        let combination = session
            .tree(&[metadata, add, argument.clone(), argument])
            .unwrap();
        let result = session.call(&combination).unwrap();
        let mut bytes = [0; 8];
        session.read(&result, 0, &mut bytes).unwrap();
        assert_eq!(u64::from_le_bytes(bytes), number * 2);
    }
    session.close().unwrap();
}

#[test]
fn schedulers_choose_whether_to_persist_coupons() {
    fn claims(directory: &Path) -> std::collections::BTreeSet<String> {
        fixrepository::Repository::open(directory.join(".fix").to_str().unwrap())
            .unwrap()
            .unsigned()
            .claims(&[])
            .unwrap()
            .iter()
            .map(|tree| tree.as_handle().to_string())
            .collect()
    }
    for (scheduler, persists) in [("scheduler", true), ("recompute", false)] {
        let directory = repository_with_programs(
            &format!("persist-{scheduler}"),
            &[("recompute", env!("RECOMPUTE"))],
        );
        let before = claims(&directory);
        let mut session = Client::open(
            &directory,
            Options {
                executable: input(env!("BACKEND")),
                trust: Some(directory.join(".fix/trust")),
                unsigned: true,
                memory_mib: 2048,
                scheduler: scheduler.into(),
                ..Options::default()
            },
        )
        .unwrap();
        let left = session.blob(&20u64.to_le_bytes()).unwrap();
        let right = session.blob(&22u64.to_le_bytes()).unwrap();
        let add = session.lookup("add").unwrap();
        let metadata = session.blob(&(512u64 << 20).to_le_bytes()).unwrap();
        let combination = session.tree(&[metadata, add, left, right]).unwrap();
        let application = session.application(&combination).unwrap();
        let request = session.strict(&application).unwrap();
        let result = session.eval(&request).unwrap();
        let mut bytes = [0; 8];
        session.read(&result, 0, &mut bytes).unwrap();
        assert_eq!(u64::from_le_bytes(bytes), 42);
        let after = claims(&directory);
        assert_eq!(after.difference(&before).next().is_some(), persists);
        let again = session.eval(&request).unwrap();
        session.read(&again, 0, &mut bytes).unwrap();
        assert_eq!(u64::from_le_bytes(bytes), 42);
        session.close().unwrap();
    }
}

#[test]
fn force_chain_returns_coupons_for_mixed_thunk_encodings() {
    use fixrepository::{
        Repository,
        handle::{Blob, Handle},
    };

    let directory = repository("force-chain");
    let repository = Repository::open(directory.join(".fix").to_str().unwrap())
        .unwrap()
        .unsigned();
    let payload = [42; 64];
    let reference = repository.create_blob(&payload).unwrap().into_ref();
    let reference_name = Handle::from(reference).to_string();
    let index = Blob::literal(&0u64.to_le_bytes()).unwrap().into();
    let mut thunk = reference.identification();
    let mut intermediate = thunk;
    let chain_length = 2048;
    for step in 1..=chain_length {
        let selected = match step % 3 {
            0 => thunk.into(),
            1 => thunk.strict().into(),
            _ => thunk.shallow().into(),
        };
        let target = repository.create_tree(&[selected]).unwrap().into_ref();
        thunk = repository
            .create_tree(&[target.into(), index])
            .unwrap()
            .into_ref()
            .selection();
        if step == chain_length / 2 {
            intermediate = thunk;
        }
    }

    let check_force = |client: &mut Client, subject: Handle| {
        let limits = client.blob(&(1u64 << 30).to_le_bytes()).unwrap();
        let scheduler = client.lookup("scheduler").unwrap();
        let operation = client.blob(b"force").unwrap();
        let input = client.lookup(&subject.to_string()).unwrap();
        let request = client
            .tree(&[limits, scheduler, operation, input.clone()])
            .unwrap();
        let coupon = client.schedule(&request).unwrap();
        let result = client.claimed(&coupon, 3, &input).unwrap();
        assert_eq!(client.value_type(&result).unwrap(), ValueType::Ref);
        assert_eq!(client.save(&result).unwrap(), reference_name);

        let force = Blob::literal(&3u64.to_le_bytes()).unwrap().into();
        let saved = client.save(&coupon).unwrap();
        assert!(
            repository
                .claims(&[force, subject])
                .unwrap()
                .iter()
                .any(|claim| claim.as_handle().to_string() == saved)
        );
    };

    let mut session = client(&directory);
    check_force(&mut session, intermediate.into());
    session.close().unwrap();

    let mut session = client(&directory);
    check_force(&mut session, thunk.into());
    let input = session.lookup(&Handle::from(thunk).to_string()).unwrap();
    let shallow = session.shallow(&input).unwrap();
    let result = session.eval(&shallow).unwrap();
    assert_eq!(session.value_type(&result).unwrap(), ValueType::Ref);
    assert_eq!(session.save(&result).unwrap(), reference_name);
    let strict = session.strict(&input).unwrap();
    let result = session.eval(&strict).unwrap();
    assert_eq!(session.value_type(&result).unwrap(), ValueType::Object);
    let mut bytes = [0; 64];
    session.read(&result, 0, &mut bytes).unwrap();
    assert_eq!(bytes, payload);
    session.close().unwrap();
}

#[test]
fn hint_persists_apply_and_eval_coupons_for_advised_inputs() {
    use fixrepository::handle::{Blob, Handle, Ref, Tree};

    for (scheduler, memoizes) in [("scheduler", true), ("serial", false)] {
        let directory = repository_with_programs(
            &format!("canonicalization-{scheduler}"),
            &[("memo-hint", env!("MEMO_HINT")), ("serial", env!("SERIAL"))],
        );
        let mut options = client(&directory).options().clone();
        options.scheduler = scheduler.into();
        let mut client = Client::open(&directory, options).unwrap();
        let metadata = client.blob(&(512u64 << 20).to_le_bytes()).unwrap();
        let add = client.lookup("add").unwrap();
        let advisor = client.lookup("memo-hint").unwrap();
        let mut subjects = Vec::new();
        let mut inputs = Vec::new();
        for number in [21u64, 22] {
            let operand = client.blob(&number.to_le_bytes()).unwrap();
            let combination = client
                .tree(&[metadata.clone(), add.clone(), operand.clone(), operand])
                .unwrap();
            let application = client.application(&combination).unwrap();
            let evaluation = client.strict(&application).unwrap();
            subjects.push([
                (1, client.save(&evaluation).unwrap()),
                (2, client.save(&combination).unwrap()),
                (3, client.save(&application).unwrap()),
            ]);
            inputs.push((combination, evaluation));
        }
        let [(advised, dependency), (_, other)] = inputs.try_into().unwrap();
        let late = client.blob(b"late").unwrap();
        let call = client
            .tree(&[metadata, advisor, late, advised, dependency])
            .unwrap();
        let thunk = client.application(&call).unwrap();
        let entry = client.strict(&thunk).unwrap();
        let request = client.tree(&[entry, other]).unwrap();
        let expected_final = (1, client.save(&request).unwrap());
        let repository = fixrepository::Repository::open(directory.join(".fix").to_str().unwrap())
            .unwrap()
            .unsigned();
        let before: std::collections::BTreeSet<_> = repository
            .claims(&[])
            .unwrap()
            .into_iter()
            .map(|coupon| coupon.as_handle().to_string())
            .collect();

        let result = client.eval(&request).unwrap();
        for (index, expected) in [42u64, 44].into_iter().enumerate() {
            let field = client.get(&result, index).unwrap();
            let mut bytes = [0; 8];
            client.read(&field, 0, &mut bytes).unwrap();
            assert_eq!(u64::from_le_bytes(bytes), expected);
        }

        let mut saved = std::collections::BTreeSet::new();
        for coupon in repository.claims(&[]).unwrap() {
            let name = coupon.as_handle().to_string();
            if before.contains(&name) {
                continue;
            }
            let coupon = repository.read_tree(coupon).unwrap();
            let claim = Ref::try_from(coupon[1]).unwrap().object_descriptor();
            let fields = repository
                .read_tree(Tree::try_from(Handle::from(claim)).unwrap())
                .unwrap();
            let operation = repository
                .read_blob(Blob::try_from(fields[0]).unwrap())
                .unwrap();
            saved.insert((
                u64::from_le_bytes(operation.as_ref().try_into().unwrap()),
                fields[1].to_string(),
            ));
        }
        assert!(saved.contains(&expected_final));
        let [advised, unadvised] = subjects.try_into().unwrap();
        for claim in advised.iter().take(2) {
            assert_eq!(saved.contains(claim), memoizes, "{scheduler}: {claim:?}");
        }
        assert!(!saved.contains(&advised[2]));
        assert!(unadvised.iter().all(|claim| !saved.contains(claim)));
        client.close().unwrap();
    }
}

#[test]
fn persistent_session_returns_guest_traps() {
    let directory = repository("failed-session");
    let mut session = client(&directory);
    let add = session.lookup("add").unwrap();
    let metadata = session.blob(&(512u64 << 20).to_le_bytes()).unwrap();
    let combination = session.tree(&[metadata, add]).unwrap();
    let result = session.call(&combination).unwrap();
    assert_trap(&mut session, &result, 1);
    session.close().unwrap();
}

#[test]
fn perf_capture_preserves_results_and_exports_callchains() {
    let directory = repository("perf-capture");
    let mut session = client(&directory);
    let mut opaque = [0; 128];
    opaque[..6].copy_from_slice(b"\x7fELF\x02\x01");
    let opaque = session.blob(&opaque).unwrap();
    session.label("opaque", &opaque).unwrap();
    let left = session.blob(&20u64.to_le_bytes()).unwrap();
    let right = session.blob(&22u64.to_le_bytes()).unwrap();
    let add = session.lookup("add").unwrap();
    let metadata = session.blob(&(512u64 << 20).to_le_bytes()).unwrap();
    let combination = session.tree(&[metadata, add, left, right]).unwrap();
    let combination = session.save(&combination).unwrap();
    let expected = session.blob(&42u64.to_le_bytes()).unwrap();
    let expected = session.save(&expected).unwrap();
    session.close().unwrap();
    let profile = directory.join("evaluation.perf.data");
    let output = Command::new(input(env!("BACKEND")))
        .arg("--config")
        .arg(format!("perf={}", profile.display()))
        .args([
            "--config",
            "memory=2048",
            "--config",
            "jobs=2",
            "plumbing",
            "call",
            &combination,
        ])
        .current_dir(&directory)
        .env("FIX_UNSIGNED", "true")
        .env("FIX_TRUST", directory.join(".fix/trust"))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(String::from_utf8(output.stdout).unwrap().trim(), expected);
    let data = std::fs::read(profile).unwrap();
    assert_eq!(&data[..8], b"PERFILE2");
    let number = |offset| u64::from_le_bytes(data[offset..offset + 8].try_into().unwrap());
    let attr_offset = number(24) as usize;
    let sample_type = number(attr_offset + 24);
    assert_ne!(sample_type & (1 << 5), 0);
    let start = number(40) as usize;
    let end = start + number(48) as usize;
    let mut cursor = start;
    while cursor < end {
        let size = u16::from_le_bytes(data[cursor + 6..cursor + 8].try_into().unwrap()) as usize;
        assert!(size >= 8 && cursor + size <= end);
        let kind = u32::from_le_bytes(data[cursor..cursor + 4].try_into().unwrap());
        if kind == 9 {
            let depth = number(cursor + 48) as usize;
            assert!(depth > 0 && 56 + depth * 8 <= size);
            assert_eq!(number(cursor + 8), number(cursor + 56));
        }
        cursor += size;
    }
    assert_eq!(cursor, end);
}

#[test]
fn info_describes_unloaded_names_metadata_and_coupon_claims() {
    use fixrepository::{
        Repository,
        handle::{Blob, Tree},
    };
    let directory = PathBuf::from(std::env::var("TEST_TMPDIR").unwrap()).join("info");
    std::fs::create_dir(&directory).unwrap();
    let repository = Repository::init(directory.join(".fix").to_str().unwrap())
        .unwrap()
        .unsigned();
    let blob = Blob::canonical(&[37; 1024]).unwrap();
    let reference = blob.into_ref();
    repository.write_label("payload", reference.into()).unwrap();
    let uri = repository
        .create_blob(b"https://example.invalid/payload")
        .unwrap();
    let sources = repository.create_tree(&[uri.into()]).unwrap();
    repository
        .set_todo(reference.into(), sources.into())
        .unwrap();
    let result = Blob::literal(&42u64.to_le_bytes()).unwrap();
    let claim = repository
        .create_tree(&[
            Blob::literal(&1u64.to_le_bytes()).unwrap().into(),
            reference.into(),
            result.into(),
        ])
        .unwrap();
    let fields = [Tree::empty().into(), claim.into_ref().into()];
    let coupon = Tree::canonical(&fields).unwrap().tag_descriptor();
    repository
        .publish(
            coupon.into(),
            &fields
                .iter()
                .flat_map(|field| *field.as_bytes())
                .collect::<Vec<_>>(),
        )
        .unwrap();
    for kind in [b"Runnable".as_slice(), b"Example annotation".as_slice()] {
        let fields = [
            Tree::empty().into(),
            reference.into(),
            Blob::literal(kind).unwrap().into(),
        ];
        let tag = Tree::canonical(&fields).unwrap().tag_descriptor();
        repository
            .publish(
                tag.into(),
                &fields
                    .iter()
                    .flat_map(|field| *field.as_bytes())
                    .collect::<Vec<_>>(),
            )
            .unwrap();
    }
    let identity = fixrepository::handle::Ref::from(reference).identification();
    for (label, value) in [
        ("identity", identity.into()),
        ("encoded", identity.strict().into()),
    ] {
        repository.write_label(label, value).unwrap();
        let inspected = Command::new(input(env!("BACKEND")))
            .args(["info", label])
            .env("FIX_UNSIGNED", "true")
            .current_dir(&directory)
            .output()
            .unwrap();
        assert!(
            inspected.status.success(),
            "{}",
            String::from_utf8_lossy(&inspected.stderr)
        );
        assert!(
            String::from_utf8(inspected.stdout)
                .unwrap()
                .contains("Identification")
        );
    }
    let output = Command::new(input(env!("BACKEND")))
        .env("FIX_UNSIGNED", "true")
        .args([
            "info",
            &format!(
                "{}.{:02x}",
                &reference.as_handle().to_string()[..12],
                reference.as_handle().as_bytes()[31]
            ),
        ])
        .current_dir(&directory)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report = String::from_utf8(output.stdout).unwrap();
    for text in [
        "Representation: Ref",
        "Data: Blob, 1024 bytes",
        "Local backing: absent",
        "Labels: payload",
        "https://example.invalid/payload",
        "Coupons: 1",
        "Evaluate:",
        "Recognized certificates: 1",
        "Runnable:",
        "Other tags: 1",
        "Example annotation",
        &format!("Name: {}\n", reference.as_handle()),
        "Evaluate: payload -> 42u64",
    ] {
        assert!(report.contains(text), "missing {text:?}: {report}");
    }
    let output = Command::new(input(env!("BACKEND")))
        .env("FIX_UNSIGNED", "true")
        .args(["--config", "abbreviate=false", "info", "payload"])
        .current_dir(&directory)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report = String::from_utf8(output.stdout).unwrap();
    for text in [
        format!("Name: {}\n", reference.as_handle()),
        coupon.as_handle().to_string(),
        result.as_handle().to_string(),
        format!(
            "Evaluate: {} -> {}",
            reference.as_handle(),
            result.as_handle()
        ),
    ] {
        assert!(report.contains(&text), "missing {text:?}: {report}");
    }
}

#[test]
fn addblob_scheduler_handles_scoped_addition_and_ordinary_applications() {
    let directory = repository_with_programs(
        "addblob-scheduler",
        &[
            ("addblob-scheduler", env!("ADD_SCHEDULER")),
            ("addblob-theory", env!("ADD_THEORY")),
            ("identity", env!("IDENTITY")),
        ],
    );
    let run = |args: &[&str]| {
        let mut command = Command::new(input(env!("BACKEND")));
        if args.first() != Some(&"config") {
            command.args(["--config", "jobs=1", "--config", "memory=2048"]);
        }
        let output = command
            .args(args)
            .env("FIX_UNSIGNED", "true")
            .env("FIX_TRUST", directory.join(".fix/trust"))
            .current_dir(&directory)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{args:?}: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        (
            String::from_utf8(output.stdout).unwrap(),
            String::from_utf8(output.stderr).unwrap(),
        )
    };
    run(&["config", "scheduler", "addblob-scheduler"]);
    run(&["config", "theory", "addblob-theory"]);
    let mut builder = client(&directory);
    let budget = builder.blob(&268435456u64.to_le_bytes()).unwrap();
    let add = builder.lookup("add").unwrap();
    let one = builder.blob(&1u64.to_le_bytes()).unwrap();
    let two = builder.blob(&2u64.to_le_bytes()).unwrap();
    let four = builder.blob(&4u64.to_le_bytes()).unwrap();
    let eight = builder.blob(&8u64.to_le_bytes()).unwrap();
    let fifteen = builder.blob(&15u64.to_le_bytes()).unwrap();
    let identity = builder.lookup("identity").unwrap();
    let ordinary = builder
        .tree(&[budget.clone(), identity.clone(), one.clone(), two.clone()])
        .unwrap();
    let ordinary_name = builder.save(&ordinary).unwrap();
    let ordinary_application = builder.application(&ordinary).unwrap();
    let ordinary_eval = builder.strict(&ordinary_application).unwrap();
    builder.label("ordinary", &ordinary_eval).unwrap();
    let sum = |builder: &mut Client, left, right| {
        let combination = builder
            .tree(&[budget.clone(), add.clone(), left, right])
            .unwrap();
        let application = builder.application(&combination).unwrap();
        builder.strict(&application).unwrap()
    };
    let balanced = sum(&mut builder, one.clone(), two.clone());
    builder.label("balanced", &balanced).unwrap();
    let inner = sum(&mut builder, one, eight);
    let inner = sum(&mut builder, four, inner);
    let subject = sum(&mut builder, two.clone(), inner);
    builder.label("subject", &subject).unwrap();
    let nested = builder
        .tree(&[budget.clone(), identity.clone(), subject, two.clone()])
        .unwrap();
    let nested_application = builder.application(&nested).unwrap();
    let nested_eval = builder.strict(&nested_application).unwrap();
    builder.label("nested", &nested_eval).unwrap();
    let nested_result = builder.tree(&[budget, identity, fifteen, two]).unwrap();
    let nested_result_name = builder.save(&nested_result).unwrap();
    builder.close().unwrap();
    let (result, stderr) = run(&["eval", r#"@label("subject")"#]);
    let (theory, _) = run(&["plumbing", "resolve", "addblob-theory"]);
    assert!(
        stderr.contains(&format!("Theory: addblob-theory ({})", theory.trim())),
        "{stderr}"
    );
    assert_eq!(
        run(&["plumbing", "read-blob", "--u64", result.trim()])
            .0
            .trim(),
        "15"
    );
    let (report, _) = run(&["info", "subject"]);
    assert!(report.contains("Evaluate modulo "), "{report}");
    let (balanced, stderr) = run(&["eval", r#"@label("balanced")"#]);
    assert!(!stderr.contains("Theory: "), "{stderr}");
    assert_eq!(
        run(&["plumbing", "read-blob", "--u64", balanced.trim()])
            .0
            .trim(),
        "3"
    );
    let (value, stderr) = run(&["eval", r#"@label("ordinary")"#]);
    assert_eq!(value.trim(), ordinary_name);
    assert!(!stderr.contains("Theory: "));
    let (report, _) = run(&["info", "ordinary"]);
    assert!(report.contains("Evaluate: "), "{report}");
    let (value, stderr) = run(&["eval", r#"@label("nested")"#]);
    assert_eq!(value.trim(), nested_result_name);
    assert!(stderr.contains("Theory: addblob-theory ("), "{stderr}");
    run(&["config", "--unset", "theory"]);
    let (pure, stderr) = run(&["eval", r#"@label("subject")"#]);
    assert_eq!(pure, result);
    assert!(!stderr.contains("Theory: "));
}

#[test]
fn word_count_reduces_line_splits_modulo_addition() {
    let directory = repository_with_programs(
        "word-count",
        &[
            ("word-count", env!("WORD_COUNT")),
            ("word-count-mapper", env!("WORD_COUNT_MAPPER")),
            ("word-count-scheduler", env!("WORD_COUNT_SCHEDULER")),
            ("addblob-theory", env!("ADD_THEORY")),
        ],
    );
    let run = |args: &[&str], trace: Option<&str>| {
        let mut command = Command::new(input(env!("BACKEND")));
        command.args(["--config", "jobs=2", "--config", "memory=2048"]);
        if let Some(trace) = trace.filter(|_| vmm::TRACING_ENABLED) {
            command.args(["--config", &format!("trace={trace}")]);
        }
        let output = command
            .args(args)
            .env("FIX_UNSIGNED", "true")
            .env("FIX_TRUST", directory.join(".fix/trust"))
            .current_dir(&directory)
            .output()
            .unwrap();
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(output.status.success(), "{args:?}: {stderr}");
        (String::from_utf8(output.stdout).unwrap(), stderr)
    };
    let mut builder = client(&directory);
    let budget = builder.blob(&268435456u64.to_le_bytes()).unwrap();
    let planner = builder.lookup("word-count").unwrap();
    let mapper = builder.lookup("word-count-mapper").unwrap();
    let add = builder.lookup("add").unwrap();
    let split = builder.blob(&5u64.to_le_bytes()).unwrap();
    let closure = builder
        .tree(&[budget.clone(), planner, mapper, add, split])
        .unwrap();
    let lines: [&[u8]; 3] = [
        b"aaaa\r\n\nxxxxaaa\n",
        b"xxxxxxxxxxxxxxxxxxxxaaa\rbbb\r\naa\r\n",
        b"aaa",
    ];
    let haystack = builder.blob(&lines.concat()).unwrap();
    let chunks = lines.map(|bytes| {
        let blob = builder.blob(bytes).unwrap();
        builder.reference(&blob).unwrap()
    });
    let chunks = builder.tree(&chunks).unwrap();
    let needle = builder.blob(b"aaa").unwrap();
    for (label, input) in [("count", haystack), ("chunked", chunks)] {
        let count = builder
            .tree(&[budget.clone(), closure.clone(), input, needle.clone()])
            .unwrap();
        let count = builder.application(&count).unwrap();
        let count = builder.strict(&count).unwrap();
        builder.label(label, &count).unwrap();
    }
    builder.close().unwrap();

    let (pure, _) = run(&["eval", r#"@label("count")"#], Some("plain.jsonl"));

    let (result, stderr) = run(
        &[
            "--config",
            "scheduler=word-count-scheduler",
            "--config",
            "theory=addblob-theory",
            "eval",
            r#"@label("count")"#,
        ],
        None,
    );
    assert!(stderr.contains("Theory: addblob-theory ("), "{stderr}");
    let (chunked, stderr) = run(
        &[
            "--config",
            "scheduler=word-count-scheduler",
            "--config",
            "theory=addblob-theory",
            "eval",
            r#"@label("chunked")"#,
        ],
        Some("theory.jsonl"),
    );
    assert!(stderr.contains("Theory: addblob-theory ("), "{stderr}");
    assert_eq!(chunked, result);
    assert_eq!(pure, result);
    let (count, _) = run(&["plumbing", "read-blob", "--u64", result.trim()], None);
    assert_eq!(count.trim(), "5");

    if vmm::TRACING_ENABLED {
        for trace in ["plain.jsonl", "theory.jsonl"] {
            let json = std::fs::read_to_string(directory.join(trace)).unwrap();
            let batches = json
                .lines()
                .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
                .collect::<Vec<_>>();
            let spans = batches
                .iter()
                .flat_map(|batch| batch["resourceSpans"].as_array().unwrap())
                .flat_map(|resource| resource["scopeSpans"].as_array().unwrap())
                .flat_map(|scope| scope["spans"].as_array().unwrap())
                .collect::<Vec<_>>();
            let evaluation = spans
                .iter()
                .find(|span| {
                    span["events"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|event| event["name"] == "schedule_timing")
                })
                .unwrap();
            for name in ["word-count-mapper", "add"] {
                let applications = spans
                    .iter()
                    .filter(|span| span["name"] == name)
                    .collect::<Vec<_>>();
                assert!(!applications.is_empty(), "{trace}: no {name} spans");
                for application in applications {
                    assert_eq!(
                        application["parentSpanId"], evaluation["spanId"],
                        "{trace}: {name} did not nest beneath its evaluation"
                    );
                }
            }
        }
    }
}

#[test]
fn zero_workers_reject_local_applications_without_waiting_for_a_worker() {
    let directory = repository("zero-workers");
    let output = Command::new(input(env!("BACKEND")))
        .env("FIX_UNSIGNED", "true")
        .args([
            "--config",
            "jobs=0",
            "--config",
            "memory=2048",
            "*#(268435456u64 @label(\"add\") 1u64 2u64)",
        ])
        .env("FIX_TRUST", directory.join(".fix/trust"))
        .current_dir(&directory)
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("local application execution is disabled"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn account_resource_defaults_and_command_overrides() {
    let directory = repository("resource-defaults");
    let config = directory.join("account-config");
    std::fs::create_dir(&config).unwrap();
    let run = |arguments: &[&str]| {
        Command::new(input(env!("BACKEND")))
            .env("FIX_UNSIGNED", "true")
            .args(arguments)
            .env("FIX_CONFIG_DIR", &config)
            .env("FIX_TRUST", directory.join(".fix/trust"))
            .env_remove("FIX_JOBS")
            .current_dir(&directory)
            .output()
            .unwrap()
    };
    let succeeds = |arguments: &[&str]| {
        let output = run(arguments);
        assert!(
            output.status.success(),
            "{arguments:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        output
    };
    succeeds(&["config", "--global", "jobs", "0"]);
    succeeds(&["config", "--global", "memory", "2048"]);
    let expression = "*#(1073741824u64 @label(\"add\") 1u64 2u64)";
    let output = run(&[expression]);
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("local application execution is disabled")
    );
    succeeds(&["--config", "jobs=1", "--config", "memory=2048", expression]);
    assert_eq!(
        String::from_utf8(succeeds(&["config", "jobs"]).stdout)
            .unwrap()
            .trim(),
        "0"
    );
    succeeds(&["config", "jobs", "1"]);
    succeeds(&[expression]);
    succeeds(&["config", "--global", "memory", "512"]);
    let expression = "*#(1073741824u64 @label(\"add\") 1u64 3u64)";
    let output = run(&[expression]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("memory admission rejected"));
    succeeds(&["--config", "memory=2048", expression]);
    succeeds(&["config", "memory", "2048"]);
    succeeds(&["*#(1073741824u64 @label(\"add\") 1u64 4u64)"]);
    for (key, value) in [
        ("jobs", "-1"),
        ("jobs", "bad"),
        ("memory", "0"),
        ("memory", "17"),
    ] {
        assert!(!run(&["config", "--global", key, value]).status.success());
        assert!(
            !run(&["--config", &format!("{key}={value}"), "1u64"])
                .status
                .success()
        );
    }
}
