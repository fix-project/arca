# Documentation/code mismatches

- `docs/fix.md` and `docs/fix.wat`: `return_cc` exposes a request and its
  continuation as a pair.
- `docs/fix.md`: `get_cc` first returns its continuation `k`. Applying
  `[limit, k, v]` resumes the `get_cc` call, which returns `v`. The runtime
  does not mark which case occurred; the code that captures `k` and the code
  that applies it must agree on how to tell them apart.
- `docs/fix.md`: `eval` returns fully evaluated values directly. Raw Apply
  results can distinguish immediate return from implicit continuation capture.
- `docs/flatware.md`: CPIO directory images are not implemented.
- `docs/fix.wat`: the prototype also provides terminal `fix.exit`, with
  signature `(param i32)` and no result, for completing an invocation without
  unwinding. The Rust SDK uses it to return panic messages as an untagged Tree
  `[Blob("Rust.panic"), Blob(message)]`. Wasm traps return an untagged Tree
  `[Blob("Wasm.trap"), Blob(u32 trap_code in little-endian)]`.
- `docs/fix.wat`: `create_blob` takes the memory's contents. Afterwards the
  memory is detached and has size zero. The prototype also provides
  `create_blob_from_range`, with signature `(param $memory_index i32)
  (param $offset i32) (param $len i32) (result i32)`, which copies a byte
  range and leaves the memory unchanged.
- `docs/fix.md`: the prototype collector accepts at most 1,048,576
  witnesses per request. This bounds descriptor allocation without closing slots
  during an invocation.
- `docs/fix.md`: application metadata at combination index zero must contain an
  eight-byte little-endian memory budget. Unprivileged execution enforces the
  Fix Shell accounting contracts in `arca/kernel/MEMORY.md`, which distinguish
  structural quantities and justified bounds from unproved estimates. Coverage
  of all allocation paths is still incomplete. Admission errors
  are retryable and do not produce Apply coupons. Existing repositories must be
  cleared; the kernel certificate identity is unchanged.
- `docs/fix.md`: the Fix kernel links the coupon collector from the verified
  WebAssembly module. Scheduler combinations are
  `[memory_limit, scheduler, mode, input]`. A scheduler submits
  `[rule, lhs, rhs, witnesses]` to the kernel, which issues the coupon under
  the kernel author. Cached coupons from the standalone collector are ignored.
  A scheduler may also submit a straight-line certificate as `coupon_check`
  with two arguments: a Blob program and a Tree of inputs. The program is a
  sequence of unsigned 64-bit little-endian words. Each step is either
  `0, rule, lhs, rhs, count, coupon…` (`coupon_collect`) or `call, value`,
  where call 1, 2 or 3 is `storage_eval`, `storage_select` or
  `storage_canonicalize`. Operands below the input count name inputs; the
  rest name earlier steps' results. The kernel identifies each premise
  coupon's claim to form its witness, checks the steps in order, fails at the
  first failed step, and returns only the last step's result.
- `docs/fix.wat`: the prototype also provides `coordinate`, with signature
  `(param $name i32) (param $name_length i32) (param $arguments i32)
  (param $count i32) (param $status i32) (result i32)`. It passes a name and
  an array of handles to the scheduler host, writes an eight-byte status, and
  returns a handle. It traps unless the invocation is privileged and runs
  under a scheduler.
- `docs/fix.wat`: the prototype also provides `clock`, with signature
  `(result i64)`. It returns the host's time-stamp counter, which does not
  decrease, and traps unless the invocation is privileged.
- The scheduler SDK assumes the worker count and memory capacity reported by
  `worker_config` do not change during a scheduler instance's lifetime.


## WALI transactions

`wali` receives its own name at `argv[0]`. It loads the executable named by
`argv[1]` from the input filesystem and passes `argv[1..]` to that program.
It searches `PATH` for bare names and uses the same path and interpreter
resolution as WALI `execve`. The Flatware descriptor input
and final descriptor and exit-status result retain their existing
shapes. The Wasm loader resolves both `/lib/wali` and
`/lib/wasi_snapshot_preview1`. Standalone WASI Flatware can still run
directly as a Fix procedure.
The mounted WALI library runs inside the personality. The compiler bootstrap
uses the same WALI frontend and resolves its tools from the mounted filesystem.

