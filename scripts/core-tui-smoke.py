#!/usr/bin/env python3
"""Exercise the Core-backed TUI in a disposable Unix session."""

import argparse
import errno
import fcntl
import json
import os
from pathlib import Path
import pty
import re
import select
import shutil
import socket
import struct
import subprocess
import tempfile
import termios
import time

ROOT = Path(__file__).resolve().parents[1]
SCREEN_CONTROL = re.compile(rb"\x1b\[[0-?]*[ -/]*[@-~]|\x1b\][^\x07]*?(?:\x07|\x1b\\)")


def wait_for(description, probe, drain=lambda: None):
    deadline = time.monotonic() + 15
    while time.monotonic() < deadline:
        drain()
        if result := probe():
            return result
        time.sleep(0.05)
    raise RuntimeError(f"Timed out waiting for {description}")


def rpc(path, method, **params):
    request = {"jsonrpc": "2.0", "id": 1, "method": method, "params": params}
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as connection:
        connection.settimeout(5)
        connection.connect(str(path))
        connection.sendall(json.dumps(request).encode() + b"\n")
        with connection.makefile("rb") as replies:
            reply = json.loads(replies.readline())
    if "error" in reply:
        raise RuntimeError(f"{method}: {reply['error']}")
    return reply["result"]


class Tui:
    def __init__(self, command, env, folder):
        self.fd, slave = pty.openpty()
        self.output = bytearray()
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 32, 110, 0, 0))
        try:
            self.process = subprocess.Popen(
                command, env=env, cwd=folder, stdin=slave, stdout=slave, stderr=slave,
                start_new_session=True,
            )
        finally:
            os.close(slave)

    def drain(self):
        while select.select([self.fd], [], [], 0)[0]:
            try:
                data = os.read(self.fd, 65536)
            except OSError as error:
                if error.errno == errno.EIO:
                    break  # macOS and Linux report this when the slave closes.
                raise
            if not data:
                break
            self.output.extend(data)
            if len(self.output) > 128 * 1024:
                del self.output[:-64 * 1024]

    def send(self, data):
        self.drain()
        os.write(self.fd, data)

    def expect_text(self, text):
        needle = b"".join(text.encode().split())
        wait_for(text, lambda: needle in b"".join(SCREEN_CONTROL.sub(b"", self.output).split()), self.drain)

    def detach(self):
        self.send(b"\x02q")
        wait_for("Ctrl+B q to detach", lambda: self.process.poll() is not None, self.drain)
        assert self.process.returncode == 0, self.output[-2000:]

    def close(self):
        if self.process.poll() is None:
            self.process.terminate()
            try:
                self.process.wait(timeout=3)
            except subprocess.TimeoutExpired:
                self.process.kill()
                self.process.wait(timeout=3)
        os.close(self.fd)


def configure(folder):
    paths = {key: folder / key for key in (
        "XDG_CONFIG_HOME", "XDG_STATE_HOME", "XDG_DATA_HOME", "XDG_RUNTIME_DIR",
    )}
    for path in paths.values():
        path.mkdir(mode=0o700)
    env = {
        key: value for key, value in os.environ.items()
        if not key.startswith(("HERDR_", "HC_"))
    }
    env.update({key: str(path) for key, path in paths.items()})
    config = folder / "tui.toml"
    config.write_text("onboarding = false\n[ui]\nprompt_new_tab_name = false\n", encoding="utf-8")
    core_config = paths["XDG_CONFIG_HOME"] / "herdr-core"
    core_config.mkdir()
    (core_config / "config.toml").write_text('shell = ["/bin/sh"]\nnotes = false\n', encoding="utf-8")
    env.update(
        HC_SESSION=folder.name,
        HC_SOCKET=str(folder / "core.sock"),
        HERDR_CONFIG_PATH=str(config),
        TERM="xterm-256color",
    )
    return env


