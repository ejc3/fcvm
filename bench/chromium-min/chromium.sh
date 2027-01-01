#!/bin/sh
# The browser under test. CM_PRELOAD=1 reads its files into the guest's page cache first, so that a clone finds them in the snapshot;
# CM_PRELOAD=touched reads only the runs of pages in /opt/shell/touched.list, which touched.sh recorded.
D="${CM_SHELL:-/opt/shell}" # a test names another directory
B="$(ls -d "$D/chrome-headless-shell" "$D/headless_shell" 2>/dev/null | head -1)"
if [ "${CM_PRELOAD:-}" = touched ] && [ "${1:-}" != --version ]; then
    # Read-ahead off (POSIX_FADV_RANDOM), or each run would bring its neighbours.
    # A listed file that is not there ends the browser when it is one of the browser's own. A library or a font of the base image
    # may be named otherwise in a later build of that image: it is passed over, and said.
    CM_DIR="$D/" perl -e 'my $nr = (`uname -m` =~ /aarch64/) ? 223 : 221; my ($at, $fh, $n, %gone) = ("", undef, 0);
        while (<STDIN>) { chomp; my ($p, $a, $c) = split /\t/;
            next if $gone{$p};
            if (!-e $p && index($p, $ENV{CM_DIR}) != 0) { $gone{$p} = 1; print STDERR "not preloaded: $p\n"; next; }
            if ($p ne $at) { open($fh, "<:raw", $p) or die "$p: $!"; syscall($nr, fileno($fh), 0, 0, 1) == 0 or die "fadvise: $!"; $at = $p; }
            sysseek($fh, $a * 4096, 0); my $left = $c * 4096; while ($left > 0) { my $g = sysread($fh, my $b, $left > 131072 ? 131072 : $left); die "$p: $!" unless defined $g; last unless $g; $left -= $g; $n += $g; } }
        printf STDERR "preloaded %.1f MiB\n", $n / 1048576;' < "$D/touched.list" || exit 1
elif [ -n "${CM_PRELOAD:-}" ] && [ "${1:-}" != --version ]; then
    L="$(dirname "$(ldd "$B" | awk '/libnss3/{print $3}')")"
    find "$D" -maxdepth 1 -type f -exec cat {} + > /dev/null || exit 1
    cat $(ldd "$B" | awk '$3 ~ /^\//{print $3}') > /dev/null || exit 1
    find "$L" \( -name 'libsoftokn3.so' -o -name 'libfreebl*.so' -o -name 'libnssckbi.so' \) -exec cat {} + > /dev/null || exit 1
    find -L /usr/share/fonts -type f -exec cat {} + > /dev/null || exit 1
fi
exec "$B" "$@"
