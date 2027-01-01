# Clip Vault

A small COSMIC panel applet that keeps clipboard history in memory only.

## Features

- Text and image clipboard history (PNG, JPEG, BMP, GIF), in memory only.
- Bounded 256 px raw RGBA thumbnails in the popup for image entries, decoded off the UI thread.
- Click an entry to put it back on the clipboard; delete or clear entries.
- Search (type to filter), pause/resume capture and private mode; `Clear` asks for confirmation.
- Refuses selections advertising `x-kde-passwordManagerHint`.
- Consistent COSMIC-style popup: fixed width, type icons/thumbnails aligned in one column, single-line ellipsized previews, flat selected row, scrollbar gutter and a keyboard hint line.
- `Super+V` registers as the toggle shortcut on first run only if the combination is unclaimed in COSMIC Settings -> Keyboard Shortcuts. The applet never replaces an existing shortcut.
- With the popup open: Up/Down moves the highlighted entry, Enter copies the highlighted entry to the clipboard and closes the popup, Escape closes. Arrow navigation scrolls the list to keep the selection visible.
- `clip-vault --toggle` opens/closes the popup on the running instance over a user-private Unix datagram socket (`$XDG_RUNTIME_DIR/clip-vault-control`, 0700 directory, 0600 sockets).

## Security and resource limits

- No network access, no subprocesses, no shell commands.
- No history is written to disk. History disappears when the process exits.
- Text entries: 256 KiB max each, 20 entries and 32 MiB total history.
- Images: 16 MiB max each; decoding is capped at 8192 px per side and 128 MiB allocation; thumbnails are at most 256 px on the longest edge.
- File-list clipboard selections are ignored.
- Native user install (no Flatpak sandbox), so there is no `--filesystem` sandbox escape surface.

## Build and install

```sh
cargo test
cargo build --release
mkdir -p ~/.local/bin ~/.local/share/applications
install -m755 target/release/clip-vault ~/.local/bin/clip-vault
install -m644 resources/io.github.dev_learner_supreme.ClipVault.desktop \
    ~/.local/share/applications/io.github.dev_learner_supreme.ClipVault.desktop
```

Then add **Clip Vault** in COSMIC Settings -> Desktop -> Panel -> Applets.

## Known limits

- History is per applet process. COSMIC runs one process per panel per output, so a
  multi-monitor setup has separate histories; `--toggle` contacts one running instance.
- Text selections keep plain text only (no HTML/RTF flavors).
- The `Super+V` shortcut spawns a short-lived `clip-vault --toggle` process (standard COSMIC `Spawn` shortcut action); the applet itself has no subprocesses.
