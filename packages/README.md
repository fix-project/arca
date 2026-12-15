# Fix packages

A package's `compute.fix` takes one positional input Tree and returns its
installed filesystem entries. The input Tree contains `(name value)` pairs.
The caller supplies every dependency it uses, including `base`. The Bazel
launcher for base supplies inputs in declaration order within `deps`, `programs`,
`data`, `directories`, and `values`, in that order. A Fix caller can supply
the same Tree directly. A Bazel directory input specifies how to store regular-file
contents and which octal mode to publish, for example `["refs", "0755"]` for
a directory of commands.

`base` seeds the Flatware root with BusyBox, the Flatware loader and
libraries, Clang, LLD, LLVM archive utilities, and GNU Make. The `//bootstrap:seed` archive seeds Fix
itself. `bazel run //bootstrap:install` installs that seed in the bootstrap
store. In a new repository, run `fix init` and `fix pull bootstrap`.
Build `//packages/base:base` to produce `base.tar`. From that repository,
install the archive with `fix import /path/to/base.tar` or
`bazel run //packages/base:install`. The archive labels the base filesystem
`base`. Its WALI commands are stored as Wasm modules and linked against the
mounted libraries when the adapter launches them.
To run commands against `base` without installing `system`, install the
adapter with `bazel run //programs/wali:install`.

Run `bazel run //packages:install` from that repository. It runs the base,
filesystem merger, package output, and WALI adapter install targets, then runs
`system.fix`. If those dependencies are already installed, you can run the
recipe directly with `fix -l system run /path/to/arca/packages/system.fix`.
The recipe records the pinned source Todos and labels a read-only overlay of
the package fragments `system`. Directory lookups combine the corresponding
directories on demand. For conflicting files, the first package in the overlay
wins. Source fetching and compilation stay deferred.

```sh
fix flatware run --mount /=system -- ls /
```

Each package chooses its install paths relative to the filesystem root and
whether to store each output's contents as an Object or a Ref. For example, an
optional command can install a file at `usr/bin/tool` with a Blob Ref.

The LLVM recipe declares command aliases as relative symlinks in Fix. It
uses `fs-package` to store sysroot groups as refs.

Use directory entries with deferred contents to make a package's output
paths available before its build. Pass pinned sources as
`@todo("REF" "URI")` inputs so the build can fetch them when it needs them.

`flatware-shell.fix` takes `fs-package`, `wali`, a memory limit, argv,
the environment, the Flatware descriptors, and the output declarations.
Recipes supply the shell script as stdin and include an empty `/out` mount.
A mount descriptor can end in `1u8` to make its directory read-only.
Shell scripts sequence commands and return a nonzero status on failure.
`fs-package` checks that status and reports the shell's stderr before any
output can be used.

Output declarations are `(path storage)` or `(path storage permissions)`
records. Paths are relative to `/out`, and storage is `object` or `ref`.
A path ending in `/` declares a directory. Permissions default to 0755 for
directories and 0644 for files. An executable can declare `493u64` (0755) so
its mode is available before the package builds. All declared outputs share
the same deferred build application.

Bazel supplies the base archive and host-built bootstrap inputs. Other
package recipes and system composition run directly through Fix. Supply the
base fragment to the shell adapter as a mount when a recipe needs its tools.
The shared build environment gives package tools 32 job slots. Fix's `jobs`
setting controls how many workers execute that work.

`fix flatware run -- TOOL …` mounts `system` at `/` and finds the installed
programs on `PATH`. Mounting the system leaves its deferred outputs intact.

`system.fix` includes CMake, FFmpeg, GNU Hello, and [TeX](text/tex/README.md).
Each recipe uses the base tools and pins its upstream source. GNU Hello is a
small example that builds on first use. On a cold cache, Fix also compiles the
shared LLVM tools for execution.

GNU Hello, TeX and FFmpeg carry their WALI build settings in each package's
`configuration/` directory. Their builds consume these files directly. When
porting a new upstream version or changing the target toolchain, regenerate
the settings in Fix and inspect the resulting files. For example, from the
repository root with the base packages installed:

```sh
fix -l hello-config run packages/text/hello/configure.fix
fix flatware export '@label("hello-config")' hello-config
diff -ru packages/text/hello/configuration hello-config
```

```sh
fix flatware run -- hello
```

The first invocation of CMake, FFmpeg, or TeX builds the package. Use a larger
VM for those builds.

```sh
fix --config memory=262144 --config jobs=8 flatware run --limit 1G -- ffmpeg -version
```
