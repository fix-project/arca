# Flatware system files

`/bin/ld.wasm` is a Fix procedure. Its link-only call takes an executable Blob
and the descriptor entries from `/lib`. It returns a one-element tree
containing the linked Wasm ref, a `Script` tag with the interpreter and its optional
argument, or an `Error` tag with a diagnostic. It resolves module names and
transitive dependencies from the library entries. Fix supplies imports from
`fix`.
Modules that only import from `fix` or have no imports pass through unchanged.
For WALI exec, the loader returns a compilation thunk in the replacement's
callable position.
The personality resolves script interpreters in the guest filesystem. A loader
failure exits the replacement with status 126, or 127 if its interpreter cannot
be found.

The package supplies `/lib/wali`, `/lib/wasi_snapshot_preview1`,
`/lib/flatware_vfork`, `/dev/null`, and the log device `/proc/fix/log`. The
WALI library exports the syscalls declared by the pinned WALI libc. Unsupported
syscalls return `ENOSYS`. `/bin/wasm-link` links explicitly named modules.
