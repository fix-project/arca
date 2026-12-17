mod flatware;
mod repl;
mod top;
mod tui;

use clap::{Args, CommandFactory, Parser, Subcommand};
use fix::FailureKind;
use fixcli::{
    Options, Shell as Client, commands,
    configuration::{self, ConfigCommand, Overrides, RemoteCommand, TrustCommand},
    expressions::{Expressions, Value, is_binding_name},
    shell::{Blob, Object, Tree},
};
use std::{
    collections::BTreeMap,
    env,
    io::Write,
    path::{Path, PathBuf},
    process::ExitCode,
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// Evaluates Fix expressions and manages Fix repositories.
///
/// With no command, parses EXPRESSION, evaluates its imports, and prints the
/// resulting handle. Expression imports are @handle, @label, @file, @compile,
/// @script and @todo.
#[derive(Parser)]
#[command(name = "fix", subcommand_value_name = "COMMAND")]
struct Cli {
    #[command(flatten)]
    global: Global,
    #[command(subcommand)]
    command: Option<Command>,
    /// A Fix expression.
    expression: Option<String>,
}

#[derive(Args)]
#[command(next_help_heading = "Invocation options")]
struct Global {
    /// Change to DIR first (repeatable).
    #[arg(short = 'C', value_name = "DIR")]
    directories: Vec<PathBuf>,
    /// Label the result.
    #[arg(short, long, value_name = "NAME")]
    label: Option<String>,
    /// Bind NAME to the value of EXPRESSION (repeatable).
    #[arg(short, long = "bind", value_name = "NAME=EXPRESSION", value_parser = binding)]
    bindings: Vec<(String, String)>,
    /// Override a setting before the command (repeatable).
    #[arg(long = "config", value_name = "KEY=VALUE", value_parser = configuration::override_argument)]
    settings: Vec<(String, String)>,
    #[arg(skip)]
    profile: bool,
}

#[derive(Subcommand)]
enum Command {
    #[command(hide = true)]
    Worker { lock_fd: i32, listen_fd: i32 },

    /// Monitor cluster load and live work in this repository.
    Top,
    /// Browse repository labels and objects in an interactive terminal.
    ///
    /// Press ? for keys. Evaluation and backing acquisition require explicit actions.
    Tui {
        /// Evaluate a Fix expression and open its result.
        expression: Option<String>,
    },
    /// Create an empty repository in the current directory.
    Init,
    /// Install a bootstrap seed and default programs in the user Fix store.
    Bootstrap { seed: PathBuf },
    /// Serve remote evaluation requests from this repository over TCP.
    Serve {
        /// TCP address to bind (for example, 127.0.0.1:9000).
        #[arg(long, value_name = "HOST:PORT", required_unless_present = "stdio")]
        listen: Option<String>,
        /// Speak the Fix protocol over standard input and output (for SSH).
        #[arg(long, conflicts_with = "listen", hide = true)]
        stdio: bool,
        #[arg(long, requires = "stdio", value_parser = session_id, hide = true)]
        session_id: Option<[u8; 16]>,
    },
    /// Read and evaluate low-level Fix expressions interactively.
    Repl,
    /// List or configure repository remotes.
    #[command(subcommand)]
    Remote(RemoteCommand),
    /// Read or edit user or repository settings.
    Config {
        /// Use user configuration rather than this repository's configuration.
        #[arg(long, conflicts_with = "local")]
        global: bool,
        /// Use this repository's configuration.
        #[arg(long)]
        local: bool,
        /// Clear a setting at the selected scope.
        #[arg(long, value_name = "KEY", conflicts_with = "arguments")]
        unset: Option<String>,
        /// KEY [VALUE]: read or set a setting.
        #[arg(num_args = 0..=2)]
        arguments: Vec<String>,
    },
    /// Create an empty repository with `origin` and fetch its refs.
    Clone { address: String, directory: PathBuf },
    /// Fetch and realize remote labels (all remotes by default).
    Pull {
        remote: Option<String>,
        #[arg(requires = "remote")]
        source: Option<String>,
        #[arg(requires = "source")]
        destination: Option<String>,
    },
    /// Realize local labels and publish them to an SSH or file remote.
    Push {
        remote: String,
        source: Option<String>,
        #[arg(requires = "source")]
        destination: Option<String>,
    },
    /// Manage trusted keys, compilers, and signing identities.
    #[command(subcommand)]
    Trust(TrustCommand),
    /// Evaluate an expression recursively (`-` reads a script from stdin).
    Eval { expression: String },
    /// Write a Blob's bytes or a Tree's child handles.
    Read { expression: String },
    /// Record or list where Todo values can be fetched.
    #[command(subcommand)]
    Todo(Todo),
    /// Parse a script (`-` for stdin) without evaluating it.
    Parse { file: String },
    /// Evaluate a Fix script or its shebang expression (`-` for stdin).
    Run {
        /// Value of $limit in the shebang. K, M, and G use powers of 1024 [default: 512M].
        #[arg(long, value_name = "SIZE", value_parser = application_limit)]
        limit: Option<u64>,
        file: String,
        /// Positional arguments as Fix expressions.
        #[arg(value_name = "ARG")]
        arguments: Vec<String>,
    },
    /// Write the objects reachable from expressions to an archive.
    Export {
        /// Export EXPRESSION's handle without its data.
        #[arg(long = "without-backing", value_name = "EXPRESSION")]
        without_backing: Vec<String>,
        expression: String,
        archive: PathBuf,
        /// More values to export.
        expressions: Vec<String>,
    },
    /// Write a Flatware tree to PATH.
    FlatwareExport { expression: String, path: PathBuf },
    /// Import, run, and export Flatware filesystem trees.
    #[command(subcommand)]
    Flatware(flatware::Command),
    #[command(flatten)]
    Storage(commands::StorageCommand),
}

#[derive(Subcommand)]
enum Todo {
    /// `add URI` imports a Todo for URI; `add EXPRESSION URI...` records URIs for a value.
    Add {
        #[arg(required = true, value_name = "ARGUMENT")]
        arguments: Vec<String>,
    },
    /// Print the URIs recorded for a value.
    List { expression: String },
}

fn binding(argument: &str) -> std::result::Result<(String, String), String> {
    let (name, expression) = argument.split_once('=').ok_or("expected NAME=EXPRESSION")?;
    if !name.starts_with(|ch: char| ch.is_ascii_alphabetic() || ch == '_') || !is_binding_name(name)
    {
        return Err(format!("invalid binding name {name:?}"));
    }
    Ok((name.into(), expression.into()))
}

fn session_id(text: &str) -> std::result::Result<[u8; 16], String> {
    let mut id = [0; 16];
    if text.len() != 32 || !text.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err("session ID must contain 32 hexadecimal digits".into());
    }
    for (byte, pair) in id.iter_mut().zip(text.as_bytes().as_chunks::<2>().0) {
        *byte = u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap();
    }
    Ok(id)
}

