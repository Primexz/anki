# Build both releases.
build: build-client build-full

# No Node, web assets or inference runtime required.
build-client:
    cargo build --locked --release -p anki-client

# Embed the web UI and local embedding support.
build-full: _web
    cargo build --locked --release -p anki-full --features semantic

# Install both executables in ~/.local/bin.
install: build
    install -d "$HOME/.local/bin"
    install -m 755 target/release/anki-client target/release/anki-full "$HOME/.local/bin/"

# Set and verify the release version without committing or tagging.
bump version:
    @python3 scripts/version.py bump {{quote(version)}}

_web:
    cd web && npm ci && npm run build

# Preview the static GitHub Pages site.
site:
    cd site && npm ci && npm run dev
