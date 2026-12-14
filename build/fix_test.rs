//! Imports the bootstrap seed, adds test programs as Runnables, then runs a Fix script.

use runfiles::Runfiles;
use std::{
    env, fs,
    path::{Path, PathBuf},
    process::Command,
};

fn command(fix: &Path, args: &[&str]) -> std::process::Output {
    let scheduler = env::var("FIX_TEST_SCHEDULER").unwrap_or_else(|_| "scheduler".into());
    Command::new(fix)
        .args(["--config", &format!("scheduler={scheduler}")])
        .args(args)
        .env("FIX_UNSIGNED", "true")
        .env("FIX_JOBS", env::var("FIX_TEST_JOBS").unwrap())
        .env("FIX_TRUST", ".fix/trust")
        .env("FIX_CONFIG_DIR", env::current_dir().unwrap().join("config"))
        .env("XDG_DATA_HOME", env::current_dir().unwrap().join("data"))
        .env("FIX_PARSER", "fix-parser")
        .output()
        .unwrap()
}

fn call(fix: &Path, args: &[&str]) -> String {
    let output = command(fix, args);
    assert!(
        output.status.success(),
        "fix {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let runfiles = Runfiles::create()?;
    let locate = |name: &str| runfiles.rlocation(name).ok_or("missing test input");
    let fix = locate(&env::var("FIX_TEST_CLI")?)?;
    env::set_current_dir(env::var_os("TEST_TMPDIR").ok_or("missing test directory")?)?;
    call(&fix, &["init"]);
    for name in env::var("FIX_TEST_ARCHIVES")?.lines() {
        call(
            &fix,
            &["import", locate(name)?.to_str().ok_or("non-UTF-8 path")?],
        );
    }
    let mut seed = Command::new(locate(&env::var("FIX_TEST_SEED")?)?);
    seed.args(["add", "."]);
    let mut labels = Vec::new();
    for name in env::var("FIX_TEST_DATA")?.lines() {
        let path = locate(name)?;
        fs::copy(
            &path,
            PathBuf::from(path.file_name().ok_or("missing filename")?),
        )?;
        if fs::read(&path)?.starts_with(b"\x7fELF") {
            let label = path
                .file_stem()
                .ok_or("missing program name")?
                .to_str()
                .ok_or("invalid program name")?;
            seed.arg(format!("{label}={}", path.display()));
            labels.push(label.to_owned());
        }
    }
    assert!(seed.status()?.success(), "test seeding failed");
    let mut arguments = Vec::new();
    for label in labels {
        arguments.extend(["-b".into(), format!("{label}=@label(\"{label}\")")]);
    }
    let script = env::var("FIX_TEST_SCRIPT")?
        .replace('\\', "\\\\")
        .replace('"', "\\\"");
    arguments.extend(["eval".into(), format!("@script(\"{script}\")")]);
    let arguments: Vec<&str> = arguments.iter().map(String::as_str).collect();
    let evaluation = command(&fix, &arguments);
    let stderr = String::from_utf8_lossy(&evaluation.stderr);
    assert!(evaluation.status.success(), "fix eval failed: {stderr}");
    let expected_stderr = env::var("FIX_TEST_EXPECTED_STDERR")?;
    if !expected_stderr.is_empty() {
        assert_eq!(stderr, expected_stderr);
    }
    let handle = String::from_utf8(evaluation.stdout)?.trim().to_owned();
    let value = command(&fix, &["plumbing", "read-blob", &handle]);
    assert!(
        value.status.success(),
        "fix plumbing read-blob {handle} failed: {}",
        String::from_utf8_lossy(&value.stderr)
    );
    assert_eq!(hex::encode(value.stdout), env::var("FIX_TEST_EXPECTED")?);
    Ok(())
}
