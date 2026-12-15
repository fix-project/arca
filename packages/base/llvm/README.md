# LLVM

The current package wraps upstream Clang and LLD 23.1.6 with Flatware. It
builds for WALI with the X86 and WebAssembly backends. LLVM threads, plugins,
and backtraces are disabled. The cross-build uses WALI musl and compiler flags
that preserve the 64-bit WALI `long` ABI for rounding calls.

Clang defaults to running `cc1` in a separate process. Integrated `cc1`
traps on the assembly probe used by BusyBox's Kbuild.

The WALI sysroot groups C headers under one directory ref. Its `c++`
subdirectory has a separate ref, so a C compile can load the C headers
without fetching libc++. Public libc++ headers live together in `v1`.
Each immediate subdirectory of `v1` has its own ref, so including
`<algorithm>` can fetch `__algorithm` as a group. Libraries and tool
executables have individual file refs.

The command aliases are relative symlinks declared in `compute.fix`. The
same recipe declares the reference boundaries by path. In those paths,
`*` matches one component and a final `**` matches all descendants.
