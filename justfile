name := "clip-vault"
appid := "io.github.dev_learner_supreme.ClipVault"

# Build and test
test:
    cargo test

build:
    cargo build --release

check:
    cargo clippy --all-targets -- -D warnings

# Install for the current user only
install-user: build
    install -Dm0755 target/release/clip-vault ~/.local/bin/clip-vault
    install -Dm0644 resources/io.github.dev_learner_supreme.ClipVault.desktop ~/.local/share/applications/io.github.dev_learner_supreme.ClipVault.desktop

uninstall-user:
    rm -f ~/.local/bin/clip-vault
    rm -f ~/.local/share/applications/io.github.dev_learner_supreme.ClipVault.desktop
