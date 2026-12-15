set -eu

echo 'configuring ffmpeg' > /proc/fix/log

target='--no-default-config --target=wasm32-linux-muslwali --sysroot=/usr/share/wali-sysroot -resource-dir=/usr/lib/clang/23'
cflags="$target -mbulk-memory -mno-atomics"
cflags="$cflags -fno-builtin-lrint -fno-builtin-lrintf"
ldflags="$target -fuse-ld=/bin/wasm-ld --no-wasm-opt -Wl,--threads=1 -Wl,-z,stack-size=8388608 -Wl,--export-table"

. /inputs/prepare.sh
patch -p1 < /inputs/wali.patch
FFMPEG_WALI_CONFIG=/inputs/wali-config.sh /bin/sh ./configure \
    --prefix=/usr --tempprefix=/tmp/ffmpeg --arch=wasm32 --target-os=linux --enable-cross-compile \
    --cc=/bin/clang --host-cc=/bin/clang --ld=/bin/clang --host-ld=/bin/clang \
    --ar=/bin/llvm-ar --nm=/bin/llvm-nm --ranlib=/bin/llvm-ranlib \
    --extra-cflags="$cflags" --extra-ldflags="$ldflags" \
    --host-cflags="$cflags" --host-ldflags="$ldflags" \
    --disable-autodetect --disable-asm --disable-pthreads --disable-network \
    --disable-doc --disable-debug --disable-ffplay --disable-ffprobe --disable-stripping
mkdir -p /out/configuration
cp config.h config_components.h /out/configuration/
for file in ffbuild/config.mak ffbuild/config.sh libavutil/avconfig.h \
        libavcodec/bsf_list.c libavcodec/codec_list.c libavcodec/parser_list.c \
        libavdevice/indev_list.c libavdevice/outdev_list.c libavfilter/filter_list.c \
        libavformat/demuxer_list.c libavformat/muxer_list.c libavformat/protocol_list.c; do
    mkdir -p "/out/configuration/${file%/*}"
    cp "$file" "/out/configuration/$file"
done
sed -i 's/[[:blank:]]*$//' /out/configuration/config.h /out/configuration/ffbuild/config.mak
