set -eu

echo 'building cmake' > /proc/fix/log

export CC=/bin/clang CXX=/bin/clang++ MAKE=/bin/make
export CMAKE_BOOTSTRAP_WALI_SYSROOT=/usr/share/wali-sysroot
flags="--no-default-config --target=wasm32-linux-muslwali --sysroot=$CMAKE_BOOTSTRAP_WALI_SYSROOT -resource-dir=/usr/lib/clang/23 -mbulk-memory -mno-atomics"
flags="$flags -fwasm-exceptions -mllvm -wasm-use-legacy-eh"
flags="$flags -fno-builtin-lround -fno-builtin-lroundf -fno-builtin-lroundl"
flags="$flags -D__builtin_lround=__builtin_llround -D__builtin_lroundf=__builtin_llroundf -D__builtin_lroundl=__builtin_llroundl"
export CMAKE_BOOTSTRAP_WALI_FLAGS="$flags"
export CFLAGS="$flags" CXXFLAGS="$flags -nostdinc++ -isystem $CMAKE_BOOTSTRAP_WALI_SYSROOT/include/c++/v1"
export LDFLAGS='-fuse-ld=/bin/wasm-ld --no-wasm-opt -Wl,--threads=1 -Wl,-z,stack-size=8388608 -Wl,--export-table -lunwind'

mkdir -p /build/source /build/cmake /out/usr/bin /out/usr/share/cmake-4.2
source_root=CMake-53ae242d55f89bee1f44ecc6e2fc460ae0f92f20
tar -xmzf /inputs/source.tar.gz -C /build/source --strip-components=1 \
    --no-same-permissions --no-same-owner \
    "$source_root/bootstrap" "$source_root/Source" "$source_root/Utilities" \
    "$source_root/Modules" "$source_root/Templates" "$source_root/Licenses" "$source_root/LICENSE.rst"
cd /build/source
patch -p1 < /inputs/wali.patch
cd /build/cmake
sh /build/source/bootstrap --parallel="$PACKAGE_JOBS"
install -m 0755 Bootstrap.cmk/cmake /out/usr/bin/cmake
cp -R /build/source/Modules /build/source/Templates /build/source/Licenses /build/source/LICENSE.rst /out/usr/share/cmake-4.2/
