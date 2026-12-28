#!/usr/bin/env bash
set -euo pipefail
export LC_ALL=C

if [[ $# != 5 || ! $1 =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
    echo "Usage: $0 VERSION ANKI_FULL ANKI_CLIENT THIRD-PARTY-NOTICES.txt OUTPUT_DIR" >&2
    exit 2
fi
version=$1
packaging=$(cd "$(dirname "$0")" && pwd)
arch=$(dpkg --print-architecture)
case "$(uname -s):$arch" in
    Linux:amd64) machine='Advanced Micro Devices X86-64'; loader=/lib64/ld-linux-x86-64.so.2 ;;
    Linux:arm64) machine=AArch64; loader=/lib/ld-linux-aarch64.so.1 ;;
    *) echo "Expected a native Linux amd64 or arm64 build host" >&2; exit 1 ;;
esac

for binary in "$2" "$3"; do
    headers=$(readelf -Whl -- "$binary")
    if ! grep -Eq "^  Machine: +$machine$" <<<"$headers" ||
       ! grep -Fq "[Requesting program interpreter: $loader]" <<<"$headers"; then
        echo "Expected a Linux $arch executable: $binary" >&2
        exit 1
    fi
done
test -s "$4"
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
src=$work/primexz-anki-$version
mkdir -p "$src/debian"
cp "$packaging"/{control,rules,*.install,*.postinst,anki-full.service} "$src/debian/"
install -m 0644 "$packaging/../../LICENSE" "$src/debian/copyright"
install -m 0755 "$2" "$src/anki-full"
install -m 0755 "$3" "$src/anki-client"
install -m 0644 "$4" "$src/THIRD-PARTY-NOTICES.txt"
cat > "$src/debian/changelog" <<EOF
primexz-anki ($version) stable; urgency=medium

  * Package the upstream Anki $version release.

 -- Primexz <primexz@users.noreply.github.com>  $(date -R)
EOF

(cd "$src" && dpkg-buildpackage --build=binary --no-sign)
for variant in full client; do
    deb=primexz-anki-${variant}_${version}_${arch}.deb
    dpkg-deb --extract "$work/$deb" "$work/check-$variant"
    cmp -- "$src/anki-$variant" "$work/check-$variant/usr/bin/anki-$variant"
    install -Dm 0644 "$work/$deb" "$5/$deb"
done
