# Standalone programs

`//programs` contains useful programs runnable with `bazel run`.
Programs used only for tests belong in `//tests`. Integration tests for a
useful program can stay beside it in `//programs`.

Run an install target from an initialized Fix repository. It imports the
prebuilt programs and signs their Runnable tags with the configured Fix
signing identity.

| Target | Repository labels |
|---|---|
| `//programs/fix/python:install` | `python` |
| `//programs/fix/parser:install` | `parser` |
| `//programs/flatware:install` | `ls`, `wc`, `cat`, `head` |
| `//programs/flatware/merge:install` | `fs-merge` |
| `//programs/wali:install` | `wali` |

Fix expressions can call the installed values by label. The `wali`
callable looks up its initial command in the supplied filesystem and
runs it under WALI. The system's recipes use it to launch their shell.

Flatware utilities and TeX are in `//programs/flatware`. Fix programs in WAT, C, and Rust are in `//programs/fix/{wat,c,rust}`. Each language provides the same
blob, addition, and directory-path programs, with path integration tests
alongside them. Other Fix programs, including `addblob`, `parser`, `fib`, `map`,
and `mapreduce`, live directly under `//programs/fix`.

Arca provides arithmetic, identity, null, I/O, map, and curry operations, plus
HTTP servers. Fix provides identity and addition operations and the text-format
parser. `//programs/kernel:hello` prints a greeting. SIMD, threading, and
artificial slow-add fixtures live under `//tests`.
