# Build the standalone executable at target/release/anki.
build: _web
    cargo build --locked --release --bin anki

# Install Anki in ~/.local/bin.
install: _web
    cargo install --locked --path crates/anki --root "$HOME/.local"

_web:
    cd web && npm ci && npm run build

# Preview the static GitHub Pages site.
site:
    cd site && npm ci && npm run dev
