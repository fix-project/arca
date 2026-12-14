# GNU Make

The bootstrap cross-builds GNU Make 4.4.1 for WALI with the feature settings
in `wali-config.h` and the source list from upstream `Makefile.am`. It uses the upstream
`posix_spawn` path. WALI musl supplies the environment to three-argument `main`.
Recursive jobserver support, NLS, and Guile are disabled. The launcher mounts
the BusyBox package to supply `/bin/sh`.
