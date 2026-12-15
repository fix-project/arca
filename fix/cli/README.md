# Fix CLI

The CLI uses the shared `fix` SDK (`fix/api`). Its `fixcli::Shell` implementation
provides one shell per Linux thread. Open it once with `Shell::open`; value
operations use it implicitly. Expressions use the SDK's typed values;
repository and process operations belong to the Linux implementation.

Use Fix expressions to construct values and compose computations. A bare
expression prints its canonical handle. `fix read EXPRESSION` writes a Blob
Object as raw bytes or a Tree Object as one canonical child handle per line.

```sh
fix '42u64'
fix read '("alpha" "beta")'
fix read '"hello\n"'
fix -l doubled '@script("double.fix" 21u64)'
fix '@compile("program.wasm")'
```

`fix plumbing` groups parser-free operations for bootstrap and scripts that
pass stored handles or labels. For example, `fix plumbing read-blob --u64 VALUE`
reads a stored integer as decimal. `fix plumbing repository` prints the
repository path. Use `fix plumbing --help` to list these commands. [Plumbing reference](../runtime/README.md)

`fix flatware add PATH [NAME]` stores a host file or directory as a Flatware
descriptor, preserving permissions. Use `--file-refs` to store regular-file contents by reference.
For staged package inputs, `--file-mode 0644` assigns that mode to regular files
and 0755 to directories.
`fix flatware export EXPR PATH` writes a descriptor to a new host path.

`fix flatware run -- COMMAND [ARG ...]` runs a command through the adapter
installed as `wali`. The CLI supplies the adapter name at `argv[0]` and the
guest command starts at `argv[1]`. The repository label `system` supplies `/` unless
you pass an explicit root mount. Use `--mount DEST=VALUE` to mount a directory. A value can be a
repository label, a Fix object name, or a Fix expression that produces a
directory descriptor or a Tree of directory entries. For example,
`--mount '/tmp=()'` mounts an empty directory and
`--mount '.=@file(".")'` snapshots and mounts the current directory.
The command forwards the guest's stdout and stderr and returns its exit status.

Use `fix flatware run --mount /=base -- ls /` to run against the base
filesystem. The default `PATH` is `/usr/bin:/bin`. Set variables with
`--env NAME=VALUE` and override the command's argv[0] with `--argv0 NAME`.
To run a shell command string, use `fix flatware run -- sh -c 'echo hello'`.
Input from a pipe is collected through EOF, and output is returned when the
command finishes. The adapter uses `/bin/ld.wasm` to resolve the program's
imports from `/lib`.

For WALI guests, `--env PWD=/path` selects the initial working directory
when that path resolves to a mounted directory.

A Fix script can call a Flatware runner in its shebang. Pass `$0` as the
stdin descriptor's contents and invoke the shell with `sh -s`. The shebang
is a shell comment, so the runner can read the entire script unchanged.
This script uses a `shell` binding for the installed `wali` callable.

```sh
#! *#($limit $shell ("wali" "sh" "-s") () (("stdin" () $0) ("stdout" () "") ("stderr" () "")) 0u64 0u64)
echo 'hello from Fix'
```

`fix label delete NAME` (also `fix label remove NAME`) deletes a local label
without removing its value or backing data. A missing label is an error.

`fix bootstrap SEED` creates a store at `$XDG_DATA_HOME/fix/bootstrap/.fix`
(default `~/.local/share/fix/bootstrap/.fix`), imports and signs
the seed's compiler, scheduler, and parser, and trusts the compiler. `fix init` creates an empty `.fix` repository with a `bootstrap`
file remote pointing to that store. Run `fix pull bootstrap` to fetch its label
refs, then `fix remote labels bootstrap` to list them or
`fix pull bootstrap compile compile` to create a local label. It needs no seed
archive; backing data for a selected program is copied from the bootstrap store
or an available file remote when the program is persisted locally. The seed's `compile` splits each
Wasm module into one C translation unit per 128 KiB by default.
A home repository is optional and works like any other repository.

