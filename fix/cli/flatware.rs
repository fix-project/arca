use crate::{Blob, Client, Expressions, Global, Options, Result, Tree, Value, application_limit};
use clap::{Args, Subcommand};
use fix::ValueType;
use fixcli::{
    commands,
    shell::{Reference, Thunk},
};
use std::{
    ffi::OsString,
    io::{self, IsTerminal, Read, Write},
    os::unix::ffi::OsStrExt,
    path::PathBuf,
};

#[derive(Subcommand)]
pub(crate) enum Command {
    /// Add a host file or directory as a Flatware descriptor.
    #[command(alias = "import")]
    Add {
        path: PathBuf,
        name: Option<String>,
        /// Store regular-file contents as Blob Refs.
        #[arg(long)]
        file_refs: bool,
        /// Assign regular files this octal mode and directories 0755.
        #[arg(long, value_parser = parse_file_mode)]
        file_mode: Option<u32>,
    },
    /// Run a UNIX command from the Flatware filesystem.
    Run(Run),
    /// Write a Flatware descriptor to a new host path.
    Export { expression: String, path: PathBuf },
}

#[derive(Args)]
pub(crate) struct Run {
    /// Set argv[0] for the command.
    #[arg(long)]
    argv0: Option<OsString>,
    /// Application memory limit. K, M, and G use powers of 1024.
    #[arg(long, default_value = "512M", value_parser = application_limit)]
    limit: u64,
    /// Mount a directory as NAME=VALUE, where VALUE is a label, name, or Fix expression.
    #[arg(long, value_parser = assignment)]
    mount: Vec<(String, String)>,
    /// Supply a guest environment variable as NAME=VALUE.
    #[arg(long = "env", value_parser = assignment)]
    environment: Vec<(String, String)>,
    /// Command and arguments.
    #[arg(last = true, required = true)]
    arguments: Vec<OsString>,
}

fn parse_file_mode(value: &str) -> std::result::Result<u32, &'static str> {
    u32::from_str_radix(value, 8)
        .ok()
        .filter(|&mode| mode <= 0o7777)
        .ok_or("expected octal permissions from 0000 through 7777")
}

fn assignment(value: &str) -> std::result::Result<(String, String), &'static str> {
    let (name, value) = value.split_once('=').ok_or("expected NAME=VALUE")?;
    if name.is_empty() {
        return Err("expected a nonempty name");
    }
    Ok((name.into(), value.into()))
}

impl Command {
    pub(crate) fn execute(
        self,
        global: &Global,
        options: Options,
        bindings: Vec<(String, String)>,
    ) -> Result<u8> {
        match self {
            Self::Add {
                path,
                name,
                file_refs,
                file_mode,
            } => {
                if !bindings.is_empty() {
                    return Err("this command takes no -b bindings".into());
                }
                commands::flatware_import(
                    &path,
                    name.as_deref(),
                    file_refs,
                    file_mode,
                    &global.label,
                    &options,
                )?;
                Ok(0)
            }
            Self::Run(run) => run.execute(global, options, bindings),
            Self::Export { expression, path } => {
                if global.label.is_some() {
                    return Err("-l labels an expression result".into());
                }
                let mut client = global.open(options)?;
                let mut expressions = Expressions::new(&mut client, bindings);
                let value = crate::one(&mut expressions, &expression)?;
                commands::flatware_export(&client.save(&value)?, &path)?;
                Ok(0)
            }
        }
    }
}

fn blob(bytes: &[u8]) -> Value {
    Blob::new(bytes).into()
}

fn stream(name: &[u8], bytes: &[u8]) -> Value {
    Tree::new(&[blob(name), Tree::default().into(), blob(bytes)]).into()
}

fn directory(name: &str, entries: Tree) -> Value {
    let stat = Tree::new(&[
        Blob::from(0u64).into(),
        Blob::from(3u8).into(),
        Blob::from(1u64).into(),
        Blob::from(entries.len() as u64).into(),
        Blob::from(0u64).into(),
        Blob::from(0u64).into(),
        Blob::from(0u64).into(),
        Blob::from(0o755u64).into(),
    ]);
    Tree::new(&[blob(name.as_bytes()), stat.into(), entries.into()]).into()
}

fn field(tree: &Tree, index: usize) -> Result<Value> {
    tree.get(index)?
        .ok_or_else(|| "invalid Flatware result".into())
}

fn mount(name: &str, source: Value) -> Result<Value> {
    let tree = Tree::try_from(backing(source)?)?;
    if matches!(tree.len(), 3 | 4) && Blob::try_from(backing(field(&tree, 0)?)?).is_ok() {
        if filetype(&tree)? != [3] {
            return Err(format!("mount {name:?} requires a directory").into());
        }
        let mut fields = vec![blob(name.as_bytes()), field(&tree, 1)?, field(&tree, 2)?];
        if tree.len() == 4 {
            let read_only = field(&tree, 3)?;
            if blob_bytes(read_only.clone())? != [1] {
                return Err(format!("invalid read-only flag for mount {name:?}").into());
            }
            fields.push(read_only);
        }
        Ok(Tree::new(&fields).into())
    } else {
        Ok(directory(name, tree))
    }
}

