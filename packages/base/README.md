# Base

The base package seeds the Flatware filesystem at `/` with the tools for
building other packages. It supplies BusyBox, Clang, LLD, GNU Make, the Wasm
linker at `/bin/wasm-link`, and the loader at `/bin/ld.wasm`. The base
archive also carries the directory merge and package output procedures. User
packages mount at `/usr`.

For WALI builds, pass these flags to Clang.

```sh
--target=wasm32-linux-muslwali --sysroot=/usr/share/wali-sysroot \
  -resource-dir=/usr/lib/clang/23 -fuse-ld=/bin/wasm-ld --no-wasm-opt -Wl,--export-table
```