Each process owns its direct children. The personality owns only the
process it spawns and orphans that reach it. Fork splits a Fix
continuation, exec replaces the child's pending application under the same
PID, and wait and blocked pipe reads suspend at Fix continuations.
New children remain deferred while their parent can continue. A wait,
blocked read, or poll that cannot return, or an explicit yield, evaluates
the parent's ready children as one Fix tree from the same snapshot. The
parent validates and commits each child transaction against its own view
with the personality's rules. It composes the accepted effects into its
own next transaction. When no child can run, the parent returns one poll
request with its own and its children's pipe watches and the earliest
deadline, and keeps the child continuations. The parent relays a child
request that needs state outside its scope and resumes the child with the
reply. A child's exit status, `SIGCHLD`, and reaping stay in the parent.
An exiting parent passes its live children up. PID 1 adopts them, as on
Linux. Children that PID 1 leaves behind go to the personality.

The personality grants PID 1 a range of PIDs. Each owner grants its
children disjoint ranges from its own and refills them on exhaustion.
A PID query or signal for a PID in a child's range goes to that child.
A PID in the owner's unallocated range does not exist. Any other PID goes
to the parent. A group signal follows the range of the group's leader, so
it misses a member that joined the group from outside that leader's
owner subtree.

A process inherits its parent's process group across fork and keeps it across
exec. The personality implements `getpgrp`, `getpgid`, `setpgid`, and
group selection in `wait4`. The prototype has one session. A borrowed vfork
child can join a group created by an earlier child in the same transaction.
During the borrowed frame, it can query its own group, its parent's group
and groups of preceding local children. Other PID queries return `ENOSYS`.
A parent records forks and group changes for its unpublished children in syscall order.
Other workers can observe those changes when the parent commits.

When several groups have runnable work, a group driver can evaluate its
members against a shared snapshot and continue a blocked member after a local
commit wakes it. The driver publishes its rounds when another group wakes.
The personality commits the groups in order of their first runnable member.
It validates the first round against the original snapshot. If an earlier
group committed, it evaluates any subsequent local wakeups against the
current state. A process group with one runnable member and no blocked
members can submit its application directly.

Eight four-stage pipelines on 12 workers took a median of 5.720 seconds
with a group per stage and 5.650 seconds with one driver. All 24 pipes
crossed group boundaries. With a group per pipeline, the medians were
5.760 and 5.685 seconds. Each median covers four interleaved warm runs.
Recording the 32 child group assignments locally removed 32 submissions
in both placements. The aligned groups completed up to three rounds in a
driver. The personality reevaluated 14 later rounds after earlier groups
committed.

WALI sleeps and timed polls use the personality's virtual clock. A committed
transaction publishes its local timestamp. When all live processes are
blocked, the personality advances to the earliest pending deadline. A process
that keeps running without publishing a new timestamp can delay that jump.
A pipe becoming ready or a handled child-exit signal can wake a waiter early.

An attempt records successful and unsuccessful filename lookups, file
accesses, directory listings, open-file descriptions, and pipes. Concurrent
edits to separate regular files can commit against the same directory.
Directory creation, directory moves, and explicit directory timestamp changes
still use whole-mount validation. A loader receiving a mutable library
directory may inspect any descendant, so that access also observes its
mount. The adapter validates observations
against the attempted snapshot before committing writes and process effects.
Rejected attempts retry from the last accepted boundary. Open-file
descriptions and pipes keep their identities across fork and exec.
Namespace edits let open descriptors follow renamed files. Unlinked
files retain their identity, and the adapter validates their backing
writes independently of the mount.
The working directory follows the same namespace edits across `execve`,
and exec preserves the program's supplied environment.
The personality assigns stable inode numbers. Each process has its own range
and proposes a number when it first needs to report one for a named file.
The personality records the assignment at the next transaction commit. If
two processes first observe the same file concurrently, the second retries
with the committed number. Observations of different files can both commit.
Rename moves the inode mapping, including observed descendants of a directory.
An open descriptor keeps its inode after unlink.
In an earlier CMake bootstrap trace, Make's writes to stdout invalidated
496 reads as it launched 32 compiler drivers. Once the drivers advanced
together, 31 of the 32 compiler transactions writing distinct object files
under `/build` had to retry. Before cooperative scheduling, building the same
32 targets with `make -j32` committed all 153 transactions on the first
attempt. The largest batch contained four process steps, and the 32 Clang
frontend executions ran one at a time.

