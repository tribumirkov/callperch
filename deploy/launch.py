#!/usr/bin/env python3
"""Run one Callperch installation on a native Linux Docker host.

Account setup uses /run/callperch/<router_namespace>/setup on the host and
/run/callperch-setup in the browser. It holds the viewer sockets and lock,
and capture-scoped Teams preparation files. The launcher passes 1 to 4096
bytes through the keyring-unlock FIFO, which the browser entrypoint unlinks
during bootstrap.
Use the launcher and account browser image from the same build. Unrecognized
entries or unconfirmed container removal leave the host lease for recovery.
"""

import argparse
import errno
import http.client
import ipaddress
import json
import os
from pathlib import Path
import re
import secrets
import signal
import stat
import subprocess
import sys
import time

sys.dont_write_bytecode = True
from egress.install import BLOCKED

HERE = Path(__file__).resolve().parent
RUNTIME = Path("/run/callperch")
NETNS = Path("/run/netns")
UID = 10001
CONTROL = "/run/callperch-control"
TEAMS_PREPARATION = re.compile(
    r"[a-f0-9]{8}-[a-f0-9]{4}-4[a-f0-9]{3}-[89ab][a-f0-9]{3}-[a-f0-9]{12}"
    r"\.teams-join\.json(?:\.[a-z0-9_]{8}\.pending)?"
)
SOCKET = f"{CONTROL}/control.sock"
ENTRYPOINT = "/usr/local/bin/callperch"
ACCOUNT_ENTRYPOINT = "/usr/local/bin/callperch-account-browser"
ACCOUNT_SETUP = "/run/callperch-setup"
MAX_UNLOCK_BYTES = 4096  # One atomic write to a Linux pipe.
MOUNTINFO = Path("/proc/self/mountinfo")
DOCKER = ("docker", "--host=unix:///var/run/docker.sock")
ENV = {"PATH": "/usr/sbin:/usr/bin:/sbin:/bin:/usr/local/bin", "LANG": "C"}
DIGEST = r"sha256:[0-9a-f]{64}"
PIN = rf"(?:[a-z0-9][a-z0-9._:/-]*(?::[A-Za-z0-9_][A-Za-z0-9_.-]*)?@)?{DIGEST}"
NAME = r"[a-zA-Z0-9_][a-zA-Z0-9_.-]*"


def matching(value, pattern, message):
    if not isinstance(value, str) or not re.fullmatch(pattern, value):
        raise ValueError(message)
    return value


def path_arg(value):
    return Path(matching(value, r"/[a-zA-Z0-9_./-]+", "expected an absolute mount or file path"))


def config(path):
    data = json.loads(path.read_text())
    required = {"service_image", "browser_image", "router_namespace", "uplink",
                "local_prefixes", "dns", "journal_directory", "service_env_file", "browser_seccomp"}
    if (not isinstance(data, dict) or not required <= data.keys()
            or data.keys() - required - {"port", "account_browser"}):
        raise ValueError("invalid deployment configuration keys")
    for key in ("service_image", "browser_image"):
        matching(data[key], PIN, f"{key} must be a repository digest or full local SHA-256 image ID")
    if data["service_image"].split("@")[-1] == data["browser_image"].split("@")[-1]:
        raise ValueError("service and browser need separate image digests")
    matching(data["router_namespace"], NAME, "invalid router namespace")
    matching(data["uplink"], NAME, "invalid uplink interface")
    if len(data["router_namespace"]) > 64 or len(data["uplink"]) > 15 or data["uplink"] == "lo":
        raise ValueError("invalid router namespace or uplink")
    prefixes = data["local_prefixes"]
    if not isinstance(prefixes, list) or not all(isinstance(item, str) for item in prefixes):
        raise ValueError("explicit IPv4 local_prefixes required (use [] only for none)")
    data["local_prefixes"] = [ipaddress.IPv4Network(item) for item in prefixes]
    if not isinstance(data["dns"], list) or not 1 <= len(data["dns"]) <= 3:
        raise ValueError("one to three public IPv4 DNS resolvers required")
    blocked = [ipaddress.IPv4Network(item) for item in BLOCKED] + data["local_prefixes"]
    for resolver in data["dns"]:
        if not isinstance(resolver, str) or any(ipaddress.IPv4Address(resolver) in net for net in blocked):
            raise ValueError("DNS resolver must be outside the denied IPv4 ranges")
    data.setdefault("port", 8080)
    if type(data["port"]) is not int or not 1024 <= data["port"] <= 65535:
        raise ValueError("invalid loopback port")
    for key in ("journal_directory", "service_env_file", "browser_seccomp"):
        data[key] = path_arg(data[key])
    if "account_browser" in data:
        account = data["account_browser"]
        if not isinstance(account, dict) or account.keys() != {"profile_directory", "keyring_unlock_file"}:
            raise ValueError("account_browser requires profile_directory and keyring_unlock_file")
        paths = {key: path_arg(value) for key, value in account.items()}
        if any(path.anchor != "/" or ".." in path.parts for path in paths.values()):
            raise ValueError("account_browser requires canonical absolute paths")
        data["account_browser"] = argparse.Namespace(**paths)
    else:
        data["account_browser"] = None
    return argparse.Namespace(**data)