def test(binary, hc, folder):
    env = configure(folder)
    core_socket = env["HC_SOCKET"]
    command = [str(binary)]
    if binary.name not in {"hc-tui", "herdrc", "herdr-core-tui"}:
        command.append("--core")

    def run(argv, check=True):
        return subprocess.run(argv, cwd=folder, env=env, text=True, capture_output=True, check=check, timeout=10)

    def tui(*args):
        result = run([*command, *args], check=False)
        if result.returncode and "server_not_running" in result.stderr:
            return {}
        if result.returncode:
            raise RuntimeError(result.stderr or result.stdout)
        return json.loads(result.stdout)["result"]

    def terminals():
        return {row["address"]: row for row in rpc(core_socket, "terminal.list")["terminals"]}

    def make_pane(name, space, tab, weight=1):
        shell = 'printf "ready-%s\\n" "$1"; while IFS= read -r line; do printf "got-%s\\n" "$line"; done'
        terminal = rpc(core_socket, "terminal.run", argv=["/bin/sh", "-c", shell, "fixture", name],
                       cwd=str(folder), name=name, no_parent=True, no_notify=True,
                       labels={"herdr.space": space, "herdr.tab": tab})
        return {"id": name, "type": "block", "content": {"terminal": terminal["address"]},
                "size": {"weight": weight}}

    def layout(pane):
        return tui("pane", "layout", "--pane", pane["pane_id"])["layout"]["splits"]

    client = None
    try:
        run([hc, "server", "start"])
        tree = {"id": "row-a", "type": "row", "children": [
            make_pane("alpha", "space-a", "tab-a1", 2),
            {"id": "column-a", "type": "column", "size": {"weight": 1}, "children": [
                make_pane("bravo", "space-a", "tab-a1", 2),
                make_pane("charlie", "space-a", "tab-a1"),
            ]},
        ]}
        spaces = [
            {"id": "space-a", "name": "First space", "folder": str(folder), "tabs": [
                {"id": "tab-a1", "name": "First tab", "root": tree},
                {"id": "tab-a2", "name": "Second tab", "root": make_pane("delta", "space-a", "tab-a2")},
            ]},
            {"id": "space-b", "name": "Second space", "folder": str(folder), "tabs": [
                {"id": "tab-b1", "name": "Other tab", "root": make_pane("echo", "space-b", "tab-b1")},
            ]},
        ]
        rpc(core_socket, "doc.set", name="herdr-app", version=0, value={"spaces": spaces})
        client = Tui(command, env, folder)
        client.expect_text("ready-alpha")
        client.expect_text("First space")
        assert [ws["label"] for ws in tui("workspace", "list")["workspaces"]] == ["First space", "Second space"]
        tabs = tui("tab", "list")["tabs"]
        assert [tab["label"] for tab in tabs] == ["First tab", "Second tab", "Other tab"]
        panes = tui("pane", "list")["panes"]
        assert [pane.get("label") for pane in panes] == ["alpha", "bravo", "charlie", "delta", "echo"]
        splits = layout(panes[0])
        assert [split["direction"] for split in splits] == ["right", "down"], splits
        assert all(abs(split["ratio"] - 2 / 3) < 0.02 for split in splits), splits
        client.send(b"core-tui-keyboard-check\r")
        client.expect_text("got-core-tui-keyboard-check")

        late_root = make_pane("late", "space-late", "tab-late")

        def workspace(label):
            return next((ws for ws in tui("workspace", "list").get("workspaces", [])
                         if ws["label"] == label), None)

        late_ws = wait_for("terminal attached before Desktop publishes its space",
                           lambda: workspace("late"), client.drain)
        document = rpc(core_socket, "doc.get", name="herdr-app")
        spaces = document["value"]["spaces"]
        spaces[0]["name"] = "Renamed space"
        spaces.append({"id": "space-late", "name": "Late Desktop space", "folder": str(folder),
                       "tabs": [{"id": "tab-late", "root": late_root}]})
        rpc(core_socket, "doc.set", name="herdr-app", version=document["version"], value=document["value"])
        client.expect_text("Renamed space")
        late_named = wait_for("Desktop name on the already attached workspace",
                              lambda: workspace("Late Desktop space"), client.drain)
        assert late_named["workspace_id"] == late_ws["workspace_id"], late_named

        def desktop_name(space_id):
            layout = rpc(core_socket, "doc.get", name="herdr-app")["value"]
            return next(space["name"] for space in layout["spaces"] if space["id"] == space_id)

        client.send(b"\x02W")
        client.expect_text("rename workspace")
        client.send(b"\x15Named in TUI\r")
        wait_for("the local workspace rename", lambda: workspace("Named in TUI"), client.drain)
        wait_for("the TUI rename in Desktop's document",
                 lambda: desktop_name("space-a") == "Named in TUI", client.drain)
        assert desktop_name("space-b") == "Second space"
        original_addresses = set(terminals())
        tabs = tui("tab", "list")["tabs"]

        client.send(b"\x02c")
        new_tab = wait_for("Ctrl+B c to create a tab", lambda: next((
            tab for tab in tui("tab", "list")["tabs"] if tab["tab_id"] not in {t["tab_id"] for t in tabs}
        ), None), client.drain)

        def new_tab_published():
            layout = rpc(core_socket, "doc.get", name="herdr-app")["value"]
            live_addresses = set(terminals()) - original_addresses
            return any(
                tab.get("root", {}).get("content", {}).get("terminal") in live_addresses
                for space in layout["spaces"] if space["id"] == "space-a"
                for tab in space["tabs"] if tab.get("root")
            )

        # The server API can list a new tab before the TUI receives its focus frame.
        wait_for("new tab to reach the shared layout", new_tab_published, client.drain)
        client.drain()

        def new_panes():
            return [pane for pane in tui("pane", "list").get("panes", []) if pane["tab_id"] == new_tab["tab_id"]]

        client.send(b"\x02v")
        wait_for("Ctrl+B v to split the tab", lambda: len(new_panes()) == 2, client.drain)
        assert [split["direction"] for split in layout(new_panes()[0])] == ["right"]

        def shared_placement():
            live = terminals()
            made = set(live) - original_addresses
            if len(made) != 2:
                return None
            doc = rpc(core_socket, "doc.get", name="herdr-app")["value"]
            space = next(space for space in doc["spaces"] if space["id"] == "space-a")
            for tab in space["tabs"]:
                children = tab["root"].get("children", [])
                placed = {node.get("content", {}).get("terminal") for node in children}
                if placed == made and all(
                    live[address]["labels"].get("herdr.space") == "space-a"
                    and live[address]["labels"].get("herdr.tab") == tab["id"]
                    for address in made
                ):
                    return set(live), tab["id"]
            return None

        shared = wait_for("two Core terminals placed in one Desktop tab", shared_placement, client.drain)
        client.detach()
        client.close()
        client = None
        run([*command, "server", "stop"])
        assert set(terminals()) == shared[0], "Core terminals changed after stopping the TUI"

        client = Tui(command, env, folder)
        wait_for("restored two-pane tab", lambda: len(new_panes()) == 2, client.drain)
        client.expect_text("Named in TUI")
        assert [split["direction"] for split in layout(new_panes()[0])] == ["right"]
        assert shared_placement() == shared, "Core terminals or their Desktop placement changed during restart"
        client.detach()
        print("PASS: Desktop layout, live PTY I/O, keyboard tabs/splits, shared placement, and Core survival")
    except Exception:
        if client is not None:
            client.drain()
            print(f"Last TUI bytes: {client.output[-2400:]!r}")
        raise
    finally:
        if client is not None:
            client.close()
        run([*command, "server", "stop"], check=False)
        if Path(core_socket).exists():
            run([hc, "server", "stop"])


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--run", action="store_true", required=True, help="run the disposable Core smoke")
    parser.add_argument("--binary", type=Path, default=ROOT / "target/debug/herdr")
    parser.add_argument("--hc", default=shutil.which("hc"))
    args = parser.parse_args()
    if not args.hc:
        parser.error("hc is required on PATH or via --hc")
    with tempfile.TemporaryDirectory(prefix="hct-smoke-", dir="/tmp") as scratch:
        test(args.binary.resolve(), args.hc, Path(scratch))


if __name__ == "__main__":
    main()