`fix config` lists settings. Use `fix config KEY` to read one,
`fix config KEY VALUE` to set it, or `fix config --unset KEY` to clear it.
Reads combine user and repository settings; writes default to the current
repository. Use `--global` for user settings or `--local` to read only this
repository's settings. `fix bootstrap SEED` records the
canonical handles of the selected bootstrap programs. Bare names resolve in the active
repository. Command-line
options override settings for one invocation. `fix trust` manages trust and
signing identities in `$XDG_CONFIG_HOME/fix` (default `~/.config/fix`).
`FIX_CONFIG_DIR` overrides that directory; `XDG_DATA_HOME` selects the
bootstrap store's parent data directory. A home repository can be added as an
ordinary file remote. Run `fix pull` for all configured remotes, or `fix pull REMOTE` to
select one, then
`fix remote labels REMOTE` to list them. File remotes supply backing data for
canonical handles when those values are saved in a project.
`//bootstrap:seed` is the seed archive for build actions.
Bootstrap requires configured signing identities.

`fix repl` reads low-level Fix expressions and prints their canonical handles.
Each input uses the same syntax and imports as a command-line expression.
Use `:{` and `:}` on separate lines for multiline input, and `:quit` or EOF to exit.
Bindings are local to each input; `-b NAME=EXPRESSION` supplies bindings to all inputs.
The REPL uses one repository session and scheduler across requests.

A bare expression and `fix read` evaluate an outer Encode. For example,
`#(...)` constructs an application Thunk and `*#(...)` evaluates it.
`fix eval EXPRESSION` evaluates recursively, including Encodes inside Trees.
Use `fix eval '@script("build.fix")'` to evaluate a script from a file and
`fix eval -` to read a script from stdin. `fix parse FILE` prints the parsed
value's handle without evaluating it and accepts `-` for stdin.
`fix plumbing think VALUE` takes a single Think step on a stored Thunk.

With Runnable programs labelled `fib` and `add`, recursive Fibonacci evaluation is

```sh
fix '*#(536870912u64 @label("fib") 8u64 @label("add"))'
```

Handle operands, including `@handle`, accept an unambiguous hexadecimal prefix
with an optional two-digit type byte: `<prefix>[.<type>]`. For example,
`fix info ab12cd34.90` inspects the Ref named by that prefix. Exact labels take
precedence over prefixes. Omitting the type requires a unique full name;
Object and Ref forms of the same data are distinct matches. Abbreviations use
known object and shadow-label names without loading backing data. Expression
imports also search the bootstrap store and configured file sources.

The preprocessor runs on Linux. The parser runs in Fix. Imports are explicit:

| Form | Meaning |
| --- | --- |
| `@handle("HEX")` | Import a canonical name; Objects require locally admitted backing. |
| `@label("NAME")` | Resolve a repository label, including remote shadow labels such as `origin:program`, without retrieving data. |
| `@compile("PATH")` | Compile a Wasm file using the configured compiler and its default budgets. |
| `@file("PATH")` | Import a file's contents as a Blob, or a directory's contents as a Tree of Flatware child descriptors. |
| `@script("PATH" EXPR ... name=EXPR ...)` | Instantiate a script. |
| `@todo("REF" "URI" ...)` | Declare a pinned Ref and its acquisition hints. |
| `@todo("URI")` | Fetch an input and report its URI and canonical Ref name to stderr. |

Host paths are relative to the file containing them. This includes imports in
nested scripts and expressions passed to an imported script. CLI expressions
use the current directory. Git directory imports use normalized Flatware trees;
HTTP(S) imports produce Blobs. Git URIs use
`git://HOST/REPOSITORY#REVISION[:PATH]`.

