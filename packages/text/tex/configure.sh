set -eu

echo 'configuring tex' > /proc/fix/log

target=wasm32-unknown-linux-muslwali
flags="--no-default-config --target=$target --sysroot=/usr/share/wali-sysroot -resource-dir=/usr/lib/clang/23"
export CC=/bin/clang CXX=/bin/clang++ AR=/bin/llvm-ar RANLIB=/bin/llvm-ranlib
export CPP="$CC $flags -E" CXXCPP="$CXX $flags -E"
export CFLAGS="$flags -O2" CXXFLAGS="$flags -O2"
export LDFLAGS='-fuse-ld=/bin/wasm-ld --no-wasm-opt -Wl,--threads=1 -Wl,-z,stack-size=8388608 -Wl,--export-table'
export CONFIG_SHELL=/bin/sh CONFIG_SITE=/inputs/config.site
export GREP=/bin/grep EGREP='/bin/grep -E' FGREP='/bin/grep -F' SED=/bin/sed

. /inputs/prepare.sh
set -- --build="$target" --host="$target" --prefix=/usr --disable-shared --disable-dependency-tracking
cd /build/tex/texk/kpathsea
sh /build/source/texk/kpathsea/configure "$@"
make -j"$PACKAGE_JOBS" -o Makefile -o config.status libkpathsea.la

cd ../web2c
sh /build/source/texk/web2c/configure "$@" \
    --without-x --disable-all-pkgs --disable-web-progs \
    --enable-tex --disable-synctex --disable-xetex --enable-missing
cd ..
mkdir -p /out/configuration
for dir in kpathsea web2c web2c/web2c; do
    mkdir -p "/out/configuration/$dir"
    cp "$dir/config.status" "/out/configuration/$dir/"
done