With cooperative scheduling and whole-mount validation, Make's first blocking
wait released all 32 children. Clang frontends occupied all 12 workers.
The first compiler-driver batch incurred 31 inode-assignment conflicts. Four
later waves incurred 114 write conflicts on the shared build mount before
measurement stopped. In a paired four-target run, file-level validation took
21.29 seconds and whole-mount validation took 21.71 seconds. Both produced
byte-identical objects with three inode retries and three retries after
observations of the shared output directory.

Clang calls `fstat` on all three standard descriptors at startup. WALI reports
captured streams as character devices with stable inode metadata and zero
size, blocks, and timestamps. These stats are independent of captured writes.
Redirected regular files report their backing metadata. Standalone WASI
reports captured byte lengths.

A named Fix-native character device (file type 2) stores its Linux device
number in its contents as an eight-byte little-endian Blob. WALI reports
this value as `st_rdev` and the stat record's device field as `st_dev`.
Device 259 (major 1, minor 3) returns EOF and discards writes.
The first three preopens retain their existing stream contents.

A worker writing to captured stdout or stderr returns the bytes appended
during its transaction. The personality appends those bytes in commit order
when it accepts the transaction. A duplicate descriptor refers to the same
stream. A regular file or pipe used for redirection retains its own
transaction semantics.

A two-VM fork test transferred the signed checkpoint produced at the fork
to a second Fix repository using an exact TCP pull. An archive transfer
produced the same result. With the first worker stopped and its remote
removed, the second worker resumed the checkpoint and completed the
process tree with the expected exit status and stream contents. Under
automatic placement, the same fork fixture completed with 27 WALI resumes
on a remote worker and 71 on the coordinator. Before resuming on a worker
without the native frame, the scheduler acquires the checkpoint payload.

The adapter builds and runs GNU Hello with a cached LLVM toolchain. It also
builds the TeX source package, including the Plain TeX format. In a 256 GiB
VM the package build and test took 1,329 seconds with a 50.8 GiB peak,
including native compilation of the Wasm toolchain. TeX typeset a one-page
document and DVItype read its postamble and Computer Modern font. Before checkpoint
accounting tracked shared backing, a TeX source build exhausted admission
in a 256 GiB Fix VM after transferring about 232 GiB to continuation
storage. The kernel now charges each captured page or page table once and
returns its credit when the allocator frees it. A resumed invocation still
needs enough logical memory for its saved frame.

Completed implicit evaluations can still retain checkpoint backing for
the lifetime of the in-memory store. In a KVM run that returned the same
literal and issued no coupons, 128 suspensions left 18.6 MiB charged and
256 left 36.6 MiB charged after the guest exited. The store's deferred
checkpoint encoders still owned the native frames. A traced local GNU Hello
build with warmed tools created 6,158 implicit checkpoints. Each resumed
once from its native frame. No checkpoint payload was read or serialized,
including during persistence of the final result. The build took 41.92
seconds and produced the same Wasm binary as the uninstrumented build.

Serial CMake exhibited memory pressure even with no mount retries. It finished 106 C++ objects
before admission rejected the next 8 GiB application in a 128 GiB VM.
With libc++ headers grouped by implementation directory and commonly used
C headers grouped together, the serial build finished all 273 bootstrap C++
translation units and linked CMake in 981 seconds in the same VM size.
Peak allocator usage was 62 GiB. The resulting CMake ran a script with the
matching upstream Modules directory and wrote its version, 4.2.3, to a file.

CMake's `configure_file(COPYONLY)` passes under the adapter. CMake 4.2.3
also ran a raw WALI BusyBox command with `execute_process`, both with
file-backed standard streams and with captured stdout. The bundled libuv
resets signal dispositions before exec and uses `SIGCHLD` to observe
child exits. The personality queues the signal when it commits the exit.
The WALI library delivers it through the guest's Wasm function table when
the parent resumes, or when it unblocks a pending signal.

WALI handles signal 0 and SIGKILL at personality commit boundaries. A
terminating signal discards later speculative attempts before they can
publish writes, and `wait4` reports the Linux signal status. In a CMake
4.2.3 `execute_process(TIMEOUT ...)` check, the direct child was terminated
before it could write a delayed marker. CMake still reported that its
descendant lookup via `ps` could not open `/proc`.

Rebuild the base and the adapter together to use the same internal process
context and transaction formats.