impl Global {
    fn settings(overrides: &Overrides) -> Result<BTreeMap<String, String>> {
        let environment = [
            ("jobs", env::var("FIX_JOBS").ok()),
            ("scheduler", env::var("FIX_SCHEDULER").ok()),
        ];
        configuration::settings_with(
            environment
                .iter()
                .filter_map(|(key, value)| value.as_deref().map(|value| (*key, value)))
                .chain(
                    overrides
                        .settings
                        .iter()
                        .map(|(key, value)| (key.as_str(), value.as_str())),
                ),
        )
    }

    fn options(
        overrides: Overrides,
        settings: &BTreeMap<String, String>,
        session_id: Option<[u8; 16]>,
    ) -> Result<Options> {
        Ok(Options {
            executable: env::current_exe()?,
            scheduler: settings["scheduler"].clone(),
            theory: settings
                .get("theory")
                .filter(|name| !name.is_empty())
                .cloned(),
            parser: settings["parser"].clone(),
            compiler: settings["compiler"].clone(),
            remotes: overrides.remotes,
            remote_schedulers: overrides.remote_schedulers,
            identities: overrides.identities,
            unsigned: env::var_os("FIX_UNSIGNED")
                .is_some_and(|value| value == "true" || value == "1"),
            jobs: configuration::jobs(&settings["jobs"])?,
            memory_mib: configuration::memory(&settings["memory"])?,
            session_id,
            join_session: overrides.join,
            trace_file: overrides.trace_file.map(std::path::absolute).transpose()?,
            telemetry: overrides.telemetry,
            trace_invocation: vmm::TRACING_ENABLED.then(trace_invocation),
            ..Options::default()
        })
    }

