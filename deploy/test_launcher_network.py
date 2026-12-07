"""Exercise launcher routing and cleanup inside the offline Linux test namespace."""

import json
from pathlib import Path
import subprocess
import sys
import tempfile

from egress.fixture import assign, ns, pair, run, up
from launch import HERE, Launcher, config


class NamespaceFixture(Launcher):
    """Stand in for the offline Docker keeper using a local process and netns."""

    def create(self, role, image, entrypoint, flags, *command):
        assert role == "net" and "--network=none" in flags
        self.offline = f"{self.name}-offline"
        run("ip", "netns", "add", self.offline)
        self.keeper = subprocess.Popen(
            ["ip", "netns", "exec", self.offline, entrypoint,
             "-c", "echo ready; while :; do sleep 0.1; done", self.name],
            stdout=subprocess.PIPE, text=True,
        )
        assert self.keeper.stdout.readline().strip() == "ready"
        return "fixture-keeper"

    def inspect_state(self, _):
        return {"Pid": self.keeper.pid, "Running": self.keeper.poll() is None}


def exercise():
    links = json.loads(run("ip", "-j", "link", "show", capture_output=True).stdout)
    assert {link["ifname"] for link in links if "UP" in link["flags"]} <= {"lo"}, "offline tests only"
    created = []
    server = None
    launcher = None
    try:
        for name in ("router", "public"):
            run("ip", "netns", "add", name)
            created.append(name)
        pair("router", "uplink", "public", "eth0")
        assign("router", "uplink", "9.9.9.1/24")
        assign("public", "eth0", "9.9.9.9/24")
        up("router", "uplink")
        up("public", "eth0")
        ns("router", "sysctl", "-qw", "net.ipv4.ip_forward=1")
        server = subprocess.Popen(
            ["ip", "netns", "exec", "public", sys.executable, str(HERE / "egress/fixture.py"),
             "serve", "9.9.9.9"],
            stdout=subprocess.PIPE, text=True,
        )
        assert server.stdout.readline().strip() == "ready"
        settings = config(HERE / "launcher.example.json")
        settings.router_namespace = "router"
        settings.uplink = "uplink"
        with tempfile.TemporaryDirectory() as work:
            for _ in range(2):
                launcher = NamespaceFixture(settings)
                launcher.state = Path(work) / launcher.name
                launcher.state.mkdir()
                launcher.control = launcher.state / "control"
                launcher.control.mkdir()
                (launcher.state / "run").touch()
                try:
                    launcher.verify_router()
                    launcher.configure_network()
                    for destination, expected in (("9.9.9.9", "allowed"), ("9.9.9.1", "blocked")):
                        result = ns(
                            launcher.name, "setpriv", "--reuid=10001", "--regid=10001", "--clear-groups",
                            "--bounding-set=-all", "--no-new-privs", sys.executable,
                            str(HERE / "egress/fixture.py"), "probe", destination, "8443", "tcp",
                            capture_output=True,
                        )
                        assert result.stdout.strip() == expected
                finally:
                    if hasattr(launcher, "keeper"):
                        launcher.keeper.kill()
                        launcher.keeper.wait(timeout=5)
                    try:
                        assert launcher.cleanup()
                        assert launcher.cleanup()
                    finally:
                        if hasattr(launcher, "offline"):
                            run("ip", "netns", "delete", launcher.offline)
        print("verified isolated launcher routing, source NAT, router denial, cleanup and fresh restart")
    finally:
        if server is not None:
            server.terminate()
            server.wait(timeout=5)
        for name in reversed(created):
            run("ip", "netns", "delete", name)


if __name__ == "__main__":
    exercise()
