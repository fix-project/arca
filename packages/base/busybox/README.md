# BusyBox

The package cross-builds BusyBox 1.38.0 against WALI musl with Wasm
exception-based SJLJ. It provides `ash` and the basic shell, filesystem,
text, and archive tools used to build packages. Each applet is a relative
symlink to `/bin/busybox`. BusyBox selects the applet from `argv[0]`. Standalone
`ash` runs eligible applets in-process and uses `/bin/busybox` when it
needs to re-exec itself.

Run `busybox --list` in the guest to list the packaged applets. BusyBox
1.38.0 has no `join` applet, and its `xz` supports decompression only.
The default base filesystem lacks the procfs entries used by `ps` and `df`, and WALI
does not implement the CPU affinity query used by `nproc`.