Scripts use `name = expression` for private local bindings and end with a result
expression. Positional arguments `$0`, `$1`, ... belong to that script invocation
and must be supplied explicitly. The highest referenced position determines its
arity. Named arguments such as `$compiler` inherit through imports, with local
overrides:

```fix
flags = ("-O2" "-g")
@script("compute.fix" @file("main.c") compiler=$compiler flags=flags)
```

Argument expressions use the caller's scope. A child inherits named arguments,
but never its caller's positional arguments or private local variables.
Recursive imports and missing or excess positional arguments are errors.

`fix run FILE` and `@script("FILE" ...)` both accept a Fix script or a
file whose first line starts with `#!`. Fix uses the expression on that
line for a shebang invocation. In a shebang,
`$0` is a Blob containing the entire file, including the shebang. Use `*#(...)`
to apply an interpreter and choose its argument order explicitly.

```fix
#! *#($limit @label("python") $0 "fixed argument" $1)
```

Supply positional arguments as Fix expressions after the file name. A Fix
script receives them starting at `$0`. A shebang receives them starting at
`$1`. CLI bindings are available in both forms. Imports in a script or shebang
use the file's directory, and imports in CLI arguments use the current directory.
`fix run -` reads stdin and uses the current directory for relative imports.

`$limit` is the application budget in bytes supplied by `fix run --limit`
or an explicit `limit` binding to `@script`. It defaults to 512 MiB.
The global `--memory` option sets the VM budget in MiB.
If a script returns a conventional Fix error Tree or an unhandled
`Fix.error` effect, `fix run` prints the diagnostic to stderr and prints the
result handle to stdout as usual.
For other results, stderr can show a preview of inline UTF-8 text, labels,
and small Trees. A 1-, 2-, 4-, or 8-byte Blob is also shown as a little-endian signed
decimal and unsigned hexadecimal integer, even when it decodes as text.
Previews use Fix sigils for Refs, Thunks, and Encodes.

Named CLI arguments use `-b name=EXPRESSION`, for example:

```sh
fix -b answer='42u64' '$answer'
```

Use repeatable `--config KEY=VALUE` before the command to override settings for
one invocation. Run `fix config` to list the available keys and their saved
values. For example:

```sh
fix --config jobs=8 --config memory=2048 --config scheduler=serial eval '42u64'
fix --config profile=true --config summarize=true eval '42u64'
```

Place `-C DIR`, `-b NAME=EXPRESSION`, and `-l NAME` before the command too.
These settings apply only to the current invocation:

| Setting | Effect |
| --- | --- |
| `perf=PATH` | Write a guest call graph in Linux perf.data format. |
| `trace=PATH` | Write a scheduler and diagnostic trace in OTLP JSON Lines. |
| `telemetry=URL` | Send traces, logs, and runtime metrics to an OTLP HTTP receiver. |
| `join=true` | Use the settings of an existing repository session. |
| `remote.NAME.url=URL` | Add or override a remote. |
| `remote.NAME.scheduler=FIX_NAME` | Select a scheduler for a remote. |
| `identity=KEY` | Replace configured signing identities. Repeat to select several keys. |

Memory is in MiB. `jobs=auto` uses all available CPUs and `jobs=0` disables
local applications. Repository settings override user settings.
`FIX_JOBS` and `FIX_SCHEDULER` override saved settings for those two keys.
`--config` takes precedence over both. SSH workers use their own saved settings
and environment.

The library accesses storage directly. Evaluation publishes its input to the
repository and runs the embedded Fix kernel through Arca's VMM library. The
scheduler decides which coupons to reuse and persist. The supplied schedulers
persist final evaluation coupons. Hint also persists Apply and Eval coupons
whose input was explicitly marked with `fix::canonicalize` advice.

## Monitoring a repository

Run `fix top` in the repository before or during an evaluation. It refreshes
every two seconds. The CPU bar shows process CPU in green and its system CPU
portion in red (100% per core). The RAM bar shows used application credit in
green, unused reservations in yellow and runtime/store charges in red. Its
numeric label gives physical memory used and total.

