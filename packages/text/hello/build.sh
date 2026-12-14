set -eu

echo 'building hello' > /proc/fix/log

. /inputs/prepare.sh
cp -R /configuration/. .
sh ./config.status
printf '\nhello-headers: $(BUILT_SOURCES) config.h\n' >> Makefile
set -- -f Makefile -j"$PACKAGE_JOBS" -o aclocal.m4 -o configure -o config.h.in -o Makefile.in -o config.h -o stamp-h1
make "$@" hello-headers
make "$@" hello
install -m 0755 hello /out/usr/bin/hello
