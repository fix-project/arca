set -eu

echo 'configuring hello' > /proc/fix/log

target=wasm32-unknown-linux-muslwali
flags="--no-default-config --target=$target --sysroot=/usr/share/wali-sysroot -resource-dir=/usr/lib/clang/23"
export CC=/bin/clang AR=/bin/llvm-ar RANLIB=/bin/llvm-ranlib
export CPP="$CC $flags -E" CFLAGS="$flags -O2"
export LDFLAGS='-fuse-ld=/bin/wasm-ld --no-wasm-opt -Wl,--threads=1 -Wl,-z,stack-size=8388608 -Wl,--export-table'
export GREP=/bin/grep EGREP_TRADITIONAL='/bin/grep -E' SED=/bin/sed
export CONFIG_SITE=/inputs/config.site

. /inputs/prepare.sh
sh ./configure --build=wasm32-unknown-linux --host="$target" --disable-nls --disable-dependency-tracking
mkdir -p /out/configuration
cp config.status /out/configuration/