def trusted_file(path, private=False):
    mode = path.lstat()
    if not stat.S_ISREG(mode.st_mode) or mode.st_uid != 0 or mode.st_mode & (0o077 if private else 0o022):
        raise ValueError("expected a trusted root-owned deployment file")
    trusted_ancestors(path)


def trusted_ancestors(path):
    for parent in path.parents:
        directory = parent.lstat()
        if not stat.S_ISDIR(directory.st_mode) or directory.st_uid != 0 or directory.st_mode & 0o022:
            raise ValueError("deployment file ancestors must be root-owned directories")


def overlaps(left, right):
    return left.is_relative_to(right) or right.is_relative_to(left)


def mount_device(info):
    return f"{os.major(info.st_dev)}:{os.minor(info.st_dev)}"


def mount_paths():
    def unescape(path):
        return Path(re.sub(r"\\([0-7]{3})", lambda match: chr(int(match[1], 8)), path))

    entries = []
    for line in MOUNTINFO.read_bytes().decode(errors="surrogateescape").split("\n"):
        if not line:
            continue
        device, root, target = line.split(" ", 5)[2:5]
        entries.append((device, unescape(root), unescape(target)))
    return entries


def backing_paths(path, info, mounts):
    # Compare paths within a filesystem, including aliases created by bind mounts.
    device = mount_device(info)
    ancestors = [(root, target) for mounted_device, root, target in mounts
                 if mounted_device == device and path.is_relative_to(target)]
    depth = max((len(target.parts) for _, target in ancestors), default=0)
    return {(device, root / path.relative_to(target)) for root, target in ancestors if len(target.parts) == depth}


def backing_overlap(left, right):
    return any(device == other_device and overlaps(path, other_path)
               for device, path in left for other_device, other_path in right)


def verify_keyring_file(info):
    if (not stat.S_ISREG(info.st_mode) or info.st_uid != 0
            or stat.S_IMODE(info.st_mode) not in (0o400, 0o600)):
        raise ValueError("keyring unlock file must be root-owned with mode 0400 or 0600")
    if not 0 < info.st_size <= MAX_UNLOCK_BYTES:
        raise ValueError("keyring unlock file must contain 1 to 4096 bytes")


