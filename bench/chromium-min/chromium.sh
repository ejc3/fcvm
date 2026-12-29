#!/bin/sh
# The browser under test. CM_PRELOAD=1 reads its files into the guest's page cache first, so that a clone finds them in the snapshot.
B="$(ls -d /opt/shell/chrome-headless-shell /opt/shell/headless_shell 2>/dev/null | head -1)"
if [ -n "${CM_PRELOAD:-}" ] && [ "${1:-}" != --version ]; then
    L="$(dirname "$(ldd "$B" | awk '/libnss3/{print $3}')")"
    find /opt/shell -maxdepth 1 -type f -exec cat {} + > /dev/null
    cat $(ldd "$B" | awk '$3 ~ /^\//{print $3}') > /dev/null
    find "$L" \( -name 'libsoftokn3.so' -o -name 'libfreebl*.so' -o -name 'libnssckbi.so' \) -exec cat {} + > /dev/null
    find -L /usr/share/fonts -type f -exec cat {} + > /dev/null
fi
exec "$B" "$@"
