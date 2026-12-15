set -eu

echo 'building ffmpeg' > /proc/fix/log

. /inputs/prepare.sh
cp -R /configuration/. .
make -j"$PACKAGE_JOBS" ffmpeg
install -m 0755 ffmpeg /out/usr/bin/ffmpeg
