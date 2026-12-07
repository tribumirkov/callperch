#!/usr/bin/env python3
"""Exercise the actual policies in an offline, disposable Linux namespace."""

import errno
import json
from pathlib import Path
import socket
import struct
import subprocess
import sys


HERE = Path(__file__).resolve().parent
PORTS = (53, 3478, 8443)
UPLINK_MTU = 1280
NAMESPACES = ("browser", "router", "public", "neighbor")
INSTALL = [
    sys.executable, str(HERE / "install.py"),
    "--router-ns", "router", "--browser-ns", "browser",
    "--router-link", "edge", "--browser-link", "eth0",
    "--uplink", "uplink", "--address", "10.77.0.2", "--deny", "9.9.9.10/32",
]


def run(*command, **kwargs):
    return subprocess.run(command, check=True, text=True, **kwargs)


def ns(name, *command, **kwargs):
    return run("ip", "netns", "exec", name, *command, **kwargs)


def pair(left_ns, left, right_ns, right):
    ns(left_ns, "ip", "link", "add", left, "type", "veth", "peer", "name", right,
       "netns", right_ns)


def assign(name, device, address):
    options = ["nodad"] if ":" in address else []
    ns(name, "ip", "address", "add", address, "dev", device, *options)


def up(name, device):
    ns(name, "ip", "link", "set", device, "up")


def serve(addresses):
    import selectors

    with selectors.DefaultSelector() as selector:
        for address in addresses:
            for port in PORTS:
                for kind in (socket.SOCK_STREAM, socket.SOCK_DGRAM):
                    family = socket.AF_INET6 if ":" in address else socket.AF_INET
                    sock = socket.socket(family, kind)
                    sock.bind((address, port))
                    if kind == socket.SOCK_STREAM:
                        sock.listen()
                    selector.register(sock, selectors.EVENT_READ)

        print("ready", flush=True)
        while True:
            for key, _ in selector.select():
                sock = key.fileobj
                if sock.type == socket.SOCK_STREAM:
                    conn, _ = sock.accept()
                    with conn:
                        conn.sendall(b"ok")
                else:
                    _, peer = sock.recvfrom(1024)
                    sock.sendto(b"ok", peer)


def probe(address, port, transport):
    family = socket.AF_INET6 if ":" in address else socket.AF_INET
    kind = socket.SOCK_STREAM if transport == "tcp" else socket.SOCK_DGRAM
    try:
        with socket.socket(family, kind) as sock:
            sock.settimeout(0.35)
            sock.connect((address, int(port)))
            if kind == socket.SOCK_DGRAM:
                sock.send(b"fixture")
            return sock.recv(2) == b"ok"
    except OSError:
        return False


def browser_probe(*args):
    return ns(
        "browser", "setpriv", "--reuid=65534", "--regid=65534", "--clear-groups",
        "--bounding-set=-all", "--no-new-privs",
        sys.executable, str(HERE / "fixture.py"), *args,
        stdout=subprocess.PIPE,
    )


def expect(allowed, address, port=8443, transport="tcp"):
    result = browser_probe("probe", address, str(port), transport)
    if result.stdout.strip() != ("allowed" if allowed else "blocked"):
        raise AssertionError(f"{address}:{port}/{transport}: {result.stdout.strip()}")
    print(f"{result.stdout.strip()} {address}:{port}/{transport}")


def probe_pmtu():
    # Linux IPv4 socket options. Require the actual ICMP error and advertised
    # MTU from the error queue, since an oversized datagram can also time out.
    ip_mtu_discover, ip_pmtudisc_do, ip_recverr = 10, 2, 11
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as sock:
        sock.settimeout(2)
        sock.setsockopt(socket.IPPROTO_IP, ip_mtu_discover, ip_pmtudisc_do)
        sock.setsockopt(socket.IPPROTO_IP, ip_recverr, 1)
        sock.connect(("9.9.9.9", 3478))
        sock.send(b"x" * 1400)
        _, ancillary, _, _ = sock.recvmsg(1500, socket.CMSG_SPACE(32), socket.MSG_ERRQUEUE)
        for level, kind, data in ancillary:
            if (level, kind) == (socket.IPPROTO_IP, ip_recverr):
                error, origin, icmp_type, code, _, mtu, _ = struct.unpack_from("=IBBBBII", data)
                if (error, origin, icmp_type, code, mtu) == (errno.EMSGSIZE, 2, 3, 4, UPLINK_MTU):
                    print(f"received IPv4 ICMP fragmentation-needed with MTU {mtu}")
                    return
        raise AssertionError(f"expected ICMP fragmentation-needed with MTU {UPLINK_MTU}: {ancillary!r}")


