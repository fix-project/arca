#!/usr/bin/env bash
set -euo pipefail

root=$PWD
output="$root/$1"
sources="$root/$2"
input="$root/$3"
llvm_bin="${4%/*}"
export FLATWARE_WALI_CLANG="$root/$4"
make="$root/$5"
nproc="$root/$6"
guest=$7
shift 7
case "$guest" in
    llvm) max_jobs=512 ;;
    wasm2c) max_jobs=32 ;;
    sysroot) max_jobs=16 ;;
    cxx) max_jobs=12 ;;
    *) max_jobs=8 ;;
esac
jobs=$("$nproc")
if (( jobs > max_jobs )); then
    jobs=$max_jobs
fi
jobs=${FIX_BOOTSTRAP_JOBS:-$jobs}
work=$(mktemp -d "${output%/*}/.wali.XXXXXX")
trap 'rm -rf -- "$work"' EXIT

cd "$work"
export TMPDIR="$work/tmp"
mkdir "$TMPDIR"
export LC_ALL=C SOURCE_DATE_EPOCH=0 FLATWARE_WALI_BUILD="$work"
export FLATWARE_WALI_SYSROOT="$work/sysroot"
export FLATWARE_WALI_RESOURCE="$work/resource"
mkdir -p "$FLATWARE_WALI_RESOURCE/lib/wasm32-unknown-linux-muslwali"
llvm_resource="$root/$llvm_bin/../lib/clang/23"
ln -s "$llvm_resource/include" "$FLATWARE_WALI_RESOURCE/include"
target=wasm32-linux-muslwali
builtins="$FLATWARE_WALI_RESOURCE/lib/wasm32-unknown-linux-muslwali/libclang_rt.builtins.a"

cat > "$work/cc" <<'CC'
#!/bin/sh
exec "$FLATWARE_WALI_CLANG" --no-default-config --target=wasm32-linux-muslwali \
    --sysroot="$FLATWARE_WALI_SYSROOT" -resource-dir="$FLATWARE_WALI_RESOURCE" \
    -ffile-prefix-map="$FLATWARE_WALI_BUILD=/build" \
    -mbulk-memory -mno-atomics -mllvm -wasm-enable-sjlj -mllvm -wasm-use-legacy-eh "$@"
CC
chmod +x "$work/cc"

if [[ $guest == sysroot ]]; then
    cmake="$root/$1"
    sjlj="$root/$2"
    clone="$root/$3"
    mkdir "$work/musl"
    tar -zxf "$input" -C "$work/musl" --strip-components=1
    sed -i 's/^TYPEDEF unsigned long pthread_t;$/TYPEDEF unsigned _Addr pthread_t;/' \
        "$work/musl/include/alltypes.h.in"
    sed -i 's/^#if UINTPTR_MAX == UINT64_MAX$/#if __SIZEOF_LONG__ == 8/' \
        "$work/musl/include/stdint.h"
    sed -i -e '1i#include <stdlib.h>' \
        -e '/^void __wali_proc_exit(/,/^));$/d' \
        -e 's/__wali_proc_exit(r);/exit(r);/' \
        "$work/musl/crt/crt1-command.c"
    startup="$work/musl/src/startup"
    {
        printf '#include <stdlib.h>\n#include "init_env.h"\n'
        sed -n '/^\/\* User Main Function/,$p' "$startup/__main_void.c" |
            sed 's/__attribute__((__weak__, nodebug))/__attribute__((nodebug))/'
    } > "$startup/__main_args.c"
    sed -i '/^\/\* User Main Function/,$d' "$startup/__main_void.c"
    sed -i \
        -e "s/char \*start = envc;/char delimiter = *envc ? '\\\\n' : '\\\\0';\\n    char *start = envc + (*envc == '\\\\0');/" \
        -e 's/char \*curr = envc;/char *curr = start;/' \
        -e "s/if (\*curr == '\\\\n')/if (*curr == delimiter)/" \
        "$work/musl/src/env/initenv.c"
    cat > "$startup/__main_environ.c" <<'C'
extern char **environ;
int main(int argc, char **argv, char **envp);

