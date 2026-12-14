set -eu

echo 'building make' > /proc/fix/log

cd /build
tar -xzf /inputs/source.tar.gz --strip-components=1 --no-same-owner --no-same-permissions
cat /inputs/wali-config.h > src/config.h
sed '/^#[[:space:]]*undef[[:space:]]/d' src/config.h.in >> src/config.h
cp lib/glob.in.h lib/glob.h
cp lib/fnmatch.in.h lib/fnmatch.h
sed 's/@HAVE_ALLOCA_H@/1/g' lib/alloca.in.h > lib/alloca.h

mkdir -p /out/bin
clang --no-default-config --target=wasm32-unknown-linux-muslwali \
    --sysroot=/usr/share/wali-sysroot -resource-dir=/usr/lib/clang/23 \
    -fuse-ld=/bin/wasm-ld -mbulk-memory -mno-atomics \
    -mllvm -wasm-enable-sjlj -mllvm -wasm-use-legacy-eh \
    -DHAVE_CONFIG_H -Isrc -Ilib '-DLIBDIR="/usr/lib"' '-DLOCALEDIR="/usr/share/locale"' \
    -Os src/ar.c src/arscan.c src/commands.c src/default.c src/dir.c \
    src/expand.c src/file.c src/function.c src/getopt.c src/getopt1.c src/guile.c \
    src/hash.c src/implicit.c src/job.c src/load.c src/loadapi.c src/main.c \
    src/misc.c src/output.c src/posixos.c src/read.c src/remake.c \
    src/remote-stub.c src/rule.c src/shuffle.c src/signame.c src/strcache.c \
    src/variable.c src/version.c src/vpath.c lib/concat-filename.c \
    lib/findprog-in.c lib/fnmatch.c lib/glob.c \
    --no-wasm-opt -static -Wl,--export-dynamic,--export-table -o /out/bin/make
