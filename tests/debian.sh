#!/usr/bin/env bash
# Destructive package lifecycle test for disposable GitHub-hosted VMs only.
set -Eeuo pipefail
trap 'echo "Debian lifecycle check failed at line $LINENO" >&2' ERR

fail() { echo "$*" >&2; exit 1; }
[[ $# == 1 && $1 == /*.deb && -f $1 ]] || fail "Pass one absolute .deb path"
[[ ${GITHUB_ACTIONS:-} == true && ${RUNNER_ENVIRONMENT:-} == github-hosted &&
   ${RUNNER_OS:-} == Linux && $EUID != 0 && $(uname -s) == Linux &&
   $(< /proc/1/comm) == systemd ]] || fail "Requires a disposable GitHub-hosted Linux VM"

deb=$1
pkg=primexz-anki-full
account=primexz-anki
bin=/usr/bin/anki-full
client=primexz-anki-client
client_bin=/usr/bin/anki-client
state=/var/lib/anki
unit=anki-full.service
arch=$(dpkg --print-architecture)
version=$(dpkg-deb -f "$deb" Version)
case "$arch:$(uname -m)" in
    amd64:x86_64|arm64:aarch64) ;;
    *) fail "Expected native amd64 or arm64" ;;
esac
[[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+$ && ${deb##*/} == "${pkg}_${version}_${arch}.deb" ]]
[[ $(dpkg-deb -f "$deb" Package) == "$pkg" && $(dpkg-deb -f "$deb" Architecture) == "$arch" ]]

listeners() { ss -H -ltn 'sport = :7391' | awk '{print $4}'; }
for path in "$state" "$bin" /usr/bin/anki /etc/anki /etc/systemd/system/anki-full.service.d "$client_bin"; do
    [[ ! -e $path && ! -L $path ]] || fail "Refusing existing $path"
done
if dpkg-query -W "$client" &>/dev/null || dpkg-query -W "$pkg" &>/dev/null || getent passwd "$account" >/dev/null ||
   getent group "$account" >/dev/null; then
    fail "Package or service account already exists"
fi
[[ $(systemctl show "$unit" -p LoadState --value) == not-found ]] || fail "Existing $unit"
ports=$(listeners)
[[ -z $ports ]] || fail "Port 7391 is already in use"

# Change only the package version for the first install. Upgrade to the original artifact.
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
previous="$version~ci"
dpkg --compare-versions "$previous" lt "$version"
dpkg-deb --raw-extract "$deb" "$work/root"
sed -i "s/^Version: .*/Version: $previous/" "$work/root/DEBIAN/control"
dpkg-deb --root-owner-group -Zzstd -z1 --build "$work/root" "$work/previous.deb"

run_apt() { sudo -n env DEBIAN_FRONTEND=noninteractive apt-get -y "$@"; }
cleanup() {
    rm -rf -- "$work"
    # Removing a local package without conffiles can erase its dpkg entry.
    local package
    for package in "$pkg" "$client"; do
        if dpkg-query -W "$package" &>/dev/null; then
            run_apt purge "$package"
        fi
    done
    # Removal deliberately preserves data. This VM started with no state.
    sudo -n rm -rf --one-file-system -- "$state"
}
client_deb="${deb%/*}/${client}_${version}_${arch}.deb"
[[ -s $client_deb && $(dpkg-deb -f "$client_deb" Package) == "$client" ]]
trap cleanup EXIT
run_apt --no-remove install "$client_deb"
[[ $("$client_bin" --version) == "anki-client $version" && ! -e $state && ! -e $bin ]]
[[ $(systemctl show "$unit" -p LoadState --value) == not-found ]]
if getent passwd "$account" >/dev/null || dpkg-query -L "$client" | grep -E '/systemd/|[.]service$' >/dev/null; then
    fail "The client installed service resources"
fi
run_apt --no-remove install "$work/previous.deb"
[[ $("$bin" --version) == "anki-full $version" && ! -e /usr/bin/anki ]]
# Minimal images can exclude /usr/share/doc during unpacking.
dpkg-query -L "$pkg" | grep -Fx "/usr/share/doc/$pkg/THIRD-PARTY-NOTICES.txt" >/dev/null
uid=$(id -u "$account")
(( uid > 0 && uid < 1000 ))
cd /
as_service() { sudo -n -u "$account" env -i PATH=/usr/bin:/bin ANKI_HOME="$state" "$@"; }
service_cli() { as_service "$bin" --json "$@"; }
web() { curl -qfsS --noproxy '*' --max-time 2 "http://127.0.0.1:7391$1"; }
main_pid() { systemctl show "$unit" -p MainPID --value; }
check_service() {
    [[ $(dpkg-query -W -f='${db:Status-Status} ${Version}' "$pkg") == "installed $1" ]]
    [[ $(systemctl is-enabled "$unit") == enabled ]]
    for _ in {1..40}; do
        if web /ready &>/dev/null; then break; fi
        sleep .25
    done
    web /ready >/dev/null
    systemctl is-active --quiet "$unit"
    local pid path
    pid=$(main_pid)
    [[ $(stat -c %U "/proc/$pid") == "$account" && $(listeners) == 127.0.0.1:7391 ]]
    [[ $(sudo -n readlink "/proc/$pid/exe") == "$bin" ]]
    sudo -n ss -H -ltnp 'sport = :7391' | grep -F "pid=$pid," >/dev/null
    [[ $(stat -c %U:%a "$state") == "$account:700" ]]
    for path in config.toml owner.token data/anki.db; do
        [[ $(as_service stat -c %U:%a "$state/$path") == "$account:600" ]]
    done
    service_cli status >/dev/null
    web / | grep -F 'id="root"' >/dev/null
}

check_service "$previous"
id=$(service_cli remember --shared 'Debian persistence probe' | jq -er .id)
printf '\n# Debian persistence probe\n' | as_service tee -a "$state/config.toml" >/dev/null
snapshot() { as_service sha256sum "$state/config.toml" "$state/owner.token"; }
before=$(snapshot)
check_saved() {
    check_service "$1"
    [[ $(snapshot) == "$before" ]]
    service_cli get "$id" | jq -e '.content == "Debian persistence probe"' >/dev/null
}
sudo -n systemctl restart "$unit"
check_saved "$previous"
# Both packages can coexist. Only the service account has the owner credential.
mkdir -m 700 "$work/client-home"
service_cli token create deb-test | jq -er .token |
    HOME="$work/client-home" "$client_bin" connect http://127.0.0.1:7391 --token-stdin
HOME="$work/client-home" "$client_bin" project list >/dev/null
old_pid=$(main_pid)
run_apt --no-remove install "$deb"
check_saved "$version"
[[ $(main_pid) != "$old_pid" ]]
run_apt remove "$pkg"
ports=$(listeners)
[[ -z $ports && ! -e $bin && $(snapshot) == "$before" ]]
[[ $(systemctl show "$unit" -p ActiveState --value) == inactive ]]
as_service test -s "$state/data/anki.db"
[[ $("$client_bin" --version) == "anki-client $version" ]]
run_apt remove "$client"
[[ ! -e $client_bin ]]
