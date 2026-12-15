# Bootstrap

The bootstrap cross-builds upstream Clang, LLD, and wasm2c for WALI on the
host. The host and guest use the same linker to bind those modules to the
WALI process library. The first native build uses Clang and LLD from the
pinned host LLVM release, with Clang resource headers and x86-64 musl headers.
A seeding tool writes the launcher, loader, and native tools into a repository.

| Target | What it does |
|---|---|
| `//bootstrap:stage0` | Stages WALI Clang, LLD, and wasm2c, the Wasm merger, and the native headers |
| `//bootstrap:stage1` | Links WALI tools with the normal process library and builds their native ELFs |
| `//bootstrap:seed_base` | Writes the initial repository with the compiled launcher, loader, and tools |
| `//bootstrap` (`:seed`) | Evaluates the startup requests in Fix and archives the resulting coupons |
| `//bootstrap:compilations` | Rebuilds the compiler inside Fix; its archive carries the compile coupon |
| `//bootstrap:stability` | Opt-in test: two successive self-hosted compiler generations produce identical certificates |

Bootstrap unit counts are fixed in `native.bzl`: 512 for the tools and scheduler,
and one for the compiler wrapper. Both the host-built wrapper
and its self-hosted generations use `COMPILER_UNITS`.
The reference release build measured 46,342 Wasm bytes, 654,313 generated C bytes,
and 101,800 object-file bytes. The Wasm fits below the normal 128 KiB per-unit
threshold. The stability check declares 1 GiB for the wrapper, 1 GiB for wasm2c,
4 GiB per Clang invocation, and an 8 GiB VM.
The native runtime uses C and Rust. Wasm exceptions use numeric tags and
setjmp/longjmp. Fix Shell uses a 32 MiB native stack for translated programs.

`--//bootstrap:debug` builds the seed's dependencies in debug mode.

The WALI sysroot accepts the upstream newline-delimited environment file.
When a value contains a newline, Flatware sends a leading NUL followed by
NUL-delimited entries. WALI musl recognizes both formats.

```sh
bazel build //fix/cli:fix //bootstrap:seed
fix="$PWD/bazel-bin/fix/cli/fix"
seed="$PWD/$(bazel cquery //bootstrap:seed --output=files)"
"$fix" trust add-agent
"$fix" bootstrap "$seed"
mkdir -p fix-repo
cd fix-repo
"$fix" init
"$fix" eval 42u64
```

`bazel run //bootstrap:install` builds the seed and runs the same bootstrap
command.

`fix bootstrap` creates a store at `$XDG_DATA_HOME/fix/bootstrap/.fix` (default
`~/.local/share/fix/bootstrap/.fix`), imports and signs the
seed's compiler, parser, and scheduler, and trusts the compiler. `FIX_UNSIGNED=true` is for isolated staging builds; it leaves newly
generated Tags and coupons unsigned. Bootstrap records these seed
program handles in XDG user configuration. Later label changes do not change
the selections. The seed's scheduler is Hint.

## Seed

The trusted author, and the sole `.fix/trust` entry, is a Ref to the compiler
wrapper ELF. The compiler's authenticated Bootstrap resources contain the
launcher ELF, read-only filesystem mounts, and a table of exact linked Wasm
names and their seeded native ELFs. The `/toolchain` bundle exposes Clang's
resource headers, the native sysroot headers, and the Fix Shell files as Objects.
The tool binaries are stored as Wasm Refs under `/toolchain/usr/bin`. The
compiler starts them through the normal `wali` frontend. The loader and
compiler requests can reuse the seeded results for those Refs.

Seeds are unsigned staging artifacts. Import stores their Tags without authorizing
them. `--sign` signs the imported Tags with the selected user identities;
`fix sign --all` can sign them later. Compiler trust is a separate per-user
setting. Build actions use explicit unsigned staging mode.

The seed labels `trusted-compiler`, `compile`, `scheduler`, and `fix-parser`.
It carries verified coupons for the stock tool header probes, Wasm links, and
compilations. The startup requests use the same deferred file names as the WALI
loader so the scheduler can reuse their results without fetching the Wasm.
The enabled code-generation targets remain X86 and WebAssembly.
The compiler wrapper compiles C with Clang's `cc1` entry point and links
the objects with LLD.

Use `fix '@compile("program.wasm")'` to compile a file with the configured
compiler. The default is one translated C unit per 128 KiB of Wasm and a wrapper
budget of 512 MiB plus 4 MiB per C job, including the runtime source.

For explicit budgets and unit counts, apply the compiler in a Fix expression.

```sh
fix '*#(4294967296u64 @label("compile") @file("program.wasm") 512u64
       (8589934592u64 17179869184u64))'
```

This sets a 4 GiB wrapper budget, 512 translation units, 8 GiB for wasm2c, and
16 GiB per Clang invocation. Omit the final pair to use the tool defaults.
A zero in either position selects the default for that tool.

The default Clang compilation budget is 768 MiB plus 64 bytes per source byte
for the first 16 MiB and 128 bytes per source byte beyond that. The fixed runtime
C source uses the 768 MiB base. Five sampled bootstrap units, from a tiny stub
to 17.69 MiB of C, peaked at 240–830 MiB in ledger charges. A linear fit over
those samples was about 254 MiB plus 32 bytes per source byte. The reservation
allows for variation between units and adds more headroom for larger inputs.

The Clang linking budget is 1 GiB plus 12 times the total object-file byte
length. Linking 230 MiB of bootstrap objects peaked at 1.60 GiB charged.
The wasm2c budget is 4 GiB plus 45 times the Wasm byte length, rounded up to
256 MiB. Individual inputs can need an explicit override. The VM needs enough
available memory to admit each invocation's declared budget.

The default wasm2c budget for the 93,644,327-byte bootstrap Clang module is
8 GiB. Translating it into 715 C units in an isolated VM peaked at 7.77 GiB
charged and 6.89 GiB allocated.

`seed add DIRECTORY NAME=ELF...` issues further Runnables authored by an
existing seed's `trusted-compiler`; tests use it to add their programs.

## Stability

Each generation applies `compile` to the compiler module. The first result uses
the host-compiled seed compiler. `seed promote` then makes the rebuilt compiler
the trusted author and issues its Runnable and Bootstrap resource certificates.
The same process is repeated for the next generation. `//bootstrap:stability`
checks that the following generation produces exactly the same result Tree,
including its certificates. Import `//bootstrap:compilations` to reuse the
first compiler compilation coupon elsewhere.
