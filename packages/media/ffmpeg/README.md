# FFmpeg

This recipe uses the FFmpeg 5.1.10 release commit and installs
`/usr/bin/ffmpeg`. It builds with built-in codecs and filters and disables
networking, external libraries, and pthreads for Flatware.
The FFmpeg 9.0.2 CLI requires POSIX threads for its pipeline scheduler.
The 5.1.10 CLI can run with pthreads disabled.

`compute.fix` takes `project`, `shell`, `base`, `source`, and `limit`
in that order. Get the pinned source Ref from `sources.fix`. The recipe
uses the WALI settings in `configuration/`, then compiles and links with
the base LLVM tools. Its output is deferred until the executable is needed.