int __main_argc_argv(int argc, char **argv) {
  return main(argc, argv, environ);
}
C
    sed -i -e '/^[[:space:]]*libc.can_do_threads = 1;$/i #ifdef __wasm_atomics__' \
        -e '/^[[:space:]]*libc.can_do_threads = 1;$/a #endif' \
        -e '/^  __init_tp(/a \  static size_t auxv[] = {AT_PAGESZ, PAGESIZE, AT_NULL, 0};\n  libc.auxv = auxv;\n  libc.page_size = PAGESIZE;' \
        -e '/^static struct builtin_tls {/i #ifdef __wasm_atomics__' \
        -e '$a #else\nvoid __init_tls(size_t *aux) { (void)aux; __wasm_init_tp(); }\n#endif' \
        "$work/musl/src/env/__init_tls.c"
    sed -i -e '/^int __pthread_create(/,/^}/ {' \
        -e '/^{$/a #ifndef __wasm_atomics__\n\treturn ENOSYS;\n#else' \
        -e '/^}$/i #endif' -e '}' "$work/musl/src/thread/pthread_create.c"
    rm "$work/musl/src/thread/wasm32/__wasm_thread_start_libc.s"
    cp "$clone" "$work/musl/src/thread/clone.c"
    touch "$work/musl/config.mak"
    "$make" -C "$work/musl" -j"$jobs" ARCH=wasm32 \
        CC="$FLATWARE_WALI_CLANG --no-default-config" AR="$root/$llvm_bin/llvm-ar" \
        CFLAGS="--target=$target -mbulk-memory -mno-atomics -ffile-prefix-map=$work=/build" \
        RANLIB="$root/$llvm_bin/llvm-ranlib" prefix="$FLATWARE_WALI_SYSROOT" \
        install-headers lib/libc.a lib/libdl.a lib/libm.a lib/libpthread.a lib/librt.a lib/crt1-command.o
    libraries="$FLATWARE_WALI_SYSROOT/lib/$target"
    mkdir -p "$libraries"
    cp "$work/musl/lib/"{libc.a,libdl.a,libm.a,libpthread.a,librt.a} "$libraries"
    cp "$work/musl/lib/crt1-command.o" "$libraries/crt1.o"
    cp "$sjlj" "$work/sjlj.c"
    "$work/cc" -Os -c "$work/sjlj.c" -o "$work/sjlj.o"
    "$root/$llvm_bin/llvm-ar" rcs "$libraries/libc.a" "$work/sjlj.o"

    mkdir "$work/llvm"
    tar -Jxf "$sources" -C "$work/llvm" --strip-components=1 --wildcards \
        '*/compiler-rt/*' '*/cmake/*'
    "$cmake" -S "$work/llvm/compiler-rt/lib/builtins" -B "$work/compiler-rt" \
        -G 'Unix Makefiles' -DCMAKE_MAKE_PROGRAM="$make" -DCMAKE_BUILD_TYPE=Release \
        -DLLVM_RUNTIMES_BUILD=ON -DCOMPILER_RT_DEFAULT_TARGET_ONLY=ON \
        -DCOMPILER_RT_BAREMETAL_BUILD=ON -DCMAKE_SYSTEM_NAME=Generic \
        -DCMAKE_SYSTEM_PROCESSOR=wasm32 -DCMAKE_SYSROOT="$FLATWARE_WALI_SYSROOT" \
        -DCMAKE_C_COMPILER="$FLATWARE_WALI_CLANG" -DCMAKE_C_COMPILER_TARGET="$target" \
        -DCMAKE_CXX_COMPILER="$root/$llvm_bin/clang++" -DCMAKE_CXX_COMPILER_TARGET="$target" \
        -DCMAKE_ASM_COMPILER="$FLATWARE_WALI_CLANG" -DCMAKE_ASM_COMPILER_TARGET="$target" \
        -DCMAKE_C_FLAGS='-mbulk-memory -mno-atomics' \
        -DCMAKE_CXX_FLAGS='-mbulk-memory -mno-atomics' \
        -DCMAKE_AR="$root/$llvm_bin/llvm-ar" -DCMAKE_RANLIB="$root/$llvm_bin/llvm-ranlib"
    "$cmake" --build "$work/compiler-rt" --parallel "$jobs"
    cp "$work/compiler-rt/lib/generic/libclang_rt.builtins-wasm32.a" "$builtins"
    tar --create --file "$output" --mtime=@0 --owner=0 --group=0 --numeric-owner \
        --sort=name sysroot resource/lib
    exit
