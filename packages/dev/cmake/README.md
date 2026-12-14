# CMake

This recipe builds the CMake 4.2.3 bootstrap executable in Flatware from the
commit tagged `v4.2.3`. It installs `/usr/bin/cmake` and the modules and
templates under `/usr/share/cmake-4.2`.

Pass `project`, `shell`, `base`, `source`, and `limit` to `compute.fix`
in that order. Get the pinned source Ref from `sources.fix`. The recipe
returns a lazy fragment with one build shared by the executable and its
runtime data.

```sh
fix -l cmake-fragment run packages/dev/cmake/compute.fix -- \
'(("project" @label("fs-package")) ("shell" @label("wali"))
 ("base" @label("base")) ("source" @script("packages/dev/cmake/sources.fix"))
 ("limit" 8589934592u64))'
fix -l cmake-root '*#(268435456u64 @label("fs-merge") "overlay" @label("base") @label("cmake-fragment"))'
work=$(mktemp -d)
printf '%s\n' 'message(STATUS "CMake ${CMAKE_VERSION}")' > "$work/check.cmake"
fix -l cmake-check flatware add "$work"
fix --config memory=65536 --config jobs=24 flatware run --limit 1G --mount /=cmake-root \
  --mount /work=cmake-check -- cmake -P /work/check.cmake
```
