mkdir -p /build/source /out/usr/bin
tar -xzf /inputs/source.tar.gz -C /build/source --strip-components=1 --no-same-permissions --no-same-owner
cd /build/source
patch -p1 < /inputs/wali.patch