fi

tar -xf "$input"

if [[ $guest == busybox || $guest == make ]]; then
    fix="$root/$1"
    seed="$root/$2"
    export FIX_UNSIGNED=true FIX_CONFIG_DIR="$work/config" XDG_DATA_HOME="$work/data"
    export FIX_TRUST="$work/.fix/trust"
    export FIX_SCHEDULER=scheduler
    "$fix" init
    "$fix" import "$seed"
fi

read_source() {
    local reference object
    reference=$("$fix" run "$1")
    object=$("$fix" eval "*'@handle(\"$reference\")")
    "$fix" plumbing read-blob "$object"
}
unpack() {
    local destination=$2
    mkdir "$destination"
    read_source "$1" | tar "$3" -xf - -C "$destination" --strip-components=1
}

case "$guest" in
    cxx|llvm|wasm2c)
        cmake="$root/$1"
        tool_dir="$root/$llvm_bin"
        flags="--no-default-config -mbulk-memory -mno-atomics -resource-dir=$FLATWARE_WALI_RESOURCE -ffile-prefix-map=$work=/build"
        if [[ $guest == cxx && ${2:-} == eh ]]; then
            flags+=" -fwasm-exceptions -mllvm -wasm-use-legacy-eh"
        fi
        common=(
            -G 'Unix Makefiles' -DCMAKE_MAKE_PROGRAM="$make"
            -DCMAKE_SYSTEM_NAME=Linux -DCMAKE_SYSTEM_PROCESSOR=wasm32
            -DCMAKE_TRY_COMPILE_TARGET_TYPE=STATIC_LIBRARY
            -DCMAKE_FIND_ROOT_PATH_MODE_PROGRAM=NEVER
            -DCMAKE_FIND_ROOT_PATH_MODE_LIBRARY=ONLY
            -DCMAKE_FIND_ROOT_PATH_MODE_INCLUDE=ONLY
            -DCMAKE_FIND_ROOT_PATH_MODE_PACKAGE=ONLY
            -DCMAKE_C_COMPILER="$FLATWARE_WALI_CLANG" -DCMAKE_C_COMPILER_TARGET="$target"
            -DCMAKE_CXX_COMPILER="$tool_dir/clang++" -DCMAKE_CXX_COMPILER_TARGET="$target"
            -DCMAKE_AR="$tool_dir/llvm-ar" -DCMAKE_RANLIB="$tool_dir/llvm-ranlib"
            -DCMAKE_SYSROOT="$FLATWARE_WALI_SYSROOT" "-DCMAKE_C_FLAGS=$flags"
        )
        ;;
esac