def fixture():
    # The outer container/namespace must have no network uplink.
    outer_links = json.loads(run("ip", "-j", "link", "show", capture_output=True).stdout)
    if {link["ifname"] for link in outer_links if "UP" in link["flags"]} - {"lo"}:
        raise RuntimeError("run the fixture in an offline Linux namespace")

    created = []
    servers = []
    try:
        for name in NAMESPACES:
            run("ip", "netns", "add", name)
            created.append(name)
            up(name, "lo")

        pair("router", "edge", "browser", "eth0")
        pair("router", "uplink", "public", "eth0")
        for name, device in (("router", "uplink"), ("public", "eth0")):
            ns(name, "ip", "link", "set", "dev", device, "mtu", str(UPLINK_MTU))
        pair("router", "other", "neighbor", "eth0")
        assign("router", "edge", "10.77.0.1/30")
        assign("browser", "eth0", "10.77.0.2/30")
        assign("router", "uplink", "9.9.9.1/24")
        assign("public", "eth0", "9.9.9.9/24")
        assign("router", "other", "11.0.0.1/24")
        assign("neighbor", "eth0", "11.0.0.2/24")
        for addr in ("9.9.9.10", "9.9.9.11", "169.254.169.254", "168.63.129.16", "192.168.10.1"):
            assign("public", "lo", f"{addr}/32")
        assign("router", "edge", "2001:4860:77::1/64")
        assign("router", "uplink", "2001:4860:88::1/64")
        assign("public", "eth0", "2001:4860:88::2/64")
        ns("router", "sysctl", "-qw", "net.ipv6.conf.all.forwarding=1")
        assign("router", "lo", "8.8.8.8/32")
        assign("router", "lo", "8.8.4.4/32")

        for name, device in (
            ("router", "uplink"), ("public", "eth0"), ("router", "other"), ("neighbor", "eth0"),
        ):
            up(name, device)
        ns("public", "ip", "-6", "route", "add", "default", "via", "2001:4860:88::1")
        for name, gateway in (
            ("public", "9.9.9.1"), ("neighbor", "11.0.0.1"),
        ):
            ns(name, "ip", "route", "add", "default", "via", gateway)
        ns("router", "ip", "route", "add", "default", "via", "9.9.9.9")
        ns("router", "sysctl", "-qw", "net.ipv4.ip_forward=1")

        ns("router", "nft", "-f", "-", input="""
table ip fixture_nat {
    chain pre {
        type nat hook prerouting priority dstnat;
        ip daddr 8.8.4.4 dnat to 9.9.9.9
        ip daddr 9.9.9.11 dnat to 9.9.9.9
    }
    chain post {
        type nat hook postrouting priority srcnat;
        oifname "uplink" masquerade
    }
}
""")

        for name, addresses in (
            ("browser", ["127.0.0.1", "127.0.0.11", "::1", "10.77.0.2"]),
            ("router", ["8.8.8.8", "10.77.0.1"]),
            ("public", ["9.9.9.9", "9.9.9.10", "169.254.169.254", "168.63.129.16",
                        "192.168.10.1", "2001:4860:88::2"]),
            ("neighbor", ["11.0.0.2"]),
        ):
            server = subprocess.Popen(
                ["ip", "netns", "exec", name, sys.executable, str(__file__), "serve", *addresses],
                stdout=subprocess.PIPE, text=True,
            )
            servers.append(server)
            if server.stdout.readline().strip() != "ready":
                raise RuntimeError(f"fixture listener failed in {name}")

        expect(True, "::1")

        # The installer refuses a live veth before loading either policy.
        up("router", "edge")
        refused = subprocess.run(INSTALL, capture_output=True, text=True)
        if refused.returncode == 0 or "expected a down" not in refused.stderr:
            raise AssertionError(refused.stderr)
        ns("router", "ip", "link", "set", "edge", "down")
        # A failed second policy transaction must leave both links down.
        ns("browser", "nft", "add", "table", "inet", "callperch_browser")
        refused = subprocess.run(INSTALL, capture_output=True, text=True)
        if refused.returncode == 0:
            raise AssertionError("installer accepted an existing browser policy table")
        for name, device in (("router", "edge"), ("browser", "eth0")):
            state = ns(name, "ip", "-j", "link", "show", "dev", device, capture_output=True)
            if "UP" in json.loads(state.stdout)[0]["flags"]:
                raise AssertionError(f"link activated after policy failure: {name}/{device}")
        ns("router", "nft", "delete", "table", "inet", "callperch_egress")
        ns("browser", "nft", "delete", "table", "inet", "callperch_browser")
        print("verified startup failure keeps the browser link down")

        run(*INSTALL)
        for scope in ("all", "default", "lo", "eth0"):
            state = ns("browser", "sysctl", "-n", f"net/ipv6/conf/{scope}/disable_ipv6",
                       capture_output=True)
            if state.stdout.strip() != "1":
                raise AssertionError(f"IPv6 still enabled on {scope}")
        ns("browser", "ip", "route", "add", "default", "via", "10.77.0.1")

        for transport, port in (("tcp", 53), ("udp", 53), ("tcp", 8443), ("udp", 3478)):
            expect(True, "9.9.9.9", port, transport)
        pmtu = browser_probe("pmtu")
        print(pmtu.stdout.strip())
        expect(True, "127.0.0.1")
        expect(False, "127.0.0.1", 53, "udp")
        expect(False, "127.0.0.11", 53, "udp")
        for address in (
            "10.77.0.1", "192.168.10.1", "169.254.169.254", "168.63.129.16",
            "8.8.8.8", "8.8.4.4", "11.0.0.2", "9.9.9.10", "9.9.9.11",
            "::1", "::ffff:169.254.169.254", "2001:4860::1",
        ):
            expect(False, address)

        ns("browser", "sysctl", "-qw", "net/ipv6/conf/lo/disable_ipv6=0")
        ns("browser", "sysctl", "-qw", "net/ipv6/conf/eth0/disable_ipv6=0")
        assign("browser", "eth0", "2001:4860:77::2/64")
        ns("browser", "ip", "-6", "route", "add", "default", "via", "2001:4860:77::1")
        # Resolve the fixture gateway statically so the router receives an IPv6
        # TCP probe even when it discards IPv6 neighbor discovery.
        state = ns("router", "ip", "-j", "link", "show", "dev", "edge", capture_output=True)
        mac = json.loads(state.stdout)[0]["address"]
        ns("browser", "ip", "-6", "neigh", "replace", "2001:4860:77::1",
           "lladdr", mac, "nud", "permanent", "dev", "eth0")
        expect(False, "::1")
        expect(False, "2001:4860:88::2")

        # Verify router enforcement independently of the browser rules.
        ns("browser", "nft", "delete", "table", "inet", "callperch_browser")
        expect(True, "::1")
        expect(False, "2001:4860:88::2")
        expect(True, "127.0.0.11", 53, "udp")
        local_output = ns("router", sys.executable, str(HERE / "fixture.py"),
                          "probe", "10.77.0.2", "8443", "udp", capture_output=True)
        if local_output.stdout.strip() != "blocked":
            raise AssertionError("router-local UDP reached the browser")
        print("blocked router-local UDP to browser")
        for address in ("10.77.0.1", "169.254.169.254", "8.8.8.8", "8.8.4.4",
                        "11.0.0.2", "9.9.9.10", "9.9.9.11"):
            expect(False, address)
        counters = ns("router", "nft", "-j", "list", "table", "inet", "callperch_egress",
                      capture_output=True).stdout
        used = {
            rule["comment"]
            for entry in json.loads(counters)["nftables"]
            if (rule := entry.get("rule")) and "comment" in rule
            and any(expr.get("counter", {}).get("packets") for expr in rule["expr"])
        }
        required = {
            "blocked destination", "host or non-unicast route", "other network",
            "destination NAT", "IPv6 or other non-IPv4", "other router output to browser",
        }
        if missing := required - used:
            raise AssertionError(f"missing router drop evidence: {sorted(missing)}")
        print("verified independent router drops for blocked destinations, host routes, other networks, DNAT and IPv6")
    finally:
        for server in servers:
            server.terminate()
            server.wait(timeout=5)
        for name in reversed(created):
            run("ip", "netns", "delete", name)


if __name__ == "__main__":
    if len(sys.argv) > 1 and sys.argv[1] == "serve":
        serve(sys.argv[2:])
    elif len(sys.argv) > 1 and sys.argv[1] == "probe":
        print("allowed" if probe(*sys.argv[2:]) else "blocked")
    elif len(sys.argv) > 1 and sys.argv[1] == "pmtu":
        probe_pmtu()
    else:
        fixture()
