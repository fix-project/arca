# Flatware implementation

Flatware is a freestanding WASIp1 adapter. It links standard command modules
with `wasm-merge`, retaining separate guest and adapter memories. The control
bridge copies guest buffers and catches the adapter's exit tag.

The WABT 1.0.42 translator supports legacy and modern Wasm exception handling.
Exception payloads use a 256-byte inline buffer.

The adapter uses the C Fix bindings directly. It reads and constructs descriptor
Trees using descriptor arrays and one scratch Memory. A borrowed descriptor
global holds the original combination; input parent and child indices locate preserved fields
after filesystem mutations. Names, metadata, directory entries, and file contents
load on demand. Output reuses unchanged descriptors and subtrees, rebuilding
only changed fields and their ancestors. WASI inode numbers are unique within
an invocation; they are assigned as nodes are discovered and are not serialized.
File, directory, and stream contents can be Thunks. Flatware evaluates a Thunk
when an operation needs its result. The application's memory budget also
covers the captured continuation.
Descriptor metadata contains device, filetype, link count, size, atime, mtime,
ctime, and mode, in that order. Filetype is one byte. The other fields are
eight-byte little-endian integers. Mode stores the low twelve Unix permission
and special bits. Filesystem operations and WASIp1 bindings are implemented in C.
Reads preserve access time; explicit timestamp-setting operations can change it.

The adapter allocates its buffers with upstream dlmalloc 2.8.6. Its MORECORE hook
grows only the adapter memory in whole Wasm pages. The allocator does not use OS
services or manage the guest heap. Allocation failure traps.

Random bytes use the authors' MT19937-64 reference implementation, initialized
with the input's eight-byte little-endian seed. Each generated 64-bit word is
serialized little-endian. Partial words carry across calls, so request sizes do
not change the byte stream. Each invocation resets the generator and byte cursor.

`//tests/flatware:filesystem_test` covers filesystem mutations and capabilities, descriptor
flags, standard streams, reference PRNG outputs, and independent stream chunking.
Integration tests in `//tests/flatware` exercise the adapter and Rust WASIp1 standard
library programs in the VM, checking status, output, and returned files.

## Host files

`fix flatware import PATH [NAME]` snapshots a file, directory, or symlink as a
descriptor named NAME (default: the input basename). Directory entries are
sorted by name and `.fix` entries are skipped. Device, link count, and all
three timestamps are normalized to zero, one, and zero; a directory's size is
its entry count. `fix flatware export DESCRIPTOR PATH` writes a descriptor to a
new PATH. Import preserves permission bits, and export restores them on files
and directories. Both commands use the native library
`//flatware:tree`, which the bootstrap seed tool also uses to build `/toolchain`.

## WALI commands

Install `//programs/wali:install` to run WALI or WASI commands from a mounted
filesystem. The first argument names the adapter, conventionally `wali`. It
resolves the executable in `argv[1]` and passes `argv[1..]` as the guest
argument vector. Absolute paths select the longest matching mount prefix. Relative
paths start at the `.` mount, or at `/` when there is no `.` mount. File stats
and ranged reads preserve deferred contents.

The adapter evaluates ready processes as independent Fix applications. Fork
resumes a Fix continuation in the parent and the child. Wait and blocking
pipe reads suspend until their dependencies are ready. Each attempt records
observations and writes. The adapter validates them before committing changes
and retries a conflict from the last accepted continuation.

`/bin/ld.wasm` resolves imports in `/lib` before compiling an executable.
The base filesystem supplies `wali` and `wasi_snapshot_preview1` libraries.
The compiler closure is the third field of the callable and must match the
current Runnable's author. The Fix bootstrap also uses prebound command
modules.

The adapter supports statically linked commands, file-backed redirection,
and pipes. The invocation supplies the mounts. Guest mount changes and
shared writable mappings are outside this profile.

A character device with device number 240:0 is a log. Each write to it
emits its bytes as one `fix::log` advice, which the CLI prints on stderr.
Reads return end-of-file. The base filesystem provides it at `/proc/fix/log`.
A process whose attempt is retried emits its writes again.

WALI `ioctl(FIONBIO)` changes the shared open-file status flags, so aliases
created with `dup` see the same nonblocking state. `FIOCLEX` and `FIONCLEX`
set and clear close-on-exec for the selected descriptor. Other requests on
valid descriptors return `ENOTTY`.

WALI `stat` reports the stored permission bits. `chmod` and `fchmod` update
the mode and change time on writable filesystem nodes. New files and directories
use the requested mode filtered through the process umask, initially 022.
WALI guests run as UID 0. Executing a regular file requires at least one
execute bit. Descriptor rights and read-only mounts still constrain access.

The personality records each committed child exit. The WALI library
delivers pending `SIGCHLD` at continuation boundaries and when a process
unblocks the signal. It invokes a one-argument handler through the guest's
Wasm function table. A blocked read, poll, or wait can wake for delivery.
`wait4` reaps the child independently of signal delivery.
`rt_sigaction` supports default dispositions and these `SIGCHLD` handlers.
Other handlers, explicit `SIG_IGN`, `SA_NOCLDWAIT`, and `tkill` return
`ENOSYS`. `rt_sigsuspend` waits with the given mask until a signal is
delivered, then returns `EINTR`. `kill` handles signal 0 and `SIGKILL`;
other signals return `ENOSYS`. The WALI library exports the pinned
libc syscall table with generated `ENOSYS` stubs for unimplemented calls.
