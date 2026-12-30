# Deploy Anki

Choose [Docker](#docker), [Compose](#docker-compose) or a [Debian package](#debian-and-ubuntu) for the server and web UI. For a local agent, see [Homebrew and Cargo](../README.md#install).

## Docker

Run the public amd64 or arm64 image with a persistent volume and local-only port. To pin a signed digest, [verify the release](#verify-a-release) first.

```sh
docker run -d --name anki \
  --restart unless-stopped \
  -p 127.0.0.1:7391:7391 \
  -v anki-data:/var/lib/anki \
  ghcr.io/primexz/anki:v1.1.1
```

Check the server and retrieve the owner token in a private terminal. Use it to sign in at [127.0.0.1:7391](http://127.0.0.1:7391/).

```sh
docker exec anki anki-full status
docker exec anki cat /var/lib/anki/owner.token
```

## Docker Compose

Download [compose.yaml](compose.yaml) alone and run this in the same directory with Compose v2. It uses `ghcr.io/primexz/anki:v1.1.1` by default. To override it, export `ANKI_IMAGE` with a full image reference before starting.

```sh
docker compose up -d --wait
docker compose exec -T anki anki-full status
```

For local sign-in, read the token privately with `docker compose exec -T anki cat /var/lib/anki/owner.token`. Compose manages its own volume, separate from the `docker run` example.

**HTTPS** requires a recent Compose v2 with inline configs and `!reset`. Save [https.yaml](https.yaml) and [Caddyfile](Caddyfile) alongside `compose.yaml`. Point a [dedicated hostname](../SECURITY.md#protect-access) at the host, allow TCP 80 and 443 and keep port 7391 private. Replace the example name.

```sh
export ANKI_HOST=memory.example.org
export COMPOSE_FILE=compose.yaml:https.yaml
docker compose up -d --wait
```

Check `/ready` on your HTTPS origin.

**Local builds require the `deploy/compose.build.yaml` overlay.** Run from the repository root.

```sh
unset ANKI_IMAGE
export COMPOSE_FILE=deploy/compose.yaml:deploy/compose.build.yaml
docker compose up --build -d --wait
```

## Debian and Ubuntu

Use Debian 13 or Ubuntu 24.04+ with systemd. In [GitHub Releases](https://github.com/Primexz/anki/releases), choose a tag that includes `primexz-anki-client_VERSION_ARCH.deb` or `primexz-anki-full_VERSION_ARCH.deb`. The version omits the leading `v`. Match `amd64` or `arm64` to `dpkg --print-architecture`.

Download that package, `SHA256SUMS` and `SHA256SUMS.sigstore.json` from the same release into an empty directory. Confirm the repository and tag independently. Replace `X.Y.Z` with the plain version. This checks the signature with Cosign 3 and the exact package checksum before running apt.

```sh
version=X.Y.Z
variant=client  # Choose full for the server and systemd service.
package="primexz-anki-${variant}_${version}_$(dpkg --print-architecture).deb"
identity="https://github.com/Primexz/anki/.github/workflows/release.yml@refs/tags/v$version"
cosign verify-blob --bundle SHA256SUMS.sigstore.json \
  --certificate-identity "$identity" \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com SHA256SUMS &&
  awk -v file="$package" '$2 == file { print }' SHA256SUMS | sha256sum --check - &&
  sudo apt install "./$package"
```

The client package installs `anki-client` without creating a service account or starting a server. Continue to [agent clients](#agent-clients).

The full package starts `anki-full.service` at installation and enables it at boot. It runs as `primexz-anki` and keeps `owner.token`, `config.toml` and the database in `/var/lib/anki`.

### Check the service

**Before signing in or running any authenticated CLI command**, confirm which process owns the port. The CLI sends a bearer token even for `status`.

```sh
systemctl is-enabled anki-full.service
systemctl is-active anki-full.service
systemctl show -p MainPID anki-full.service
sudo ss -ltnp 'sport = :7391'
```

Continue only if the service is `active` and the sole listener is `127.0.0.1:7391` with a `pid=` matching the nonzero `MainPID`. Otherwise stop and resolve the conflict. Repeat this check after a restart.

Run admin commands as the service user. Keep both variables set so `ANKI_URL` overrides any saved `client.url` and targets the verified listener. The binary name avoids a conflict with the flashcard app.

```sh
sudo -u primexz-anki env ANKI_HOME=/var/lib/anki \
  ANKI_URL=http://127.0.0.1:7391 /usr/bin/anki-full status
```

For sign-in at [127.0.0.1:7391](http://127.0.0.1:7391/), read the token privately with `sudo -u primexz-anki cat /var/lib/anki/owner.token`.

## Agent clients

Install `anki-client` using [Homebrew or Cargo](../README.md#install), the Debian package or a signed archive. Create a separate credential for each trusted machine on the server.

- Docker — `docker exec anki anki-full token create workstation`
- Compose — `docker compose exec -T anki anki-full token create workstation`
- Debian — [Check the service](#check-the-service), then replace `status` with `token create workstation` in the admin command.

On the workstation, run `anki-client connect https://memory.example.org` and paste just the token at the prompt. For automation, use `--token-stdin` with a private input stream. Use `anki-client doctor` to verify access, then [connect your agent](../README.md#connect-an-agent).

### Manual configuration

Create `~/.anki-client/` with mode `0700`. Write the issued token to `agent.token` and the following settings to `config.toml`, both with mode `0600`.

```toml
[client]
url = "https://memory.example.org"
```

Use the HTTPS origin without `/api/1.0`. CLI, MCP and hooks read these files automatically. Optional `ANKI_HOME`, `ANKI_URL` and `ANKI_TOKEN` overrides take precedence. Keep the owner token on the server.

## Verify a release

Confirm the repository and tag independently on [GitHub Releases](https://github.com/Primexz/anki/releases). Use Cosign 3 in an empty directory and stop on any mismatch. For a `.deb`, use the [package verification steps](#debian-and-ubuntu).

<details>
<summary>Verify an archive or Docker image</summary>

For a native archive, match `uname -s` and `uname -m` to an archive target.

| Platform | x86_64 | ARM64 |
| --- | --- | --- |
| Linux (glibc) | `x86_64-unknown-linux-gnu` | `aarch64-unknown-linux-gnu` |
| macOS | — | `aarch64-apple-darwin` |

macOS builds lack Apple notarization. Download `build.json`, `dependencies.spdx.json`, `image.txt`, `SHA256SUMS` and `SHA256SUMS.sigstore.json` from the same release. For a native install, download the archive too. Adjust the example tag.

```sh
set -eu
repo=Primexz/anki
tag=v1.1.1
identity="https://github.com/$repo/.github/workflows/release.yml@refs/tags/$tag"
issuer=https://token.actions.githubusercontent.com

cosign verify-blob --bundle SHA256SUMS.sigstore.json \
  --certificate-identity "$identity" --certificate-oidc-issuer "$issuer" SHA256SUMS
for file in build.json dependencies.spdx.json image.txt
do
  awk -v file="$file" '$2 == file { print }' SHA256SUMS | shasum -a 256 -c -
done
cosign verify --certificate-identity "$identity" --certificate-oidc-issuer "$issuer" \
  "$(cat image.txt)"
```

For Docker, use the verified digest from `image.txt` in place of the image tag or set `export ANKI_IMAGE="$(cat image.txt)"` for Compose.

For a native install, adjust the target and verify the archive in the same shell.

```sh
target=x86_64-unknown-linux-gnu
bin=anki-client  # Or anki-full
archive="$bin-$tag-$target.tar.gz"
awk -v file="$archive" '$2 == file { print }' SHA256SUMS | shasum -a 256 -c -
tar -xzf "$archive"
cd "$bin-$tag-$target"
"./$bin" --version
```

Install from the extracted directory. Save the PATH setting in your shell profile.

```sh
mkdir -p "$HOME/.local/bin"
install -m 755 "./$bin" "$HOME/.local/bin/$bin"
export PATH="$HOME/.local/bin:$PATH"
"$bin" --version
```

</details>

## Backup and restore

Back up the running server as owner. On Debian or Ubuntu, [check the service](#check-the-service) first. For live backups and production restores, reuse that admin command with both `ANKI_HOME` and `ANKI_URL`. Replace only `status` with the `backup …` arguments below.

Replace `FILE` with the returned snapshot filename on the server.

```sh
anki-full backup create
anki-full backup verify FILE
```

For Docker, prefix both commands with `docker exec anki` and copy the verified snapshot with `docker cp anki:/var/lib/anki/backups/FILE ./private/`. For Compose, use `docker compose exec -T anki` and `docker compose cp` in the same project. Deleting the volume destroys data and local backups.

Encrypt snapshots before sending them off-site. Keep keys separate and independently record the encrypted file's SHA-256 digest. Verify it before decrypting. Protect configuration separately.

Rehearse the restore first. In a separate shell, export a fresh private absolute path as `ANKI_HOME`, unset `ANKI_TOKEN` and run `anki-full init`. After restoring, use `anki-full serve --bind 127.0.0.1:17391` on an unused port. In another shell, unset `ANKI_TOKEN` and export the same temporary `ANKI_HOME` and `ANKI_URL=http://127.0.0.1:17391` before checking records.

**Restore offline.** Stop writes and the server. Preserve the entire home, including SQLite sidecars. Never copy a live database alone or delete a WAL to force restore. Run `anki-full backup restore /absolute/path/to/snapshot.db` locally, then restart.

On Debian or Ubuntu, run `sudo systemctl stop anki-full.service` before restoring as the service user. After success, run `sudo systemctl start anki-full.service` and [check the service](#check-the-service) again.

For a verified snapshot in the Docker volume, substitute its filename and use the same image.

```sh
set -eu
docker stop anki
docker run --rm -v anki-data:/var/lib/anki ghcr.io/primexz/anki:v1.1.1 \
  backup restore /var/lib/anki/backups/FILE
docker start anki
```

For Compose, reuse the same project, files, hostname and image.

```sh
set -eu
docker compose stop anki
docker compose run --rm --no-deps anki backup restore /var/lib/anki/backups/FILE
docker compose up -d --no-build --wait
```

Check status, search and revisions before reconnecting clients. Restore retains the target owner token, discards agent credentials and pauses external review. Issue fresh agent tokens and check consent and usage before `anki-full maintenance resume`.

For a mistaken merge, try `anki-full undo MERGE_ID`. Purging the source permanently deletes its history and leaves copied text in the target and backups.
