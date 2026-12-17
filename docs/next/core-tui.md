# Herdr TUI for Herdr Core

`hc-tui` has its own release version. It uses the interface, keybindings and
configuration from Herdr TUI 0.9.5. Classic SSH installs use that upstream
version. The TUI opens running terminals from Herdr Core (`hc`) and shares those
programs with Herdr Desktop. The same sidebar can show Classic Herdr sessions
alongside Core spaces. The release provides a macOS build for Apple Silicon.
You can also build from source on Linux.

## Install the latest release

Use the Core that Herdr Desktop already runs or install `hc` separately.
[Herdr Core](https://herdr.dev/core/)

Install with Homebrew on Apple Silicon.

```sh
brew install thongntit/tap/hc-tui
hc-tui
```

The transition release also provides the previous `herdrc` command as an alias.
For a manual installation, download the archive and its checksum.
[GitHub Releases](https://github.com/thongntit/herdr-core-tui/releases/latest)

```sh
curl -fLO https://github.com/thongntit/herdr-core-tui/releases/latest/download/hc-tui-macos-arm64.tar.gz &&
curl -fLO https://github.com/thongntit/herdr-core-tui/releases/latest/download/hc-tui-macos-arm64.tar.gz.sha256 &&
shasum -a 256 -c hc-tui-macos-arm64.tar.gz.sha256 &&
tar -xzf hc-tui-macos-arm64.tar.gz &&
install -d ~/.local/bin &&
install -m 755 hc-tui ~/.local/bin/hc-tui &&
ln -sfn hc-tui ~/.local/bin/herdrc &&
~/.local/bin/hc-tui
```

## Build from source

To build on macOS or Linux, install `hc`, Rust via rustup, and Zig 0.16.0.
Build from this checkout.

```sh
cargo build --release --locked
./target/release/herdr --core
```

To launch it by name, install the same binary under a separate filename.

```sh
install -d ~/.local/bin
install -m 755 target/release/herdr ~/.local/bin/hc-tui
hc-tui
```

The port uses the normal Herdr TUI `config.toml`, including custom keys and
themes. It looks for the same Core socket as `hc`, including `HC_SESSION`
and `HC_SOCKET`.

## Local and remote sessions

- **Local** shows the local Core spaces shared with Herdr Desktop.
- **Local (Classic)** appears when your default local `herdr` server is running.
  Start it with `herdr` if needed.
- Run `hc machine add workbox` to add a remote running `hc`. It appears as
  **Core · workbox** even when offline or empty. Click its name to focus its
  first workspace, or use the arrow to collapse the group. To start a shell
  on an empty machine, run `hc run --on workbox --bg`.
- `hc-tui machine list` and `hc-tui machine status` include Core and Classic
  SSH machines. If both use the same name, use
  `hc-tui machine status core:workbox` to select the Core machine.
- Add a Classic SSH host to the sidebar with
  `hc-tui machine add workbox --label Workbox`. The remote needs `herdr`.
  Use `hc-tui --remote workbox` to open that Classic session directly.

## Sidebar

Open **menu → hide agents section** to give spaces the full sidebar.
Choose **show agents section** in the same menu to restore the list.
Herdr remembers this choice for the client.

## Shared terminals

- Core owns the programs. Detaching with the default `Ctrl+B` then `q`, or
  running `hc-tui server stop`, leaves the programs available in Core
  and Desktop. Closing a pane, tab or workspace ends the corresponding Core
  programs, just as closing them from Desktop does.
- The TUI imports Desktop spaces, tabs and terminal splits. Terminals created
  with `hc` without a Desktop placement also appear in the TUI.
- Space names stay in sync when you rename a space in Desktop or its
  corresponding workspace in the TUI.
- New TUI workspaces, tabs and split panes are published to the Desktop layout
  for the same Core. The port keeps focus, zoom, and changes to existing pane
  arrangements in its own view. Desktop mods and floating panes have no
  equivalent in the terminal interface.
- When a program is open in both clients, Core uses the most recently active
  client's terminal dimensions. Both clients can see output and send input.

Run the disposable Core integration test with the debug build.

```sh
cargo build --locked
python3 scripts/core-tui-smoke.py --run
```