class Launcher:
    def __init__(self, settings):
        self.cfg = settings
        self.token = secrets.token_hex(6)
        self.name = f"cp-{self.token}"
        self.label = f"io.callperch.launch={self.token}"
        self.edge = f"cp{self.token}"
        self.state = RUNTIME / settings.router_namespace
        self.control = self.state / "control"
        self.setup = self.state / "setup"
        self.unlock = self.setup / "keyring-unlock"
        self.account_profile = None
        self.account_key = None
        self.unlock_fifo = None
        self.failed_account_creates = {}
        self.containers = {}
        self.service_network = None
        self.ns_attached = False
        self.pair_created = False
        self.policy_attempted = False
        self.uncertain = False
        self.stopping = False
        self.deadline = time.monotonic() + 90

    def stop(self, *_):
        self.stopping = True

    def run(self, *args, timeout=10, rules=None):
        if self.deadline is not None:
            timeout = min(timeout, self.deadline - time.monotonic())
            if self.stopping or timeout <= 0:
                raise RuntimeError("startup interrupted or exceeded 90 seconds")
        try:
            return subprocess.run(args, input=rules, text=True, capture_output=True, env=ENV,
                                  check=True, timeout=timeout, start_new_session=True).stdout.strip()
        except subprocess.TimeoutExpired:
            self.uncertain = True
            raise RuntimeError(f"{Path(args[0]).name} timed out") from None
        except subprocess.CalledProcessError as error:
            command = Path(args[0]).name
            if command == "docker":
                # Docker can echo env-file content in an error.
                operation = " ".join(args[3:5])
                raise RuntimeError(f"docker {operation} failed") from None
            operation = " ".join(map(str, args[1:4]))
            raise RuntimeError(f"{command} {operation} failed: {error.stderr.strip()}") from None

    def docker(self, *args, timeout=10):
        # Empty per-run CLI configuration prevents inherited client proxy variables.
        return self.run(*DOCKER, f"--config={self.state}", *args, timeout=timeout)

    def ns(self, namespace, *args, rules=None):
        return self.run("ip", "netns", "exec", namespace, *args, rules=rules)

    def router(self, *args, rules=None):
        return self.ns(self.cfg.router_namespace, *args, rules=rules)

    def verify_inputs(self):
        version = self.docker("version", "--format", "{{.Server.Version}}")
        if not re.match(r"[0-9]+\.", version) or int(version.split(".")[0]) < 28:
            raise ValueError("Docker Engine 28 or newer is required for loopback publication")
        self.verify_images()
        self.verify_router()

    def verify_images(self):
        image_ids = set()
        for image in (self.cfg.service_image, self.cfg.browser_image):
            details = json.loads(self.docker("image", "inspect", image))[0]
            image_id = matching(details["Id"], DIGEST, "Docker returned an invalid image ID")
            if "@" in image:
                configured_digest = image.split("@")[1]
                local_digests = {ref.split("@")[-1] for ref in details["RepoDigests"] or []}
                available = configured_digest in local_digests
            else:
                available = image_id == image
            if not available:
                raise ValueError("approved image digest is unavailable locally")
            if details["Os"] != "linux" or details["Config"].get("Volumes"):
                raise ValueError("images must be Linux images without implicit volumes")
            image_ids.add(image_id)
        if len(image_ids) != 2:
            raise ValueError("service and browser must resolve to different image IDs")

    def verify_router(self):
        if (NETNS / self.cfg.router_namespace).stat() in (
            Path("/proc/self/ns/net").stat(), Path("/proc/1/ns/net").stat(),
        ):
            raise ValueError("router must be a separate dedicated namespace")
        links = json.loads(self.router("ip", "-j", "link", "show", "dev", self.cfg.uplink))
        if "UP" not in links[0]["flags"]:
            raise ValueError("router uplink must be up")
        if self.router("sysctl", "-n", "net.ipv4.ip_forward") != "1":
            raise ValueError("router IPv4 forwarding must already be enabled")
        if any(entry.get("table", {}).get("name") in {"callperch_egress", "callperch_snat"}
               for entry in json.loads(self.router("nft", "-j", "list", "tables"))["nftables"]):
            raise ValueError("router already has a Callperch policy table")

    def prepare_account(self):
        profile = self.cfg.account_browser.profile_directory
        key = self.cfg.account_browser.keyring_unlock_file
        trusted_ancestors(profile)
        info = profile.lstat()
        device = mount_device(info)
        mounts = mount_paths()
        roots = {(device, root) for mounted_device, root, target in mounts
                 if mounted_device == device and target == profile}
        if (not stat.S_ISDIR(info.st_mode) or (info.st_uid, info.st_gid) != (UID, UID)
                or stat.S_IMODE(info.st_mode) != 0o700 or not roots or profile.resolve() != profile):
            raise ValueError("account profile must be a private mounted volume owned by 10001:10001")

        trusted_ancestors(key)
        key_info = key.lstat()
        verify_keyring_file(key_info)
        if key.resolve() != key:
            raise ValueError("keyring unlock file path must be canonical")
        journal = self.cfg.journal_directory.resolve()
        runtime = RUNTIME.resolve()
        service_inputs = (self.cfg.service_env_file.resolve(), self.cfg.browser_seccomp.resolve())
        other_paths = (journal, runtime, *service_inputs, key)
        backing = {path: backing_paths(path, path.stat(), mounts) for path in other_paths}
        if any(overlaps(profile, path) or backing_overlap(roots, backing[path]) for path in other_paths):
            raise ValueError("account profile overlaps a deployment mount or input file")
        # The service's existing recursive journal bind also exposes journal submounts.
        journal_mounts = {(dev, root) for dev, root, target in mounts if target.is_relative_to(journal)}
        if backing_overlap(roots, journal_mounts):
            raise ValueError("account profile overlaps a journal submount")

        if (overlaps(key, journal) or overlaps(key, runtime)
                or backing_overlap(backing[key], backing[journal] | backing[runtime] | journal_mounts)):
            raise ValueError("keyring unlock file overlaps a deployment mount")
        with os.fdopen(os.open(key, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK), "rb", buffering=0) as source:
            unlock = os.fstat(source.fileno())
            verify_keyring_file(unlock)
            if not os.path.samestat(key_info, unlock):
                raise ValueError("keyring unlock file changed before it was opened")
            if any(os.path.samestat(unlock, path.stat()) for path in service_inputs):
                raise ValueError("keyring unlock file must be separate from service_env_file and browser_seccomp")
        self.setup.mkdir(mode=0o700)
        self.setup.chmod(0o700)
        os.chown(self.setup, UID, UID)
        os.mkfifo(self.unlock, 0o400)
        self.unlock_fifo = self.unlock.lstat()
        self.unlock.chmod(0o400)
        os.chown(self.unlock, UID, UID)
        self.account_key = unlock
        self.account_profile = info

    def write_unlock(self, container):
        key = self.cfg.account_browser.keyring_unlock_file
        with os.fdopen(os.open(key, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK), "rb", buffering=0) as source:
            info = os.fstat(source.fileno())
            verify_keyring_file(info)
            if not os.path.samestat(info, self.account_key):
                raise ValueError("keyring unlock file changed before browser bootstrap")
            password = source.read(MAX_UNLOCK_BYTES + 1)
        if not 0 < len(password) <= MAX_UNLOCK_BYTES:
            raise ValueError("keyring unlock file must contain 1 to 4096 bytes")

        while True:
            self.alive(container)
            try:
                writer = os.open(self.unlock, os.O_WRONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
            except OSError as error:
                if error.errno != errno.ENXIO:  # The bootstrap has not opened its read end yet.
                    raise
                time.sleep(0.2)
                continue
            try:
                info = os.fstat(writer)
                if not stat.S_ISFIFO(info.st_mode) or not os.path.samestat(info, self.unlock_fifo):
                    raise RuntimeError("keyring bootstrap FIFO changed before handoff")
                if os.write(writer, password) != len(password):
                    raise RuntimeError("incomplete keyring bootstrap handoff")
            finally:
                os.close(writer)
            return

    def create(self, role, image, entrypoint, flags, *command):
        name = f"{self.name}-{role}"
        account = self.cfg.account_browser is not None
        if role == "service":
            journal = self.cfg.journal_directory.stat()
            name = f"cp-journal-{journal.st_dev:x}-{journal.st_ino:x}"
        if role == "browser" and account:
            profile = self.account_profile
            name = f"cp-profile-{profile.st_dev:x}-{profile.st_ino:x}"
        try:
            container = self.docker(
                "create", "--pull=never", "--name", name, "--label", self.label,
                "--restart=no", "--stop-signal=SIGTERM", "--no-healthcheck", "--init=false",
                "--read-only", "--ipc=private",
                "--user", f"{UID}:{UID}", "--cap-drop=ALL", "--security-opt=no-new-privileges",
                "--entrypoint", entrypoint, *flags, image, *command,
            )
        except RuntimeError:
            if account:
                self.failed_account_creates[name] = role
            raise
        try:
            self.containers[role] = matching(container, r"[a-f0-9]{64}", "invalid container identity")
        except ValueError:
            if account:
                self.uncertain = True
            raise
        self.docker("start", container)
        return container

    def inspect_state(self, container):
        return json.loads(self.docker("inspect", "--format", "{{json .State}}", container))

    def alive(self, container):
        state = self.inspect_state(container)
        if not state["Running"]:
            role = next((role for role, identity in self.containers.items() if identity == container),
                        "deployment container")
            raise RuntimeError(f"{role} exited with code {state.get('ExitCode', 'unknown')}")

    def configure_network(self):
        # The marker lets us verify Docker's reported PID is local before attaching.
        keeper = self.create(
            "net", self.cfg.browser_image, "/bin/sh",
            ["--network=none", "--memory=32m", "--pids-limit=4", "--cpus=0.25",
             *[f"--dns={ip}" for ip in self.cfg.dns]],
            "-c", "while :; do sleep 3600 & wait $!; done", self.name,
        )
        pid = self.inspect_state(keeper)["Pid"]
        if pid <= 1 or (Path(f"/proc/{pid}/cmdline").read_bytes().rstrip(b"\0").split(b"\0")[-1]
                        != self.name.encode()):
            raise RuntimeError("Docker keeper is outside the native host PID namespace")
        expected = Path(f"/proc/{pid}/ns/net").stat()
        if expected in (Path("/proc/self/ns/net").stat(), Path("/proc/1/ns/net").stat(),
                        (NETNS / self.cfg.router_namespace).stat()):
            raise RuntimeError("keeper did not receive an isolated network namespace")
        self.run("ip", "netns", "attach", self.name, str(pid))
        self.ns_attached = True
        if (NETNS / self.name).stat() != expected:
            raise RuntimeError("keeper namespace identity changed")
        self.router("ip", "link", "add", self.edge, "type", "veth",
                    "peer", "name", "cp0", "netns", self.name)
        self.pair_created = True
        self.router("ip", "-4", "address", "add", "10.77.0.1/30", "dev", self.edge)
        self.ns(self.name, "ip", "-4", "address", "add", "10.77.0.2/30", "dev", "cp0")
        self.ns(self.name, "ip", "link", "set", "lo", "up")
        deny = [arg for net in self.cfg.local_prefixes for arg in ("--deny", str(net))]
        self.policy_attempted = True
        self.router("nft", "-f", "-", rules=f"""create table ip callperch_snat
table ip callperch_snat {{
    chain postrouting {{
        type nat hook postrouting priority srcnat; policy accept;
        iifname "{self.edge}" oifname "{self.cfg.uplink}" ip saddr 10.77.0.2 masquerade
    }}
}}
""")
        self.run(sys.executable, str(HERE / "egress/install.py"),
                 "--router-ns", self.cfg.router_namespace, "--browser-ns", self.name,
                 "--router-link", self.edge, "--browser-link", "cp0", "--uplink", self.cfg.uplink,
                 "--address", "10.77.0.2", *(deny or ["--no-extra-local-ranges"]))
        self.ns(self.name, "ip", "-4", "route", "add", "default", "via", "10.77.0.1", "dev", "cp0")
        self.alive(keeper)
        return keeper

    def bind(self, source, target, readonly=False, recursive=True):
        suffix = ",readonly" if readonly else ""
        if not recursive:
            suffix += ",bind-recursive=disabled"
        return f"--mount=type=bind,src={source},dst={target}{suffix}"

    def wait(self, container, probe):
        while True:
            self.alive(container)
            if probe():
                return
            time.sleep(0.2)

    def socket_ready(self):
        try:
            info = (self.control / "control.sock").lstat()
        except FileNotFoundError:
            return False
        if not stat.S_ISSOCK(info.st_mode) or info.st_uid != UID:
            raise RuntimeError("unexpected control socket type or owner")
        # Guest publishes immediately. Account publishes only once its control
        # loop starts, after the initialized Chrome passes its sandbox checks.
        if stat.S_IMODE(info.st_mode) != 0o600:
            return False
        if self.cfg.account_browser is not None:
            if info.st_gid != UID:
                raise RuntimeError("unexpected account control socket group")
            try:
                self.unlock.lstat()
            except FileNotFoundError:
                return True
            raise RuntimeError("keyring bootstrap FIFO still present at readiness")
        return True

    def http_ready(self):
        connection = http.client.HTTPConnection("127.0.0.1", self.cfg.port, timeout=1)
        try:
            connection.request("GET", "/readyz")
            return connection.getresponse().status == 200
        except (OSError, http.client.HTTPException):
            return False
        finally:
            connection.close()

    def start_browser(self, keeper):
        account = self.cfg.account_browser
        pids, tmp = (256, 128) if account is None else (512, 192)
        flags = [f"--network=container:{keeper}", "--memory=2g", "--cpus=2", f"--pids-limit={pids}",
                 "--shm-size=128m", f"--security-opt=seccomp={self.cfg.browser_seccomp}",
                 f"--tmpfs=/tmp:rw,nosuid,nodev,noexec,size={tmp}m,mode=1777"]
        control = [self.bind(self.control, CONTROL), f"--env=CALLPERCH_BROWSER_SOCKET={SOCKET}"]
        if account is not None:
            profile = account.profile_directory
            if self.account_profile is None or not os.path.samestat(self.account_profile, profile.lstat()):
                raise RuntimeError("verified account profile changed before browser start")
            container = self.create(
                "browser", self.cfg.browser_image, ACCOUNT_ENTRYPOINT,
                [*flags, self.bind(profile, "/run/callperch-profile", recursive=False),
                 self.bind(self.setup, ACCOUNT_SETUP, recursive=False), *control],
            )
            self.write_unlock(container)
            return container
        return self.create(
            "browser", self.cfg.browser_image, ENTRYPOINT,
            [*flags,
             f"--tmpfs=/run/callperch-profiles:rw,nosuid,nodev,noexec,size=256m,mode=0700,uid={UID},gid={UID}",
             *control,
             "--env=CALLPERCH_CHROMIUM_EXECUTABLE=/usr/bin/chromium",
             "--env=CALLPERCH_BROWSER_PROFILE_ROOT=/run/callperch-profiles", "--env=HOME=/tmp"],
            "browser-sidecar",
        )

    def start(self):
        keeper = self.configure_network()
        browser = self.start_browser(keeper)
        self.wait(browser, self.socket_ready)
        if self.cfg.account_browser is not None:
            self.alive(browser)
        network = self.docker(
            "network", "create", "--driver=bridge", "--ipv6=false",
            "--opt=com.docker.network.bridge.gateway_mode_ipv4=nat",
            "--label", self.label, f"{self.name}-api",
        )
        self.service_network = matching(network, r"[a-f0-9]{64}", "invalid Docker network identity")
        service = self.create(
            "service", self.cfg.service_image, ENTRYPOINT,
            [f"--network={self.service_network}", "--memory=512m", "--cpus=1", "--pids-limit=64",
             f"--publish=127.0.0.1:{self.cfg.port}:8080",
             f"--env-file={self.cfg.service_env_file}", "--env=CALLPERCH_BIND=0.0.0.0:8080",
             "--env=CALLPERCH_DB_PATH=/var/lib/callperch/journal.sqlite",
             f"--env=CALLPERCH_BROWSER_SOCKET={SOCKET}",
             self.bind(self.control, CONTROL, readonly=True),
             self.bind(self.cfg.journal_directory, "/var/lib/callperch")],
            "serve",
        )
        self.wait(service, self.http_ready)
        self.alive(browser)
        print(f"Callperch ready at http://127.0.0.1:{self.cfg.port}", flush=True)
        self.deadline = None
        while not self.stopping:
            for container in (service, browser, keeper):
                self.alive(container)
            time.sleep(1)

    def recover_account_creates(self):
        # A failed CLI response can leave a container behind. A conflicting
        # profile name owned by another launcher will have a different label.
        names = self.docker("container", "ls", "--all", "--no-trunc",
                            "--filter", f"label={self.label}", "--format", "{{.Names}} {{.ID}}")
        for line in names.splitlines():
            name, identity = line.split()
            if role := self.failed_account_creates.get(name):
                self.containers[role] = matching(identity, r"[a-f0-9]{64}", "invalid container identity")
        self.failed_account_creates.clear()

    def clean_account_directory(self, directory, entries, *, preparations=False):
        try:
            info = directory.lstat()
        except FileNotFoundError:
            return
        if (not stat.S_ISDIR(info.st_mode) or (info.st_uid, info.st_gid) != (UID, UID)
                or stat.S_IMODE(info.st_mode) != 0o700):
            raise ValueError(f"unexpected account runtime directory: {directory.name}")
        # At this point Docker removal has excluded the browser and service
        # from the directory. Only the trusted host administrator can use it.
        if preparations:
            entries = (*entries, *(
                (entry.name, stat.S_IFREG, (0o600,), None) for entry in directory.iterdir()
                if TEAMS_PREPARATION.fullmatch(entry.name)
            ))
        for name, file_type, modes, original in entries:
            path = directory / name
            try:
                info = path.lstat()
            except FileNotFoundError:
                continue
            if (stat.S_IFMT(info.st_mode) != file_type or stat.S_IMODE(info.st_mode) not in modes
                    or (info.st_uid, info.st_gid) != (UID, UID)
                    or (file_type == stat.S_IFREG and info.st_nlink != 1)
                    or (file_type == stat.S_IFIFO
                        and (original is None or not os.path.samestat(info, original)))):
                raise ValueError(f"unexpected account runtime entry: {directory.name}/{name}")
            if file_type == stat.S_IFDIR:
                path.rmdir()
            else:
                path.unlink()
        directory.rmdir()

    def cleanup(self):
        self.deadline = None
        clean = True

        def attempt(action, *args, **kwargs):
            nonlocal clean
            try:
                return action(*args, **kwargs)
            except (OSError, RuntimeError, ValueError) as error:
                clean = False
                print(f"cleanup: {error}", file=sys.stderr)
                return None

        def remove_entry(operation):
            try:
                operation()
            except FileNotFoundError:
                pass

        def retire(role, grace):
            if role in self.containers:
                container = self.containers[role]
                attempt(self.docker, "stop", "-t", str(grace), container, timeout=grace + 5)
                removed = attempt(self.docker, "rm", "--force", container)
                if removed is not None:
                    del self.containers[role]

        if self.failed_account_creates and not self.uncertain:
            attempt(self.recover_account_creates)
        retire("service", 16)
        retire("browser", 11)
        if self.service_network and "service" not in self.containers:
            if attempt(self.docker, "network", "rm", self.service_network) is not None:
                self.service_network = None
        # Keep the filters installed unless the dedicated link is gone.
        if self.pair_created and attempt(
            self.router, "ip", "link", "delete", "dev", self.edge,
        ) is not None:
            self.pair_created = False
        if self.policy_attempted and not self.pair_created:
            tables = attempt(self.router, "nft", "-j", "list", "tables")
            if tables is not None:
                owned_tables = [
                    (table["family"], table["name"])
                    for entry in json.loads(tables)["nftables"] if (table := entry.get("table"))
                    and (table["family"], table["name"]) in {
                        ("inet", "callperch_egress"), ("ip", "callperch_snat"),
                    }
                ]
                removed = [attempt(self.router, "nft", "delete", "table", *table)
                           for table in owned_tables]
                self.policy_attempted = None in removed
        retire("net", 0)
        if self.ns_attached and attempt(self.run, "ip", "netns", "delete", self.name) is not None:
            self.ns_attached = False
        if clean and not self.uncertain:
            if self.cfg.account_browser is not None:
                attempt(self.clean_account_directory, self.setup, (
                    (self.unlock.name, stat.S_IFIFO, (0o400,), self.unlock_fifo),
                    ("viewer.sock", stat.S_IFSOCK, (0o600, 0o700), None),
                    ("viewer.pending.sock", stat.S_IFSOCK, (0o600,), None),
                    ("viewer.lock", stat.S_IFDIR, (0o700,), None),
                ), preparations=True)
                attempt(self.clean_account_directory, self.control, (
                    ("control.sock", stat.S_IFSOCK, (0o000, 0o600, 0o700), None),
                ))
                if clean:
                    remaining = attempt(lambda: set(self.state.iterdir()) - {self.state / "run"})
                    if remaining:
                        clean = False
                        print("cleanup: unexpected account launcher state entry", file=sys.stderr)
            else:
                attempt(remove_entry, self.control.rmdir)
            if clean:
                attempt(remove_entry, (self.state / "run").unlink)
                attempt(remove_entry, self.state.rmdir)
        return clean and not self.uncertain


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--validate", action="store_true", help="check configuration syntax without deployment")
    parser.add_argument("config", type=Path)
    args = parser.parse_args()
    launcher = None
    owns_state = False
    result = 0
    try:
        if not args.validate:
            if sys.platform != "linux" or os.geteuid() != 0:
                raise ValueError("deployment requires root on native Linux")
            trusted_file(args.config.absolute())
        settings = config(args.config)
        if args.validate:
            return 0
        trusted_file(settings.service_env_file, private=True)
        trusted_file(settings.browser_seccomp)
        profile = json.loads(settings.browser_seccomp.read_text())
        if not isinstance(profile, dict) or profile.get("defaultAction") not in (
            "SCMP_ACT_ERRNO", "SCMP_ACT_KILL", "SCMP_ACT_KILL_PROCESS",
        ):
            raise ValueError("browser seccomp requires a default-deny profile")
        volume = settings.journal_directory
        trusted_ancestors(volume)
        journal = volume.lstat()
        if (not stat.S_ISDIR(journal.st_mode) or journal.st_uid != UID or journal.st_gid != UID
                or stat.S_IMODE(journal.st_mode) != 0o700 or not volume.is_mount()
                or volume.resolve() != volume):
            raise ValueError("journal must be a private mounted volume owned by 10001:10001")
        RUNTIME.mkdir(mode=0o700, exist_ok=True)
        runtime = RUNTIME.lstat()
        if not stat.S_ISDIR(runtime.st_mode) or runtime.st_uid != 0 or stat.S_IMODE(runtime.st_mode) != 0o700:
            raise ValueError("expected a root-owned 0700 /run/callperch")
        launcher = Launcher(settings)
        try:
            launcher.state.mkdir(mode=0o700)
        except FileExistsError:
            raise RuntimeError(f"router already has a launcher lease at {launcher.state}") from None
        owns_state = True
        with (launcher.state / "run").open("x") as record:
            record.write(f"{launcher.name} {launcher.label} {launcher.edge}\n")
        launcher.control.mkdir(mode=0o700)
        os.chown(launcher.control, UID, UID)
        signal.signal(signal.SIGTERM, launcher.stop)
        signal.signal(signal.SIGINT, launcher.stop)
        if settings.account_browser is not None:
            launcher.prepare_account()
        launcher.verify_inputs()
        launcher.start()
    except (OSError, ValueError, RuntimeError, KeyError) as error:
        print(f"Callperch: {error}", file=sys.stderr)
        result = 1
    finally:
        if owns_state and not launcher.cleanup():
            print(f"Callperch: recovery required; retained {launcher.state}", file=sys.stderr)
            result = 1
    return result


if __name__ == "__main__":
    sys.exit(main())
