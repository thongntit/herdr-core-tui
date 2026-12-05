# Herdr TUI for Herdr Core

This port uses the interface, keybindings and configuration from Herdr TUI
0.9.5. It opens the running terminals from Herdr Core (`hc`) and shares those
programs with Herdr Desktop. The port supports macOS and Linux.

## Install a CI build

Install [Herdr Core (`hc`)](https://herdr.dev/core/) or use the Core that
Herdr Desktop already runs. Open a successful [Core TUI build](https://github.com/thongntit/herdr-core-tui/actions/workflows/core-tui.yml)
and download the artifact for your system.

| System | Artifact |
| --- | --- |
| macOS, Apple Silicon | `herdrc-macos-arm64` |
| macOS, Intel | `herdrc-macos-x64` |
| Linux, ARM64 | `herdrc-linux-arm64` |
| Linux, x86-64 | `herdrc-linux-x64` |

Unzip the GitHub artifact and run these commands from the extracted directory.
This example uses Apple Silicon. Substitute the archive name for your system.

```sh
tar -xzf herdrc-macos-arm64.tar.gz
shasum -a 256 -c SHA256SUMS
install -d ~/.local/bin
install -m 755 herdrc ~/.local/bin/herdrc
~/.local/bin/herdrc
```

On Linux, use `sha256sum -c SHA256SUMS` to verify the binary.

## Build from source

Install `hc`, Rust via rustup, and Zig 0.16.0. Build from this checkout.

```sh
cargo build --release --locked
./target/release/herdr --core
```

To launch it by name, install the same binary under a separate filename.

```sh
install -d ~/.local/bin
install -m 755 target/release/herdr ~/.local/bin/herdrc
herdrc
```

The port uses the normal Herdr TUI `config.toml`, including custom keys and
themes. It looks for the same Core socket as `hc`, including `HC_SESSION`
and `HC_SOCKET`. Run it on the Core host or in an SSH login to that host.

## Remote hosts

`herdrc --remote workbox` uses the classic Herdr TUI SSH bridge and
opens the classic Herdr session on `workbox`. To open the sessions shared
with Herdr Desktop on a remote Core, install the port on that Core host and
run `ssh -t workbox herdrc`.

## Shared terminals

- Core owns the programs. Detaching with the default `Ctrl+B` then `q`, or
  running `herdrc server stop`, leaves the programs available in Core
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
