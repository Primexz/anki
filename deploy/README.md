# Deploy Anki

## Verify a release

Check [GitHub Releases](https://github.com/Primexz/anki/releases) or [build from source](../CONTRIBUTING.md#build-from-source). **Verify the archive or container image before installing it.** Confirm the repository and tag independently.

<details>
<summary>Choose a platform, verify signatures and checksums, and install Anki</summary>

Match `uname -s` and `uname -m` to an archive target.

| Platform | x86_64 | ARM64 |
| --- | --- | --- |
| Linux (glibc) | `x86_64-unknown-linux-gnu` | `aarch64-unknown-linux-gnu` |
| macOS (Darwin) | `x86_64-apple-darwin` | `aarch64-apple-darwin` |

macOS builds lack Apple notarization. Download the archive, `build.json`, `dependencies.spdx.json`, `image.txt`, `SHA256SUMS` and `SHA256SUMS.sigstore.json` into an empty directory. Run there with Cosign 3. Replace the example tag and target. Stop on any mismatch.

```sh
set -eu
repo=Primexz/anki
tag=v1.0.0
target=x86_64-unknown-linux-gnu
archive="anki-$tag-$target.tar.gz"
identity="https://github.com/$repo/.github/workflows/release.yml@refs/tags/$tag"
issuer=https://token.actions.githubusercontent.com

cosign verify-blob --bundle SHA256SUMS.sigstore.json \
  --certificate-identity "$identity" --certificate-oidc-issuer "$issuer" SHA256SUMS
for file in "$archive" build.json dependencies.spdx.json image.txt
do
  awk -v file="$file" '$2 == file { print }' SHA256SUMS | shasum -a 256 -c -
done
cosign verify --certificate-identity "$identity" --certificate-oidc-issuer "$issuer" \
  "$(cat image.txt)"
tar -xzf "$archive"
cd "anki-$tag-$target"
./anki --version
```

[Back up](#backup-and-restore) before replacing an installation. For native use, install from the extracted directory. Persist the PATH setting in your shell profile.

```sh
mkdir -p "$HOME/.local/bin"
install -m 755 ./anki "$HOME/.local/bin/anki"
export PATH="$HOME/.local/bin:$PATH"
anki --version
```

</details>

## Docker

Use recent Compose v2 with inline configs and `!reset`. Run from the checkout root. Choose [local HTTP](compose.yaml) on `127.0.0.1:7391` or [HTTPS](https.yaml) through [Caddy](Caddyfile).

```sh
export COMPOSE_FILE=deploy/compose.yaml
```

For HTTPS instead, point a [dedicated hostname](../SECURITY.md) at the host, allow TCP 80 and 443 and keep port 7391 private. Replace the example name.

```sh
export ANKI_HOST=memory.example.org
export COMPOSE_FILE=deploy/compose.yaml:deploy/https.yaml
```

Build locally with `ANKI_IMAGE` unset.

```sh
docker compose up --build -d --wait
```

Alternatively, export `ANKI_IMAGE` as the full verified digest reference from `image.txt` and run `docker compose pull anki && docker compose up -d --no-build --wait`.

Check `docker compose exec -T anki anki status` and `/ready` on your origin. For sign-in, run `docker compose exec -T anki cat /var/lib/anki/owner.token` in a private terminal. Remote clients use the HTTPS origin as `ANKI_URL`.

## Backup and restore

As owner, back up the running server. Replace `FILE` with the returned snapshot filename on the server.

```sh
anki backup create
anki backup verify FILE
```

For Docker, reuse the same Compose project, files, hostname and image. Prefix both commands with `docker compose exec -T anki`. Copy the verified snapshot into private staging with `docker compose cp anki:/var/lib/anki/backups/FILE ./private/`. Deleting the volume destroys data and local backups.

Encrypt snapshots before sending them off-site. Keep keys separate and independently record the encrypted file's SHA-256 digest. Verify it before decrypting. Protect configuration separately.

Rehearse the restore first. In a separate shell, export a fresh private absolute path as `ANKI_HOME`, unset `ANKI_TOKEN` and run `anki init`. After restoring, use `anki serve --bind 127.0.0.1:17391` on an unused port. In another shell, unset `ANKI_TOKEN` and export the same temporary `ANKI_HOME` and `ANKI_URL=http://127.0.0.1:17391` before checking records.

**Restore offline.** Stop writes and the server. Preserve the entire home, including SQLite sidecars. Never copy a live database alone or delete a WAL to force restore. Run `anki backup restore /absolute/path/to/snapshot.db` locally, then restart. For Docker with a verified snapshot in the volume, substitute its filename.

```sh
set -eu
docker compose stop anki
docker compose run --rm --no-deps anki backup restore /var/lib/anki/backups/FILE
docker compose up -d --no-build --wait
```

Check status, search and revisions before reconnecting clients. Restore retains the target owner token, discards agent credentials and pauses external review. Issue fresh agent tokens and check consent and usage before `anki maintenance resume`.

To roll back, preserve the upgraded home. Restore the pre-upgrade snapshot with the previous version into a fresh home or volume. Reconcile later writes separately.

For a mistaken merge, try `anki undo MERGE_ID`. Purging the source permanently deletes its history and leaves copied text in the target and backups.
