#!/usr/bin/env python3
"""Install both policies, verify IPv6 is disabled, then activate the veth."""

import argparse
import ipaddress
import json
from pathlib import Path
import re
from string import Template
import subprocess
import sys


HERE = Path(__file__).resolve().parent
# Block local and reserved IPv4 ranges plus Azure's platform virtual address.
# https://www.iana.org/assignments/iana-ipv4-special-registry
# https://learn.microsoft.com/en-us/azure/virtual-network/what-is-ip-address-168-63-129-16
BLOCKED = """
0.0.0.0/8 10.0.0.0/8 100.64.0.0/10 127.0.0.0/8 169.254.0.0/16
168.63.129.16/32 172.16.0.0/12 192.0.0.0/24 192.0.2.0/24
192.88.99.0/24 192.168.0.0/16 198.18.0.0/15 198.51.100.0/24
203.0.113.0/24 224.0.0.0/3
""".split()


def interface(value):
    if not re.fullmatch(r"[a-zA-Z0-9_][a-zA-Z0-9_.-]{0,14}", value) or value == "lo":
        raise argparse.ArgumentTypeError("expected a non-loopback Linux interface name")
    return value


def namespace(value):
    if not re.fullmatch(r"[a-zA-Z0-9_][a-zA-Z0-9_.-]{0,63}", value):
        raise argparse.ArgumentTypeError("expected a named Linux network namespace")
    return value


def run(netns, *command, rules=None):
    return subprocess.run(
        ["ip", "netns", "exec", netns, *command],
        input=rules, text=True, stdout=subprocess.PIPE, check=True,
    ).stdout


def links(netns):
    return {
        link["ifname"]: link
        for link in json.loads(run(netns, "ip", "-j", "-d", "link", "show"))
    }


def down_veth(link):
    return (
        link.get("linkinfo", {}).get("info_kind") == "veth"
        and "UP" not in link["flags"]
        and "master" not in link
    )


def install(args):
    router = links(args.router_ns)
    browser = links(args.browser_ns)
    if any(
        "UP" in link["flags"] for name, link in browser.items()
        if name != "lo"
    ):
        raise ValueError("expected a down browser link and no other active browser interfaces")
    peer = browser[args.browser_link]
    host = router[args.router_link]
    if (
        not down_veth(peer)
        or not down_veth(host)
        or peer.get("link_index") != host["ifindex"]
        or host.get("link_index") != peer["ifindex"]
        or "link_netnsid" not in peer
        or "link_netnsid" not in host
        or args.uplink not in router
        or args.uplink == args.router_link
    ):
        raise ValueError("expected a down, unbridged veth pair and a distinct uplink")

    blocked = ipaddress.collapse_addresses(
        [ipaddress.IPv4Network(prefix) for prefix in BLOCKED] + args.deny
    )
    variables = {
        "blocked": ", ".join(map(str, blocked)),
        "address": str(args.address),
        "router_link": args.router_link,
        "browser_link": args.browser_link,
        "uplink": args.uplink,
    }
    for ns, name in ((args.router_ns, "router"), (args.browser_ns, "browser")):
        rules = Template((HERE / f"{name}.nft").read_text()).substitute(variables)
        run(ns, "nft", "-f", "-", rules=rules)

    # Disable IPv6 both on existing devices and on any future device.
    for scope in ("all", "default", "lo", args.browser_link):
        key = f"net/ipv6/conf/{scope}/disable_ipv6"
        run(args.browser_ns, "sysctl", "-qw", f"{key}=1")
        if run(args.browser_ns, "sysctl", "-n", key).strip() != "1":
            raise ValueError(f"IPv6 disable verification failed for {scope}")

    # Carrier stays down until both ends are enabled. All filters are already
    # installed even if the launcher is interrupted during link activation.
    run(args.router_ns, "ip", "link", "set", args.router_link, "up")
    run(args.browser_ns, "ip", "link", "set", args.browser_link, "up")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--router-ns", required=True, type=namespace)
    parser.add_argument("--browser-ns", required=True, type=namespace)
    parser.add_argument("--router-link", required=True, type=interface)
    parser.add_argument("--browser-link", required=True, type=interface)
    parser.add_argument("--uplink", required=True, type=interface)
    parser.add_argument("--address", required=True, type=ipaddress.IPv4Address)
    local = parser.add_mutually_exclusive_group(required=True)
    local.add_argument("--deny", action="append", default=[], type=ipaddress.IPv4Network,
                       help="local IPv4 prefix reachable via the uplink; repeat for each prefix")
    local.add_argument("--no-extra-local-ranges", action="store_true",
                       help="the uplink has no additional local prefixes or upstream aliases")
    args = parser.parse_args()
    if args.router_ns == args.browser_ns:
        parser.error("router and browser must use separate network namespaces")
    try:
        install(args)
    except (OSError, KeyError, ValueError, subprocess.CalledProcessError) as error:
        sys.exit(f"egress setup failed; keep the browser link down: {error}")


if __name__ == "__main__":
    main()