The work table uses ● for running work, ○ for pending work and ⧖ for blocked work. MEM shows bytes
charged to the application. REQ shows its request while pending and its granted
reservation while running. A dash means there is no individual memory sample.
The scheduler row measures elapsed time from its first outstanding request
until it becomes idle. Its operation and reservation fields are blank.

OP uses E (Eval), A (Apply), L (Load), T (Think), F (Force) and S (Select).
NAME identifies the input and follows the `abbreviate` setting. Apply rows
include the callable label beside the reported title when available. The %
column shows completed work as a percentage.

Left and Right scroll horizontally. Enter opens the selected task's full handle,
callable, progress counts, parents and transfer details. Enter or Esc returns
to the list. Press `a`, `p` or `b` to cycle anonymous, pending or blocked work through
shown, dimmed and hidden. Tab switches tables, Home and End move to the first
and last row, and `q` quits.

Ordinary commands share the running repository runtime when their worker,
memory, scheduler, trust and remote settings match. The monitor observes the
running settings. When it starts first, it starts a runtime with the repository
defaults. The last client or network connection to disconnect shuts it down.

## Serving remote evaluations

Start a TCP server for the current repository with:

```sh
fix -C /path/to/repository --config jobs=4 serve --listen 127.0.0.1:9000
```

For SSH remotes, Fix starts the worker automatically on the remote machine.
Each initiating session generates an SSH creation ID. Repeating a creation request
with that ID joins the running repository session. A different creation ID cannot
start another runtime in the same repository. TCP connections always
join the server at their endpoint; SSH creation IDs do not constrain TCP joins.

A session owns one runtime and scheduler. Its creator selects CPU, memory,
scheduler, guest policy and capture settings. Automatic joins require matching
settings. `--config join=true` uses the running session's settings. A private
account socket and repository lock prevent duplicate runtimes. The session
stops when its last client and network connection close.

