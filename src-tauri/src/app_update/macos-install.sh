# Executed by the system shell after administrator authorization. The argument
# digest was calculated over the signature-verified download before the prompt.
set -eu
umask 077
cd /

if [ "$#" -ne 5 ]; then
    exit 1
fi
input_root=/private/tmp
case "$1" in
    whispertube-signed-update-*) token=${1#whispertube-signed-update-} ;;
    *) exit 1 ;;
esac
case "$token" in
    *[!0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz]*) exit 1 ;;
esac
[ "${#token}" -eq 24 ]

staging=$(/usr/bin/mktemp -d "$input_root/whispertube-root-update.XXXXXXXX")
trap '/bin/rm -rf -- "$staging"' EXIT

# Read at most the approved size plus one byte from a regular file. The sender
# can still write to that inode, so authenticate exactly the bytes now in staging.
/usr/bin/perl -MFcntl=O_RDONLY,O_NOFOLLOW,O_NONBLOCK -MDigest::SHA -e '
    use strict;
    use warnings;
    my ($path, $digest, $remaining) = @ARGV;
    sysopen(my $input, $path, O_RDONLY | O_NOFOLLOW | O_NONBLOCK)
        or die "Gagal membuka paket pembaruan macOS: $!\n";
    -f $input or die "Input paket pembaruan macOS bukan file reguler.\n";
    binmode(STDOUT, ":raw") or die "Gagal membuka staging pembaruan macOS: $!\n";
    my $hash = Digest::SHA->new(256);
    while ($remaining > 0) {
        my $count = sysread($input, my $bytes, $remaining < 65536 ? $remaining : 65536);
        defined($count) or die "Gagal membaca paket pembaruan macOS: $!\n";
        last if $count == 0;
        $hash->add($bytes);
        print $bytes or die "Gagal menulis staging pembaruan macOS: $!\n";
        $remaining -= $count;
    }
    close(STDOUT) or die "Gagal menyelesaikan staging pembaruan macOS: $!\n";
    $hash->hexdigest eq $digest
        or die "Paket pembaruan macOS berubah sebelum otorisasi selesai.\n";
' -- "$input_root/$1" "$2" "$5" > "$staging/package"

# Only the expected binary from the authenticated archive is written here.
# The helper verifies the package signature and version again before publishing.
/usr/bin/tar -xOzf "$staging/package" -- 'WhisperTube.app/Contents/MacOS/whispertube' > "$staging/helper"
[ -s "$staging/helper" ]
/bin/chmod 0700 "$staging/helper"
"$staging/helper" --install-whispertube-macos-update "$3" "$4"