    fn open(&self, options: Options) -> Result<Client> {
        let mut client = Client::open(Path::new("."), options)?;
        client.set_profile(self.profile);
        Ok(client)
    }

    fn finish(&self, client: &mut Client, value: &Value) -> Result<u8> {
        if let Some(label) = &self.label {
            client.label(label, value)?;
        }
        let name = client.save(value)?;
        let mut stdout = std::io::stdout().lock();
        writeln!(stdout, "{name}")?;
        stdout.flush()?;
        Ok(0)
    }
}

/// Converts expression operands to persisted handle names.
fn handles(expressions: &mut Expressions, sources: &[String]) -> Result<Vec<String>> {
    if sources.is_empty() {
        return Ok(Vec::new());
    }
    let values = expressions.arguments(sources)?;
    values
        .iter()
        .map(|value| Ok(expressions.client.save(value)?))
        .collect()
}

fn one(expressions: &mut Expressions, source: &str) -> Result<Value> {
    Ok(expressions.arguments(&[source.to_owned()])?.remove(0))
}

fn stdin_script(expressions: &mut Expressions) -> Result<Value> {
    let source = std::io::read_to_string(std::io::stdin())?;
    Ok(expressions.parse(&source, &env::current_dir()?)?)
}

fn application_limit(text: &str) -> std::result::Result<u64, &'static str> {
    let shift = match text.as_bytes().last() {
        Some(b'K' | b'k') => 10,
        Some(b'M' | b'm') => 20,
        Some(b'G' | b'g') => 30,
        _ => 0,
    };
    let digits = if shift == 0 {
        text
    } else {
        &text[..text.len() - 1]
    };
    digits
        .parse::<u64>()
        .ok()
        .and_then(|value| value.checked_mul(1 << shift))
        .filter(|value| *value > 0)
        .ok_or("expected a positive byte count, optionally followed by K, M, or G")
}

fn result_pair(value: &Value) -> Option<(Value, Value)> {
    let tree = Tree::try_from(value).ok()?;
    if tree.len() != 2 || tree.is_tag() {
        return None;
    }
    Some((tree.get(0).ok()??, tree.get(1).ok()??))
}

fn check_continuation(value: &Value) -> Option<()> {
    let tree = Tree::try_from(value).ok()?;
    if !tree.is_tag() || tree.len() != 3 {
        return None;
    }
    let author = Tree::try_from(tree.get(0).ok()??).ok()?;
    if author.is_tag() || !author.is_empty() {
        return None;
    }
    let marker = tree.get(2).ok()??;
    marker
        .equals(&Blob::new(b"Continuation").into_value())
        .ok()?
        .then_some(())
}

fn result_diagnostic(value: &Value) -> Option<String> {
    let (first, second) = result_pair(value)?;
    let (marker, detail, effect) = if let Some((marker, detail)) = result_pair(&first) {
        check_continuation(&second)?;
        (marker, detail, true)
    } else {
        (first, second, false)
    };
    let marker = Blob::try_from(marker).ok()?;
    let mut bytes = [0; 16];
    let marker_bytes = bytes.get_mut(..marker.len())?;
    marker.read_exact(0, marker_bytes).ok()?;
    let kind = FailureKind::from_marker(marker_bytes)?;
    if effect && !matches!(kind, FailureKind::Error) {
        return None;
    }
    let detail = Blob::try_from(detail).ok()?.to_vec().ok()?;
    kind.decode(&detail).map(|failure| failure.to_string())
}