## WALI toolchain cutover

Status on 24 November 2026. Building all three packages from upstream source
inside Fix remains incomplete.

### Flatware and Fix

- Flatware accepts WASIp1 and WALI on the same descriptor format. `/bin/ld.wasm`
  links Wasm imports from `/lib`, and the trusted compiler identified by the
  current Runnable compiles the result on demand. Flatware runs with
  ordinary application privileges. `fix flatware add`, `run`, and `export`
  are available. The CLI smoke tests ran raw WALI BusyBox
  through `/bin/sh -> busybox` and a raw WASIp1 fixture through the same startup
  path. The WASIp1 fixture checked preopens and Wasm exceptions.
- WALI supports the `vfork` path used by `posix_spawn` in one guest address
  space. General forks use Fix continuations. Child computations can run in
  parallel. Wait commits results deterministically and retries stale attempts.
  Inherited open-file offsets and status flags follow that commit order.
  The shared revision can also cause retries after disjoint changes.
  Terminating pipelines demand their producers through Fix and read pipe data
  in chunks. WALI `poll` and `ppoll` use this same model for pipe read
  readiness. Signal delivery, general streaming, and shared writable
  mappings remain open.
- Independent mounts and `PWD` work. Relative links within a mount work for
  open, lookup, and exec. A regression test reads lazy file contents after
  moving the file between directories. Absolute symlink traversal, overlay
  mounts and guest mount changes remain open. The
  package build environments mount a character device at `/dev/null`.
- Capture charges new metadata to the application. Its retained credit stays
  with the saved frame, invocation-only credit is released at exit, and
  read-only attachments reuse stored backing. Checkpoint serialization reuses
  immutable pages by content. Small stored records allocate a page only when
  they need mapping. The kernel pool for the in-memory store is separate.
  Storage and runtime tests cover sharing, replay, and deterministic names.
  Coverage of all allocations and bounded memory use on long builds remain
  open.

### Source builds and packaging

- **BusyBox 1.38.0.** Fix extracted the pinned source and built and ran
  `fixdep`. A subsequent run linked the Kconfig executable after the WALI
  `vfork` stack fix. The build-tools BusyBox needed `find -type` and related
  flags to enumerate the Kconfig source directories. WALI polling enables
  the source generator's `while read` loop. The packaged shell can preserve
  the output of successive external commands sharing one redirect. The
  unmodified Kconfig generator and configurator completed inside a 256 GiB
  Fix VM with a 256 MiB command budget. The full source build exhausted
  admission memory in a VM of the same size while regenerating applet build
  inputs. A 32 GiB run from saved Kconfig output rejected admission with
  31.8 GiB charged and 1.4 GiB allocated by the kernel's Buddy allocator.
  Continuation captures had transferred 30.0 GiB to retained charges.
  Implicit `fix_eval` and `call_cc` captures now check the temporary allowance
  and resume with the saved application budget. Explicit captures keep their
  backing charge with the returned continuation. A sequential resumption
  regression covers both implicit operations. BusyBox then ran 256 external
  commands in a 16 GiB VM that had previously rejected the same workload.
  The source-build probe passed applet input generation in 32 GiB. The
  loader then failed to resolve `wali::SYS_setsid` for `split-include`.
  Exec discarded the loader's error and tried to call the compiler's error
  result. The WALI library now exports the pinned libc's syscall table,
  with `ENOSYS` for unsupported calls. `/bin/ld.wasm` returns a Fix `Error`
  tag with the diagnostic, and the compiler passes that tag through.
  The same `split-include` executable now runs in Fix and writes the
  expected header with the build-tools BusyBox supplying `find`.
  The packaged bootstrap applets passed the WALI seed tests.
  The packaged BusyBox now extracts its pinned bzip2 archive, including
  GNU long-name entries, and runs the upstream directory-selection command.
  A source build stopped during `allnoconfig`. Kbuild redirected a
  diagnostic to `/dev/null` and later read it back into the version string
  because that build supplied a regular file at the path.
  With a null character device at `768906bd`, the pinned source passed
  `allnoconfig` and `oldconfig` and built in 276 seconds with warmed LLVM.
  The build tools supplied `bzip2`, `dd`, and `diff`. The target used the
  package configuration, ran a shell pipeline, and listed all 37 expected
  applets. Peak allocator usage was 32.6 GiB.
