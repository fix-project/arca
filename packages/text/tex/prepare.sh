source_root=texlive-source-dce038dd1bd98fac739254da4a2066c8347cdf6c
mkdir -p /build/source /build/tex/texk/kpathsea /build/tex/texk/web2c
tar -xmzf /inputs/source.tar.gz -C /build/source --strip-components=1 \
    --no-same-permissions --no-same-owner \
    "$source_root/build-aux" "$source_root/texk/kpathsea" "$source_root/texk/web2c"
cd /build/source
patch -p1 < /inputs/wali.patch