fn trace_invocation() -> String {
    let mut title = String::from("fix");
    let mut args = env::args_os().skip(1);
    let mut options = true;
    while let Some(arg) = args.next() {
        let arg = arg.to_string_lossy();
        if options && arg == "--config" {
            args.next();
            continue;
        }
        if options && arg.starts_with("--config=") {
            continue;
        }
        options &= arg != "--";
        title.push(' ');
        if !arg.is_empty()
            && arg
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_./:=+@".contains(&b))
        {
            title.push_str(&arg);
        } else {
            use std::fmt::Write;
            write!(title, "{arg:?}").unwrap();
        }
    }
    title
}

fn run() -> Result<u8> {
    let Cli {
        mut global,
        command,
        expression,
    } = Cli::parse();
    if let Some(Command::Worker { lock_fd, listen_fd }) = command {
        let kernel = std::sync::Arc::from(&include_bytes!(env!("FIX_KERNEL"))[..]);
        return Ok(unsafe { vmm::service::run_owner(kernel, lock_fd, listen_fd) }?);
    }
    for directory in &global.directories {
        env::set_current_dir(directory)?;
    }
    let has_overrides = !global.settings.is_empty();
    let overrides = Overrides::parse(std::mem::take(&mut global.settings))?;
    let settings = if matches!(&command, Some(Command::Config { .. })) {
        if has_overrides {
            return Err("use the config command to manage saved settings".into());
        }
        BTreeMap::new()
    } else {
        let settings = Global::settings(&overrides)?;
        global.profile = settings["profile"].parse()?;
        common::progress::summarize(settings["summarize"].parse()?);
        common::progress::abbreviate(settings["abbreviate"].parse()?);
        settings
    };
    let perf = overrides
        .perf
        .as_ref()
        .map(fixcli::PerfCapture::start)
        .transpose()?;
    let evaluation = matches!(
        &command,
        Some(
            Command::Eval { .. }
                | Command::Run { .. }
                | Command::Read { .. }
                | Command::Storage(commands::StorageCommand::Plumbing(
                    commands::Plumbing::Think(_)
                ))
                | Command::Flatware(flatware::Command::Run(_))
        )
    ) || command.is_none() && expression.is_some();
    let progress = evaluation.then(common::progress::Progress::advised);
    let result = run_command(global, command, expression, overrides, &settings);
    drop(progress);
    if let Some(perf) = perf {
        perf.finish()?;
    }
    result
}