case "$guest" in
    cxx)
        mkdir "$work/llvm"
        tar -Jxf "$sources" -C "$work/llvm" --strip-components=1
        runtimes='libcxx;libcxxabi'
        targets=(cxx cxxabi)
        libraries=(libc++.a libc++abi.a)
        exceptions=OFF
        if [[ ${2:-} == eh ]]; then
            runtimes+=';libunwind'
            targets+=(unwind)
            libraries+=(libunwind.a)
            exceptions=ON
        fi
        "$cmake" -S "$work/llvm/runtimes" -B "$work/runtimes" "${common[@]}" \
            -DCMAKE_BUILD_TYPE=Release "-DCMAKE_CXX_FLAGS=$flags" \
            "-DLLVM_ENABLE_RUNTIMES=$runtimes" \
            -DLIBCXX_ENABLE_SHARED=OFF -DLIBCXXABI_ENABLE_SHARED=OFF \
            "-DLIBCXX_ENABLE_EXCEPTIONS=$exceptions" "-DLIBCXXABI_ENABLE_EXCEPTIONS=$exceptions" \
            -DLIBCXX_ENABLE_THREADS=ON -DLIBCXXABI_ENABLE_THREADS=ON \
            -DLIBCXX_HAS_MUSL_LIBC=ON -DLIBCXX_ENABLE_ABI_LINKER_SCRIPT=OFF \
            "-DLIBCXXABI_USE_LLVM_UNWINDER=$exceptions" -DLIBCXXABI_HAS_CXA_THREAD_ATEXIT_IMPL=OFF \
            -DLIBUNWIND_ENABLE_SHARED=OFF -DLIBUNWIND_HIDE_SYMBOLS=ON
        "$cmake" --build "$work/runtimes" --parallel "$jobs" --target "${targets[@]}"
        (cd "$work/runtimes/lib"; cp "${libraries[@]}" "$FLATWARE_WALI_SYSROOT/lib/$target/")
        mkdir -p "$FLATWARE_WALI_SYSROOT/include/c++"
        cp -r "$work/runtimes/include/c++/v1" "$FLATWARE_WALI_SYSROOT/include/c++/"
        tar --create --file "$output" --mtime=@0 --owner=0 --group=0 --numeric-owner \
            --sort=name --dereference sysroot resource/lib
        ;;
    llvm|wasm2c)
        flags+=" -fno-builtin-lround -fno-builtin-lroundf -fno-builtin-lroundl"
        flags+=" -D__builtin_lround=__builtin_llround -D__builtin_lroundf=__builtin_llroundf -D__builtin_lroundl=__builtin_llroundl"
        cxx_flags="$flags -nostdinc++ -isystem $FLATWARE_WALI_SYSROOT/include/c++/v1"
        link_flags="--no-wasm-opt -Wl,--fatal-warnings -Wl,--threads=1 -Wl,-z,stack-size=16777216 -Wl,--export-table"
        ;;
esac