The remote URL supplies the repository path. See the
[two-machine setup](../remote/README.md#ssh-clone-and-distributed-evaluation)
for cloning, trust, and the distributed scheduler.

The server uses the usual scheduler, memory, remote, and signing
options, together with the repository's remotes and the user's trust settings.
It prints its bound address on stderr; port zero selects an available port.
All connections share one VM. The scheduler handles connections and evaluations;
I/O waits run on kernel threads without occupying evaluation workers. `jobs`
and `memory` configure the whole server. Transfers use the negotiated Fix protocol and
signed coupon certificates described in [remote runtimes](../remote/README.md).

## Progress

Use `--config summarize=true` for per-worker statistics on stderr.
Stdout carries Fix values and protocol data.

`fix --config trace=out.jsonl eval EXPRESSION` records scheduler spans and
Arca and Fix diagnostics in an OTLP JSON Lines file. Use
`--config telemetry=http://localhost:4318` to send traces, logs, and metrics
to an OTLP HTTP receiver. A bare URL uses `/v1/traces`, `/v1/logs`, and
`/v1/metrics`. An explicit trace path stays unchanged. A path ending in
`/v1/traces` uses sibling paths for logs and metrics. Other explicit paths
are the base for the log and metric paths. Metrics use the runtime statistics
reported by `fix top`. In a distributed run, only the configured runtime
connects to the endpoint. Workers report through their existing Fix
connections. Metrics use a stable repository identity and node location across
runtime sessions. The worker, CPU, and memory instruments group their related
measurements by state or mode.

To view a live capture, start `otel-tui --host 127.0.0.1` or
`otel-desktop-viewer`, then run Fix with
`--config telemetry=http://127.0.0.1:4318`. Both viewers list the service as
`fix`. The desktop viewer opens its web UI at `http://localhost:8000`.
To open a saved capture, use `otel-tui --from-json-file out.jsonl` or
run `otel-desktop-viewer import out.jsonl` with the desktop viewer running.

Captures contain scheduler task spans, with the same friendly titles as
`fix top`. Each task carries its full and abbreviated Fix names, hostname, operation,
progress, and available memory and transfer details. Work started by an
evaluation appears in child spans. Shared dependencies link to the existing
spans for their tasks. Queueing and placement changes appear as events on the
original evaluation span, which stays open until the result arrives.
Task events also record Arca function entry and newly issued advice. Advice
already known for the task appears in attributes under `fix.advice`. An
advised task links to the task that supplied its advice with an `advisor`
link. The scheduler
records command invocations and summarizes execution time across workers.
Use the CPU stack sampler for time spent in specific guest or adapter
functions.

Event times and operation durations are in nanoseconds. The
`schedule_timing` event reports preparation, queue wait, and elapsed time from
scheduler pickup to the caller receiving the result. Records with target
`fix.timing` summarize intervals between scheduler events.

Tracing is compiled in by default. Use Bazel's `--config=no-tracing` to build
without trace instrumentation. Live task status and trace recording operate
independently. Use `--config perf=out.perf.data` to sample CPU call stacks.

The expression parser returns a one-element Tree containing its parsed value.
Panic and trap responses are reported as parser errors, with the source and
parser name. The envelope lets expressions contain literal error-shaped values
without treating those values as parser failures. Runtime failures include the
operation, input name, and runtime diagnostic alongside their exit status.

`--config jobs=0` disables local application workers while retaining a local
scheduler thread. Hint, OnePass, and Distributed can delegate evaluation to a
configured execution remote. Parsing also uses the selected scheduler in this
mode. A local-only policy reports an error if it needs to run an application.

Labels and application titles name evaluation events. A new application title
starts a new named phase. The trace identifies the source and destination of
loads. Local repository reads and file remotes are attributed to the node
reading them.

`fix pull` evaluates the selected labels together as one Tree, allowing the
scheduler to share and run dependencies concurrently. Label snapshots and
backing data use proposal/accept exchanges, so stored snapshots and existing
data need not be retransmitted.

With `--config summarize=true`, the final per-node table reports applications, collector calls, CPU time, peak
worker count / available workers, peak queue length (`Qmax`), peak allocated VM
memory / VM capacity, and bytes sent and received. Units appear once in each column header; every row
uses that column's unit. CPU time is measured across the worker process's
threads, including its VM and host I/O work. Memory is the VM allocator's allocation,
not process RSS; its peak is the allocator's high-water mark. Transport counters
include protocol and status traffic. Counters accumulate from the first runtime
sample; memory peaks cover the VM lifetime. A long-running server retains its
runtime peaks across requests.

`fix pull [REMOTE [SOURCE [DESTINATION]]]` and
`fix push REMOTE [SOURCE [DESTINATION]]` realize labels using the selected
scheduler. Both default to `shallow`. Existing Refs are preserved, Objects
become Refs, and Thunks use a shallow Encode. A shallow pull of an Object or
Ref does not fetch its backing.
`strict` yields an Object. `exact` preserves the original value and loads
its backing without evaluating it. Configure defaults with `pull.mode` and
`push.mode`, locally or with `fix config --global`. See
[remote labels and transfer modes](../remote/README.md#remote-refs).

`fix info VALUE` analyzes a canonical name or label without evaluating it or
retrieving remote data. It reports representation, declared type and size,
comparability, local backing, matching labels, acquisition metadata, Tag
certificates and fields, Tags that directly mention the value, and recognized
coupon claims about it. Coupons identify their
operation, input, and result; Runnable certificates are distinguished from other
Tags. Object and Ref forms of a subject match. Inspection reports signature
status and verifies inspected Tag data without granting execution authority or
fetching unavailable data. Handle references use friendly display names by default;
the top-level `Name:` line always contains the complete canonical handle. The
override `--config abbreviate=false` selects full handles in info reports and progress output.