fn run_command(
    global: Global,
    command: Option<Command>,
    expression: Option<String>,
    overrides: Overrides,
    settings: &BTreeMap<String, String>,
) -> Result<u8> {
    let options = if matches!(&command, Some(Command::Config { .. })) {
        Options::default()
    } else {
        let session_id = match &command {
            Some(Command::Serve { session_id, .. }) => *session_id,
            _ => None,
        };
        Global::options(overrides, settings, session_id)?
    };
    let bindings = global.bindings.clone();
    let Some(command) = command else {
        let Some(expression) = expression else {
            Cli::command().print_help()?;
            return Ok(0);
        };
        let mut client = global.open(options)?;
        let mut expressions = Expressions::new(&mut client, bindings);
        let parsed = expressions.parse(&expression, &env::current_dir()?)?;
        let value = expressions.realize(parsed)?;
        return global.finish(&mut client, &value);
    };
    if !bindings.is_empty()
        && matches!(
            command,
            Command::Init
                | Command::Bootstrap { .. }
                | Command::Storage(_)
                | Command::Remote(_)
                | Command::Config { .. }
                | Command::Clone { .. }
                | Command::Pull { .. }
                | Command::Push { .. }
                | Command::Trust(_)
                | Command::Serve { .. }
                | Command::Flatware(flatware::Command::Add { .. })
        )
    {
        return Err("this command takes no -b bindings".into());
    }
    if global.label.is_some()
        && matches!(
            command,
            Command::Init
                | Command::Bootstrap { .. }
                | Command::Remote(_)
                | Command::Config { .. }
                | Command::Clone { .. }
                | Command::Pull { .. }
                | Command::Push { .. }
                | Command::Trust(_)
                | Command::Read { .. }
                | Command::Todo(_)
                | Command::Export { .. }
                | Command::Flatware(flatware::Command::Export { .. })
                | Command::FlatwareExport { .. }
                | Command::Repl
                | Command::Top
                | Command::Tui { .. }
                | Command::Serve { .. }
        )
    {
        return Err("-l labels an expression result".into());
    }
    match command {
        Command::Worker { .. } => unreachable!(),
        Command::Serve { listen, stdio, .. } => {
            global.open(options)?.serve(listen.as_deref(), stdio)?;
            Ok(0)
        }
        Command::Top => top::run(global.open(options)?),
        Command::Tui { expression } => tui::run(&global, options, expression.as_deref()),
        Command::Repl => repl::run(global.open(options)?, bindings),
        Command::Eval { expression } => {
            let mut client = global.open(options)?;
            let mut expressions = Expressions::new(&mut client, bindings);
            let input = if expression == "-" {
                stdin_script(&mut expressions)?
            } else {
                one(&mut expressions, &expression)?
            };
            global.finish(&mut client, &input.eval()?)
        }
        Command::Read { expression } => {
            let mut client = global.open(options)?;
            let mut expressions = Expressions::new(&mut client, bindings);
            let value = one(&mut expressions, &expression)?;
            let mut stdout = std::io::stdout().lock();
            let data_type = Object::try_from(&value)
                .map_err(fixcli::Error::from)?
                .data_type();
            match data_type {
                fix::DataType::Blob => {
                    let blob = Blob::try_from(value).map_err(fixcli::Error::from)?;
                    stdout.write_all(&blob.to_vec()?)?;
                }
                fix::DataType::Tree => {
                    for child in Tree::try_from(value).map_err(fixcli::Error::from)? {
                        writeln!(stdout, "{}", client.save(&child?)?)?;
                    }
                }
            }
            stdout.flush()?;
            Ok(0)
        }
        Command::Todo(todo) => {
            let mut client = global.open(options)?;
            match todo {
                Todo::Add { arguments } => match arguments.as_slice() {
                    [uri] => {
                        let value = client.todo_import(uri)?;
                        global.finish(&mut client, &value)
                    }
                    [source, uris @ ..] => {
                        let mut expressions = Expressions::new(&mut client, bindings);
                        let value = one(&mut expressions, source)?;
                        client.todo_add(&value, uris)?;
                        Ok(0)
                    }
                    [] => unreachable!(),
                },
                Todo::List { expression } => {
                    let mut expressions = Expressions::new(&mut client, bindings);
                    let value = one(&mut expressions, &expression)?;
                    let mut stdout = std::io::stdout().lock();
                    for uri in client.todo_list(&value)? {
                        stdout.write_all(&uri)?;
                        stdout.write_all(b"\n")?;
                    }
                    Ok(0)
                }
            }
        }
        Command::Parse { file } => {
            let mut client = global.open(options)?;
            let mut expressions = Expressions::new(&mut client, bindings);
            let parsed = if file == "-" {
                stdin_script(&mut expressions)?
            } else {
                expressions.parse_script(Path::new(&file))?
            };
            global.finish(&mut client, &parsed)
        }
        Command::Run {
            file,
            limit,
            arguments,
        } => {
            let mut client = global.open(options)?;
            let mut expressions = Expressions::new(&mut client, bindings);
            let path = (file != "-").then(|| Path::new(&file));
            let value = expressions.run_script(path, limit, &arguments)?;
            if let Some(message) = result_diagnostic(&value) {
                common::progress::println(message);
            } else if let Some(preview) = client.preview(&value) {
                common::progress::println(format!("result {preview}"));
            }
            global.finish(&mut client, &value)
        }
        Command::Export {
            without_backing,
            expression,
            archive,
            expressions: more,
        } => {
            let mut client = global.open(options.clone())?;
            let mut expressions = Expressions::new(&mut client, bindings);
            let excluded = handles(&mut expressions, &without_backing)?;
            let roots = handles(&mut expressions, &[[expression].as_slice(), &more].concat())?;
            commands::visit(&roots, &excluded, true, Some(&archive), &options)?;
            Ok(0)
        }
        Command::FlatwareExport { expression, path } => {
            flatware::Command::Export { expression, path }.execute(&global, options, bindings)
        }
        Command::Flatware(command) => command.execute(&global, options, bindings),
        Command::Remote(command) => {
            configuration::remote(command)?;
            Ok(0)
        }
        Command::Config {
            global,
            local,
            unset,
            arguments,
        } => {
            let command = match (unset, arguments.as_slice()) {
                (Some(key), _) => ConfigCommand::Unset { key },
                (None, []) => ConfigCommand::List,
                (None, [key]) => ConfigCommand::Get { key: key.clone() },
                (None, [key, value]) => ConfigCommand::Set {
                    key: key.clone(),
                    value: value.clone(),
                },
                _ => unreachable!(),
            };
            configuration::config(global, local, command)?;
            Ok(0)
        }
        Command::Clone { address, directory } => {
            let scheduler = options
                .remote_schedulers
                .iter()
                .find(|(remote, _)| remote == "origin")
                .map(|(_, name)| name.as_str());
            fixcli::remotes::clone(&address, &directory, scheduler)?;
            Ok(0)
        }
        Command::Pull {
            remote,
            source,
            destination,
        } => {
            fixcli::remotes::pull(
                &mut global.open(options)?,
                remote.as_deref(),
                source.as_deref(),
                destination.as_deref(),
                settings["pull.mode"].parse()?,
            )?;
            Ok(0)
        }
        Command::Push {
            remote,
            source,
            destination,
        } => {
            fixcli::remotes::push(
                &mut global.open(options)?,
                &remote,
                source.as_deref(),
                destination.as_deref(),
                settings["push.mode"].parse()?,
            )?;
            Ok(0)
        }
        Command::Trust(command) => {
            configuration::trust(command)?;
            Ok(0)
        }
        Command::Init => {
            commands::init()?;
            Ok(0)
        }
        Command::Bootstrap { seed } => {
            if !options.unsigned
                && options.identities.is_empty()
                && fixcertificates::linux::load()?.identities.is_empty()
            {
                return Err(
                    "configure an SSH signing identity first with 'fix trust add-agent'".into(),
                );
            }
            let seed = seed.canonicalize()?;
            let config = fixcertificates::linux::directory()?;
            let config = if config.is_absolute() {
                config
            } else {
                env::current_dir()?.join(config)
            };
            let bootstrap_repository = fixcli::bootstrap_store::repository()?;
            let directory = bootstrap_repository
                .parent()
                .ok_or("invalid bootstrap repository")?
                .to_owned();
            unsafe { env::set_var("FIX_CONFIG_DIR", config) };
            std::fs::create_dir_all(&directory)?;
            env::set_current_dir(&directory)?;
            match fixrepository::Repository::open(".fix") {
                Ok(_) => (),
                Err(fixrepository::RepositoryError::NotInitialized) => {
                    fixrepository::Repository::init(".fix")?;
                }
                Err(error) => return Err(error.into()),
            }
            commands::run(
                commands::StorageCommand::Import {
                    archive: seed,
                    sign: !options.unsigned,
                },
                None,
                options.clone(),
                global.profile,
            )?;
            let compiler = std::fs::read_to_string(".fix/trust")?;
            fixcertificates::linux::update("compiler", compiler.trim(), true)?;
            configuration::autoconfigure(&fixrepository::Repository::open(".fix")?)?;
            Ok(0)
        }
        Command::Storage(command) => Ok(commands::run(
            command,
            global.label,
            options,
            global.profile,
        )?),
    }
}

fn main() -> ExitCode {
    common::progress::enable();
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"))
        .target(env_logger::Target::Pipe(Box::new(
            common::progress::Stderr::default(),
        )))
        .init();
    match run() {
        Ok(status) => ExitCode::from(status),
        Err(error) => {
            common::progress::println(error.to_string());
            ExitCode::from(2)
        }
    }
}