case "$guest" in
    llvm)
        cxx_flags+=" -mllvm -wasm-enable-sjlj -mllvm -wasm-use-legacy-eh"
        lld="$root/$2"
        mkdir "$work/llvm"
        tar -Jxf "$sources" -C "$work/llvm" --strip-components=1

        "$cmake" -S "$work/llvm/llvm" -B "$work/compiler" "${common[@]}" \
            -DCMAKE_BUILD_TYPE=MinSizeRel \
            "-DCMAKE_CXX_FLAGS=$cxx_flags -DLLVM_BUILD_STATIC -DCLANG_BUILD_STATIC" \
            "-DCMAKE_EXE_LINKER_FLAGS=$link_flags" \
            '-DLLVM_ENABLE_PROJECTS=clang;lld' '-DLLVM_TARGETS_TO_BUILD=X86;WebAssembly' \
            -DCLANG_SPAWN_CC1=ON \
            -DLLVM_HOST_TRIPLE=wasm32-unknown-linux-muslwali \
            -DLLVM_APPEND_VC_REV=OFF \
            -DLLVM_ENABLE_THREADS=OFF -DLLVM_ENABLE_PLUGINS=OFF -DLLVM_ENABLE_BINDINGS=OFF \
            -DLLVM_ENABLE_BACKTRACES=OFF -DCMAKE_DISABLE_FIND_PACKAGE_Backtrace=TRUE \
            -DLLVM_ENABLE_LIBEDIT=OFF -DLLVM_ENABLE_LIBXML2=OFF \
            -DLLVM_ENABLE_ZLIB=OFF -DLLVM_ENABLE_ZSTD=OFF \
            -DLLVM_INCLUDE_TESTS=OFF -DLLVM_INCLUDE_EXAMPLES=OFF -DLLVM_INCLUDE_BENCHMARKS=OFF \
            -DLLVM_NATIVE_TOOL_DIR="$tool_dir" -DLLVM_TABLEGEN="$tool_dir/llvm-tblgen" \
            -DCLANG_TABLEGEN="$tool_dir/clang-tblgen"
        "$cmake" --build "$work/compiler" --parallel "$jobs" --target clang lld llvm-ar llvm-nm
        cp "$work/compiler/bin/clang" "$output"
        cp "$work/compiler/bin/lld" "$lld"
        cp "$work/compiler/bin/llvm-ar" "$root/$3"
        cp "$work/compiler/bin/llvm-nm" "$root/$4"
        ;;
    wasm2c)
        cp -RL "$sources" "$work/wabt-source"
        chmod -R u+w "$work/wabt-source"
        "$cmake" -S "$work/wabt-source" -B "$work/wabt" "${common[@]}" \
            -DCMAKE_BUILD_TYPE=Release "-DCMAKE_CXX_FLAGS=$cxx_flags" \
            "-DCMAKE_EXE_LINKER_FLAGS=$link_flags" \
            -DBUILD_TESTS=OFF -DBUILD_LIBWASM=OFF -DWITH_WASI=OFF -DWITH_EXCEPTIONS=OFF
        "$cmake" --build "$work/wabt" --parallel "$jobs" --target wasm2c
        cp "$work/wabt/wasm2c" "$output"
        ;;
    busybox)
        unpack "$sources" "$work/busybox" -j
        for patch_file in "${@:4}"; do
            patch -d "$work/busybox" -p1 < "$root/$patch_file"
        done
        cp "$root/$3" "$work/busybox/.config"
        touch "$work/busybox/.kconfig.d"
        awk '
            BEGIN { print "#define AUTOCONF_TIMESTAMP \"\"" }
            /^# CONFIG_[A-Za-z0-9_]+ is not set$/ {
                name = substr($2, 8)
                printf "#undef CONFIG_%s\n#define ENABLE_%s 0\n", name, name
                printf "#define IF_%s(...)\n#define IF_NOT_%s(...) __VA_ARGS__\n", name, name
            }
            /^CONFIG_[A-Za-z0-9_]+=/ {
                separator = index($0, "=")
                name = substr($0, 8, separator - 8)
                value = substr($0, separator + 1)
                printf "#define CONFIG_%s %s\n#define ENABLE_%s 1\n", name, value == "y" ? 1 : value, name
                printf "#ifdef MAKE_SUID\n# define IF_%s(...) __VA_ARGS__ \"CONFIG_%s\"\n", name, name
                printf "#else\n# define IF_%s(...) __VA_ARGS__\n#endif\n", name
                printf "#define IF_NOT_%s(...)\n", name
            }' "$work/busybox/.config" > "$work/busybox/include/autoconf.h"
        "$make" -C "$work/busybox" -j"$jobs" CC="$work/cc" AR="$root/$llvm_bin/llvm-ar" \
            NM="$root/$llvm_bin/llvm-nm" \
            EXTRA_LDFLAGS='-Wl,--export-table,-z,stack-size=1048576' busybox_unstripped
        cp "$work/busybox/busybox_unstripped" "$output"
        ;;
    make)
        unpack "$sources" "$work/src" -z
        cd "$work/src"
        {
            cat "$root/$3"
            sed '/^#[[:space:]]*undef[[:space:]]/d' src/config.h.in
        } > src/config.h
        cp lib/glob.in.h lib/glob.h
        cp lib/fnmatch.in.h lib/fnmatch.h
        sed 's/@HAVE_ALLOCA_H@/1/g' lib/alloca.in.h > lib/alloca.h

        # make_SRCS is the upstream list of portable sources.
        sed -n '/^make_SRCS[[:space:]]*=/,/[^\\]$/p' Makefile.am > Makefile
        cat >> Makefile <<'MAKE'
sources = $(filter %.c,$(make_SRCS)) src/posixos.c src/remote-stub.c \
    lib/concat-filename.c lib/findprog-in.c lib/fnmatch.c lib/glob.c
CPPFLAGS = -DHAVE_CONFIG_H -Isrc -Ilib -DLIBDIR='"/usr/lib"' -DLOCALEDIR='"/usr/share/locale"'
CFLAGS = -Os
make: $(sources:.c=.o)
	$(CC) $^ --no-wasm-opt -static -Wl,--export-dynamic,--export-table -o $@
MAKE
        "$make" -j"$jobs" CC="$work/cc" make
        cp make "$output"
        ;;
esac
