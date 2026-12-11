use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

fn runfiles() -> PathBuf {
    PathBuf::from(std::env::var("TEST_SRCDIR").unwrap())
        .join(std::env::var("TEST_WORKSPACE").unwrap())
}

fn seed_tool(directory: &Path, arguments: &[String]) {
    let output = Command::new(runfiles().join(env!("FIX_SEED")))
        .args(arguments)
        .env("FIX_UNSIGNED", "true")
        .current_dir(directory)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn program(name: &str, path: &str) -> String {
    format!("{name}={}", runfiles().join(path).display())
}

fn seed(directory: &Path, programs: &[(&str, &str)]) {
    let toolchain = directory.join(".toolchain");
    std::fs::create_dir_all(&toolchain).unwrap();
    let mut arguments: Vec<String> = ["create", "."].map(String::from).into();
    for path in [
        env!("FIX_COMPILE"),
        env!("FIX_IDENTITY"),
        env!("FIX_IDENTITY"),
    ] {
        arguments.push(runfiles().join(path).display().to_string());
    }
    arguments.push(toolchain.display().to_string());
    arguments.push(program("evaluator", env!("FIX_SCHEDULER")));
    arguments.extend(programs.iter().map(|(name, path)| program(name, path)));
    seed_tool(directory, &arguments);
    std::fs::remove_dir(&toolchain).unwrap();
}

fn trust_file() -> &'static Path {
    static TRUST: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    TRUST.get_or_init(|| {
        let directory = PathBuf::from(std::env::var("TEST_TMPDIR").unwrap()).join("authority");
        std::fs::create_dir_all(&directory).unwrap();
        seed(&directory, &[]);
        directory.join(".fix/trust")
    })
}

fn configuration() -> PathBuf {
    PathBuf::from(std::env::var("TEST_TMPDIR").unwrap()).join("user-config")
}

fn command(directory: &Path, arguments: &[&str]) -> Command {
    let mut command = Command::new(runfiles().join(env!("FIX_CLI")));
    command
        .args(arguments)
        .env("FIX_UNSIGNED", "true")
        .current_dir(directory)
        .env("FIX_JOBS", "1")
        .env("FIX_TRUST", trust_file())
        .env("FIX_CONFIG_DIR", configuration())
        .env(
            "XDG_DATA_HOME",
            PathBuf::from(std::env::var("TEST_TMPDIR").unwrap()).join("data"),
        )
        .env("FIX_SCHEDULER", "evaluator")
        .env_remove("BUILD_WORKSPACE_DIRECTORY");
    command
}

fn run(directory: &Path, arguments: &[&str], input: &[u8], status: i32) -> Vec<u8> {
    let mut child = command(directory, arguments)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input).unwrap();
    let output = child.wait_with_output().unwrap();
    assert_eq!(
        output.status.code(),
        Some(status),
        "{arguments:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    if status == 2 {
        assert!(output.stdout.is_empty());
    }
    output.stdout
}

fn text(bytes: Vec<u8>) -> String {
    String::from_utf8(bytes).unwrap().trim_end().into()
}

fn value(directory: &Path, arguments: &[&str]) -> String {
    text(run(directory, arguments, b"", 0))
}

fn claim(directory: &Path, coupon: &str) -> Vec<String> {
    let fields = value(directory, &["plumbing", "read-tree", coupon]);
    let reference = fields.lines().nth(1).unwrap();
    let flags = u8::from_str_radix(&reference[62..], 16).unwrap();
    assert_eq!(flags & 0x1f, 0x10, "{coupon}: {fields}");
    let object = format!("{}{:02x}", &reference[..62], flags & 0xe0);
    value(directory, &["plumbing", "read-tree", &object])
        .lines()
        .map(str::to_owned)
        .collect()
}

fn think(directory: &Path, input: &str) -> String {
    let mode = value(directory, &["plumbing", "create-blob", "--string", "think"]);
    let budget = value(
        directory,
        &["plumbing", "create-blob", "--u64", "2147483648"],
    );
    let request = value(
        directory,
        &[
            "plumbing",
            "create-tree",
            &budget,
            "evaluator",
            &mode,
            input,
        ],
    );
    let coupon = value(directory, &["plumbing", "schedule", &request]);
    let claim = claim(directory, &coupon);
    assert_eq!(claim[1], input);
    claim[2].clone()
}

fn compiler(directory: &Path) -> String {
    let closure = value(directory, &["plumbing", "read-tree", "compile"]);
    let fixpoint = value(
        directory,
        &["plumbing", "read-tree", closure.lines().nth(1).unwrap()],
    );
    fixpoint.lines().nth(1).unwrap().to_owned()
}