fn backing(mut value: Value) -> Result<Value> {
    loop {
        value = match value.value_type() {
            ValueType::Object => return Ok(value),
            ValueType::Ref => Reference::try_from(value)?
                .identification()
                .strict()
                .eval()?,
            ValueType::Thunk => Thunk::try_from(value)?.strict().eval()?,
            ValueType::Encode => value.eval()?,
        };
    }
}

fn blob_bytes(value: Value) -> Result<Vec<u8>> {
    let blob = Blob::try_from(backing(value)?)?;
    let mut bytes = vec![0; blob.len()];
    blob.read_exact(0, &mut bytes)?;
    Ok(bytes)
}

fn filetype(descriptor: &Tree) -> Result<Vec<u8>> {
    let stat = Tree::try_from(backing(field(descriptor, 1)?)?)?;
    blob_bytes(field(&stat, 1)?)
}

fn write_stream(descriptors: &Tree, index: usize, mut output: impl Write) -> Result<()> {
    let stream = Tree::try_from(field(descriptors, index)?)?;
    let contents = Blob::try_from(backing(field(&stream, 2)?)?)?;
    let mut buffer = [0; 8192];
    for offset in (0..contents.len()).step_by(buffer.len()) {
        let count = contents.read(offset, &mut buffer)?;
        output.write_all(&buffer[..count])?;
    }
    output.flush()?;
    Ok(())
}

struct Output {
    result: Value,
    descriptors: Tree,
    status: u32,
}

fn run_guest(
    client: &mut Client,
    limit: u64,
    args: &[Value],
    env: &[Value],
    mounts: &[Value],
) -> Result<Output> {
    let callable = client.label_value("wali")?;
    let result = Tree::new(&[
        Blob::from(limit).into(),
        callable,
        Tree::new(args).into(),
        Tree::new(env).into(),
        Tree::new(mounts).into(),
        Blob::from(0u64).into(),
        Blob::from(0u64).into(),
    ])
    .application()
    .strict()
    .eval()?;
    if let Some(message) = crate::result_diagnostic(&result) {
        return Err(message.into());
    }
    let pair = Tree::try_from(result.clone())?;
    let descriptors = Tree::try_from(field(&pair, 0)?)?;
    let status = Blob::try_from(field(&pair, 1)?)?;
    let mut bytes = [0; 4];
    if status.len() != bytes.len() {
        return Err("invalid Flatware exit status".into());
    }
    status.read_exact(0, &mut bytes)?;
    Ok(Output {
        result,
        descriptors,
        status: u32::from_le_bytes(bytes),
    })
}

pub(crate) fn run_in_filesystem(
    client: &mut Client,
    root: Value,
    working_directory: &[u8],
    command: &[&[u8]],
) -> Result<(u32, Value, Value)> {
    let args = std::iter::once(blob(b"wali"))
        .chain(command.iter().map(|arg| blob(arg)))
        .collect::<Vec<_>>();
    let env = [
        blob(b"PATH=/usr/bin:/bin"),
        blob(&[b"PWD=", working_directory].concat()),
    ];
    let mounts = [
        stream(b"stdin", b""),
        stream(b"stdout", b""),
        stream(b"stderr", b""),
        mount("/", root)?,
    ];
    let output = run_guest(client, 512 << 20, &args, &env, &mounts)?;
    let filesystem = field(&output.descriptors, 3)?;
    Ok((output.status, filesystem, output.result))
}

impl Run {
    fn execute(
        self,
        global: &Global,
        options: Options,
        bindings: Vec<(String, String)>,
    ) -> Result<u8> {
        let mut client: Client = global.open(options)?;
        let mut expressions = Expressions::new(&mut client, bindings);
        let mut stdin = Vec::new();
        if !io::stdin().is_terminal() {
            io::stdin().lock().read_to_end(&mut stdin)?;
        }
        let mut mounts = vec![
            stream(b"stdin", &stdin),
            stream(b"stdout", b""),
            stream(b"stderr", b""),
        ];
        for (name, source) in &self.mount {
            let value = crate::one(&mut expressions, source)?;
            if let Some(message) = crate::result_diagnostic(&value) {
                return Err(message.into());
            }
            mounts.push(mount(name, value)?);
        }
        if !self.mount.iter().any(|(name, _)| name == "/") {
            let system = client.label_value("system")?;
            mounts.push(mount("/", system)?);
        }
        let mut args = vec![blob(b"wali")];
        if let Some(argv0) = &self.argv0 {
            args.extend([
                blob(b"/bin/sh"),
                blob(b"-c"),
                blob(b"exec -a \"$0\" -- \"$@\""),
                blob(argv0.as_bytes()),
            ]);
        }
        args.extend(self.arguments.iter().map(|arg| blob(arg.as_bytes())));
        let mut env = self
            .environment
            .iter()
            .map(|(key, value)| blob(format!("{key}={value}").as_bytes()))
            .collect::<Vec<_>>();
        if !self.environment.iter().any(|(key, _)| key == "PATH") {
            env.push(blob(b"PATH=/usr/bin:/bin"));
        }
        let output = run_guest(&mut client, self.limit, &args, &env, &mounts)?;
        write_stream(&output.descriptors, 1, io::stdout().lock())?;
        write_stream(&output.descriptors, 2, common::progress::Stderr::default())?;
        if let Some(label) = &global.label {
            client.label(label, &output.result)?;
        }
        common::progress::println(format!("Flatware result {}", client.save(&output.result)?));
        Ok(output.status as u8)
    }
}
