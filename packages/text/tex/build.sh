set -eu

echo 'building tex' > /proc/fix/log

. /inputs/prepare.sh
cd /build/tex/texk
cp -R /configuration/. .
cd kpathsea
sh ./config.status
make -j"$PACKAGE_JOBS" -o Makefile -o config.status libkpathsea.la
cd ../web2c
sh ./config.status
(cd web2c && sh ./config.status)
make -j"$PACKAGE_JOBS" -o Makefile -o config.status \
    AM_MAKEFLAGS='-o Makefile -o config.status -o ../config.status' \
    tex dvitype pltotf pooltype tftopl

texmf=/usr/share/texmf
runtime="/out$texmf"
mkdir -p /out/usr/bin "$runtime/web2c"
install -m 0755 tex dvitype pltotf pooltype tftopl /out/usr/bin/
cp tex.pool "$runtime/web2c/"
tar -xmJf /inputs/plain.tar.xz -C "$runtime" --no-same-permissions --no-same-owner \
    tex/plain/base/plain.tex tex/plain/config/tex.ini
tar -xmJf /inputs/hyphen-base.tar.xz -C "$runtime" --no-same-permissions --no-same-owner \
    tex/generic/hyphen/hyphen.tex
for archive in cm knuth-lib; do
    tar -xmJf "/inputs/$archive.tar.xz" -C "$runtime" --no-same-permissions \
        --no-same-owner
done
rm -rf "$runtime/tlpkg"

cat > "$runtime/web2c/texmf.cnf" <<EOF
TEXMF = $texmf
EOF
cat >> "$runtime/web2c/texmf.cnf" <<'EOF'
TEXINPUTS = .:$TEXMF/tex//
TFMFONTS = .:$TEXMF/fonts/tfm//
TEXFORMATS = .:$TEXMF/web2c
TEXPOOL = .:$TEXMF/web2c
MKTEXTFM = 0
EOF
cd /tmp
TEXMFCNF="$runtime/web2c" TEXMF="$runtime" /out/usr/bin/tex \
    -ini -interaction=nonstopmode -halt-on-error tex.ini
mv tex.fmt "$runtime/web2c/"