- **GNU Make 4.4.1.** BusyBox extracted the original pinned V7 tarball. With
  the shared config.site, the timestamp probe patch, and /bin/mkdir -p,
  configure and the executable build completed in 63.13 seconds with a
  peak of 9.7 GiB. The resulting Make reported version 4.4.1 and ran a shell
  recipe with a prerequisite. Installation and optional documentation
  were outside this run.
- **LLVM 23.1.6.** The host bootstrap produced WALI Clang and LLD from
  upstream. They compiled and linked a smoke program in Fix. Fix extracted
  the LLVM build inputs, and WALI Clang compiled the extracted `APInt.cpp`
  into a WebAssembly object with the expected symbols. The full LLVM source
  build inside Fix remains unverified. The earlier WASIp1 CMake ran a
  script and generated a
  minimal Ninja project, but its libuv subprocess stubs blocked LLVM's
  probes. Building LLVM inside Fix is a compatibility probe. The bootstrap
  builds the tools on the host and runs them in Fix.
- **CMake 4.2.3.** A serial WALI source build took 981 seconds and peaked
  at 62 GiB. The resulting CMake ran a shell subprocess, captured its
  output and exit status, and invoked Clang to compile a C object using
  standard headers. The WALI bootstrap executable ran a `cmake -P` script.
  Its bundled libuv opens process pipes with `ioctl(FIONBIO)`. Flatware
  implements that request using the shared open-file flags.
- **FFmpeg 5.1.10.** With grouped headers and warmed compiler tools, the
  WALI source build finished in 1,290 seconds in a 256 GiB VM. Peak
  allocator usage was 111.6 GiB. The resulting executable reported version
  5.1.10 and encoded a 0.1-second, 440 Hz tone at 44.1 kHz into 4,410
  signed PCM samples with 44 rising zero crossings. A 128 GiB run
  exhausted admission during compilation with no outstanding reservations.
  An instrumented 128 GiB run on the earlier runtime reached 1,467 source
  files. New physical backing charged at Clang captures totaled 74.4 GiB
  across 15,278 captures, of which 13,500 were implicit evaluations. The
  WALI personality accounted for 1.2 GiB across 11,068 captures. At the
  rejected admission, 89.8 GiB was charged to distinct physical backing
  and 29.1 GiB to retained accounting credits, including 23.8 GiB for
  promoted objects. The underlying allocator reported 93.4 GiB in use.
  A subsequent 128 GiB run at `f89ac42c` reached the final link in 831 seconds
  and peaked at 80.1 GiB. Make invoked the linker with seven missing
  `fftools/*.o` files. Its trace contained no corresponding compilations.
  The package returned a Fix error and produced no FFmpeg executable.
  A dry run on the configured tree listed all seven compile commands.
  In a smaller GNU Make build, a child wrote to a separate mount after
  Make cached 18 read-only source directories. Make subsequently listed
  entries under the wrong directories and reported success without producing
  any of seven requested objects. Omitting the child command built all seven.
  Linux built all seven with the child command included. With personality-assigned
  inodes, the same GNU Make binary on Fix built all seven, with the expected
  contents, in 5.69 seconds.
  With the inode fix at `ebebc523`, unmodified GNU Make built all seven
  missing objects. The trace recorded 1,790 distinct source paths. The 128 GiB run
  took 957 seconds with warmed LLVM tools and peaked at 81.6 GiB. Its
  17,528,057-byte Wasm executable matched the earlier 256 GiB build byte for byte.
  It reported version 5.1.10 and encoded the same 4,410-sample tone.
  FFmpeg 9.0.2 requires pthreads for its command-line pipeline workers.

The Flatware `base` archive includes host-cross-built BusyBox and LLVM.
Its GNU Make entry defers the in-Fix source build until the executable is
accessed. The base archive and the Fix bootstrap seed are separate build
outputs. Other packages use `compute.fix` to produce fragments that mount
at `/usr`.

WALI exposes three synthetic filesystem device numbers per mount for the
original files, the writable layer, and directories. A file can change
`(st_dev, st_ino)` on its first content or explicit metadata write. A mounted
filesystem keeps these identities across transaction commits. Exporting it
as a Flatware tree discards the identities, which are scoped to the WALI
run. Original inode numbers use a 63-bit hash of the starting path and mount,
so collisions are possible. Hard-link identity cannot be inferred from the
Flatware tree.