fn archive(directory: &Path, values: &[&str], path: &Path) {
    let mut arguments = vec!["plumbing", "visit", "--paths"];
    arguments.extend_from_slice(values);
    let paths = run(directory, &arguments, b"", 0);
    let repository = PathBuf::from(value(directory, &["plumbing", "repository"]));
    let headers = directory.join(".archive-headers");
    for name in ["data", "objects", "labels"] {
        std::fs::create_dir_all(headers.join(".fix").join(name)).unwrap();
    }
    let mut child = Command::new("tar")
        .arg("--create")
        .arg("--file")
        .arg(path)
        .args(["--no-recursion", "--directory"])
        .arg(&headers)
        .args([".fix/data", ".fix/objects", ".fix/labels", "--directory"])
        .arg(repository.parent().unwrap())
        .args(["--null", "--files-from", "-"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(&paths).unwrap();
    assert!(child.wait().unwrap().success());
    std::fs::remove_dir_all(headers).unwrap();
}

#[test]
fn runnable_trust_configuration() {
    let directory = PathBuf::from(std::env::var("TEST_TMPDIR").unwrap()).join("trust");
    std::fs::create_dir(&directory).unwrap();
    seed(&directory, &[("identity", env!("FIX_IDENTITY"))]);
    let metadata = value(
        &directory,
        &["plumbing", "create-blob", "--u64", "536870912"],
    );
    let reply = value(
        &directory,
        &["plumbing", "create-blob", "--string", "reply"],
    );
    let combination = value(
        &directory,
        &["plumbing", "create-tree", &metadata, "identity", &reply],
    );
    let application = value(
        &directory,
        &["plumbing", "create-application-thunk", &combination],
    );
    let config = directory.join("config");
    std::fs::create_dir_all(&config).unwrap();
    let request = |mode: &str, input: &str| {
        let mode = value(&directory, &["plumbing", "create-blob", "--string", mode]);
        value(
            &directory,
            &[
                "plumbing",
                "create-tree",
                &value(
                    &directory,
                    &["plumbing", "create-blob", "--u64", "536870912"],
                ),
                "evaluator",
                &mode,
                input,
            ],
        )
    };
    let schedule = |directory: &Path, request: &str, trust: Option<&Path>| {
        let mut command = command(directory, &["plumbing", "schedule", request]);
        command
            .env_remove("FIX_TRUST")
            .env("FIX_CONFIG_DIR", &config);
        if let Some(trust) = trust {
            command.env("FIX_TRUST", trust);
        }
        command.output().unwrap()
    };
    let think = request("think", &application);
    let denied = schedule(&directory, &think, None);
    assert!(!denied.status.success());
    std::fs::copy(trust_file(), config.join("trusted_compilers")).unwrap();
    let accepted = schedule(&directory, &think, None);
    assert!(
        accepted.status.success(),
        "{}",
        String::from_utf8_lossy(&accepted.stderr)
    );
    assert_eq!(claim(&directory, &text(accepted.stdout))[2], combination);
    let override_path = directory.join("override");
    std::fs::write(&override_path, "").unwrap();
    assert!(
        !schedule(&directory, &think, Some(&override_path))
            .status
            .success()
    );
    std::fs::write(&override_path, "invalid authority").unwrap();
    assert!(
        !schedule(&directory, &think, Some(&override_path))
            .status
            .success()
    );
    std::fs::remove_file(&override_path).unwrap();
    let missing = schedule(&directory, &think, Some(&override_path));
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("cannot read trust file"));
    let bare = value(
        &directory,
        &[
            "plumbing",
            "create-tree",
            &metadata,
            &compiler(&directory),
            &reply,
        ],
    );
    let bare = value(&directory, &["plumbing", "create-application-thunk", &bare]);
    assert!(
        !schedule(&directory, &request("think", &bare), None)
            .status
            .success()
    );
}

#[test]
fn values_persist_across_commands_and_archive_import() {
    let directory = PathBuf::from(std::env::var("TEST_TMPDIR").unwrap()).join("plumbing");
    std::fs::create_dir(&directory).unwrap();
    run(&directory, &["init"], b"", 0);
    let bytes = [7; 64];
    let blob = text(run(
        &directory,
        &["plumbing", "create-blob", "-"],
        &bytes,
        0,
    ));
    let root = value(
        &directory,
        &["-l", "saved", "plumbing", "create-tree", &blob, &blob],
    );
    assert_eq!(value(&directory, &["plumbing", "resolve", "saved"]), root);
    assert_eq!(
        value(&directory, &["plumbing", "read-tree", &root]),
        format!("{blob}\n{blob}")
    );
    let path = directory.join("values.tar");
    archive(&directory, &[&root], &path);
    let imported = directory.join("imported");
    std::fs::create_dir(&imported).unwrap();
    run(&imported, &["init"], b"", 0);
    run(&imported, &["import", path.to_str().unwrap()], b"", 0);
    assert_eq!(
        value(&imported, &["plumbing", "read-tree", &root]),
        format!("{blob}\n{blob}")
    );
    assert_eq!(
        run(&imported, &["plumbing", "read-blob", &blob], b"", 0),
        bytes
    );
}

#[test]
fn persistent_continuation() {
    let directory = PathBuf::from(std::env::var("TEST_TMPDIR").unwrap()).join("continuation");
    std::fs::create_dir(&directory).unwrap();
    run(&directory, &["init"], b"", 0);
    seed(&directory, &[("continuation", env!("FIX_CONTINUATION"))]);
    let program = value(&directory, &["plumbing", "resolve", "continuation"]);
    let resources = value(
        &directory,
        &["plumbing", "create-blob", "--u64", "2147483648"],
    );
    let mode = value(&directory, &["plumbing", "create-blob", "--u64", "0"]);
    let combination = value(
        &directory,
        &["plumbing", "create-tree", &resources, &program, &mode],
    );
    let application = value(
        &directory,
        &["plumbing", "create-application-thunk", &combination],
    );
    let request = think(&directory, &application);
    assert_eq!(request, think(&directory, &application));
    let fields = value(&directory, &["plumbing", "read-tree", &request]);
    let continuation = fields.lines().nth(1).unwrap();
    for reply in [41u64, 7] {
        let argument = value(
            &directory,
            &["plumbing", "create-blob", "--u64", &reply.to_string()],
        );
        let combination = value(
            &directory,
            &[
                "plumbing",
                "create-tree",
                &resources,
                continuation,
                &argument,
            ],
        );
        let application = value(
            &directory,
            &["plumbing", "create-application-thunk", &combination],
        );
        let result = think(&directory, &application);
        assert_eq!(
            value(&directory, &["plumbing", "read-blob", "--u64", &result]),
            (reply + 1).to_string()
        );
    }
    let mode = value(&directory, &["plumbing", "create-blob", "--u64", "3"]);
    let original = value(
        &directory,
        &["plumbing", "create-tree", &resources, &program, &mode],
    );
    let application = value(
        &directory,
        &["plumbing", "create-application-thunk", &original],
    );
    let request = think(&directory, &application);
    let fields = value(&directory, &["plumbing", "read-tree", &request]);
    let continuation = fields.lines().nth(1).unwrap();
    let argument = value(&directory, &["plumbing", "create-blob", "--u64", "0"]);
    let resumed = value(
        &directory,
        &[
            "plumbing",
            "create-tree",
            &resources,
            continuation,
            &argument,
        ],
    );
    let application = value(
        &directory,
        &["plumbing", "create-application-thunk", &resumed],
    );
    let tag = think(&directory, &application);
    let fields = value(&directory, &["plumbing", "read-tree", &tag]);
    assert_eq!(fields.lines().next().unwrap(), original);
}

fn has_claim(directory: &Path, operation: u64, input: &str) -> bool {
    let repo = fixrepository::Repository::open(directory.join(".fix").to_str().unwrap())
        .unwrap()
        .unsigned();
    let input = repo
        .lookup(&hex::decode(input).unwrap().try_into().unwrap())
        .unwrap();
    let operation = fixhandle::Blob::literal(&operation.to_le_bytes()).unwrap();
    !repo.claims(&[operation.into(), input]).unwrap().is_empty()
}

#[test]
fn spacetime_retains_small_results_without_advice() {
    let directory =
        PathBuf::from(std::env::var("TEST_TMPDIR").unwrap()).join("spacetime-retention");
    std::fs::create_dir(&directory).unwrap();
    seed(
        &directory,
        &[
            ("spacetime", env!("FIX_SPACETIME")),
            ("add", env!("FIX_ADDBLOB")),
        ],
    );
    let budget = value(
        &directory,
        &["plumbing", "create-blob", "--u64", "536870912"],
    );
    let answer = value(&directory, &["plumbing", "create-blob", "--u64", "42"]);
    let zero = value(&directory, &["plumbing", "create-blob", "--u64", "0"]);
    let target = value(
        &directory,
        &["plumbing", "create-tree", &budget, "add", &answer, &zero],
    );
    let application = value(
        &directory,
        &["plumbing", "create-application-thunk", &target],
    );
    let request = value(
        &directory,
        &["plumbing", "create-strict-encode", &application],
    );

    assert_eq!(
        {
            let mode = value(&directory, &["plumbing", "create-blob", "--string", "eval"]);
            let combination = value(
                &directory,
                &[
                    "plumbing",
                    "create-tree",
                    &budget,
                    "spacetime",
                    &mode,
                    &request,
                ],
            );
            let coupon = value(&directory, &["plumbing", "schedule", &combination]);
            claim(&directory, &coupon)[2].clone()
        },
        answer
    );
    assert!(has_claim(&directory, 2, &target));
    assert!(has_claim(&directory, 1, &request));
}
