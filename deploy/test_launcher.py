"""Portable checks of the deployment contract. No Docker or root required."""

from copy import deepcopy
import json
import os
from pathlib import Path
import stat
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import patch

from launch import HERE, Launcher, config


class LauncherTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)
        self.data = json.loads((HERE / "launcher.example.json").read_text())

    def settings(self, **overrides):
        data = deepcopy(self.data)
        data.update(overrides)
        path = self.root / "config.json"
        path.write_text(json.dumps(data))
        return config(path)

    def account_fixture(self):
        root = self.root.resolve()
        self.profile = root / "profile"
        self.key = root / "unlock"
        self.journal = root / "journal"
        self.env = root / "service.env"
        self.seccomp = root / "browser.json"
        self.runtime = root / "runtime"
        self.mountinfo = root / "mountinfo"
        self.profile_uid = self.profile_gid = 10001
        self.key_uid = 0
        self.account_owners = {}
        self.account_socket_paths = set()
        for path in (self.profile, self.journal, self.runtime):
            path.mkdir(mode=0o700)
        self.key.write_bytes(b"synthetic key\n")
        self.key.chmod(0o600)
        self.env.touch(mode=0o600)
        self.seccomp.touch()
        self.write_mountinfo()

        path_lstat = Path.lstat
        fstat = os.fstat

        def owner(info, uid, gid):
            fields = list(info)
            fields[4:6] = (uid, gid)
            return os.stat_result(fields)

        def lstat(path):
            info = path_lstat(path)
            if path in self.account_socket_paths:
                info = self.socket_stat(info)
            if path == self.profile:
                return owner(info, self.profile_uid, self.profile_gid)
            if path == self.key:
                return owner(info, self.key_uid, 0)
            if path in self.account_owners:
                return owner(info, *self.account_owners[path])
            return info

        def file_stat(fd):
            info = fstat(fd)
            if os.path.samestat(info, self.key.stat()):
                return owner(info, self.key_uid, 0)
            return info

        for target, value in (("launch.RUNTIME", self.runtime), ("launch.MOUNTINFO", self.mountinfo),
                              ("launch.Path.lstat", lstat), ("launch.os.fstat", file_stat)):
            self.enter_patch(target, value)
        self.ancestors = self.enter_patch("launch.trusted_ancestors")
        self.chown = self.enter_patch(
            "launch.os.chown", side_effect=lambda path, uid, gid: self.account_owners.update({path: (uid, gid)}),
        )
        return self.account_launcher()

    def enter_patch(self, *args, **kwargs):
        mock = patch(*args, **kwargs)
        self.addCleanup(mock.stop)
        return mock.start()

    def write_mountinfo(self, *, profile=True, extra=()):
        device = self.profile.stat().st_dev
        dev = f"{os.major(device)}:{os.minor(device)}"
        mounts = [("/", "/"), *extra]
        if profile:
            mounts.append((self.profile, self.profile))
        self.mountinfo.write_text("".join(f"{i} 0 {dev} {root} {target} rw - ext4 fake rw\n"
                                          for i, (root, target) in enumerate(mounts, 1)))

    def account_launcher(self, **overrides):
        settings = {"journal_directory": str(self.journal), "service_env_file": str(self.env),
                    "browser_seccomp": str(self.seccomp), "account_browser": {
                        "profile_directory": str(self.profile), "keyring_unlock_file": str(self.key),
                    }}
        launcher = Launcher(self.settings(**(settings | overrides)))
        launcher.state.mkdir(mode=0o700)
        launcher.control.mkdir(mode=0o700)
        self.account_owners[launcher.control] = (10001, 10001)
        (launcher.state / "run").touch()
        return launcher

    @staticmethod
    def socket_stat(info):
        fields = list(info)
        fields[0] = stat.S_IFSOCK | stat.S_IMODE(info.st_mode)
        return os.stat_result(fields)

    def account_socket(self, path, mode, owner=(10001, 10001)):
        path.touch()
        self.account_socket_paths.add(path)
        self.account_owners[path] = owner
        path.chmod(mode)

    def test_require_pins_explicit_local_ranges_and_safe_paths(self):
        self.assertEqual(self.settings().port, 8080)
        for key, value in (
            ("service_image", "callperch:latest"), ("browser_image", "sha256:1234"),
            ("browser_image", self.data["service_image"]), ("local_prefixes", None),
            ("dns", ["127.0.0.11"]), ("dns", ["::1"]), ("dns", ["192.168.10.1"]),
            ("service_env_file", "/root/path,dst=/oops"), ("uplink", "lo"),
            ("router_namespace", "../escape"), ("port", True),
        ):
            with self.subTest(key=key, value=value), self.assertRaises(ValueError):
                self.settings(**{key: value})

    def test_account_config_is_optional_and_exact(self):
        self.assertIsNone(self.settings().account_browser)
        account = {"profile_directory": "/mnt/profile", "keyring_unlock_file": "/etc/unlock"}
        self.assertEqual(vars(self.settings(account_browser=account).account_browser),
                         {key: Path(value) for key, value in account.items()})
        for invalid in (None, [], {}, {"profile_directory": "/mnt/profile"},
                        account | {"other": "/extra"}, account | {"profile_directory": "relative"},
                        account | {"profile_directory": "/mnt/../profile"},
                        account | {"keyring_unlock_file": "/etc/foo,dst=/oops"}):
            with self.subTest(account=invalid), self.assertRaises(ValueError):
                self.settings(account_browser=invalid)

    def test_require_the_exact_local_image_ids_or_registry_references(self):
        service_id = "sha256:" + "1" * 64
        browser_id = "sha256:" + "2" * 64
        launcher = Launcher(self.settings(service_image=service_id, browser_image=browser_id))

        def image(image_id, refs=None):
            return json.dumps([{"Id": image_id, "RepoDigests": refs, "Os": "linux", "Config": {}}])

        with patch.object(launcher, "docker", side_effect=[image(service_id), image(browser_id)]):
            launcher.verify_images()
        with (patch.object(launcher, "docker", side_effect=[image(browser_id)]),
              self.assertRaisesRegex(ValueError, "digest is unavailable locally")):
            launcher.verify_images()

        service_ref = self.data["service_image"]
        browser_ref = self.data["browser_image"]
        launcher = Launcher(self.settings())
        with patch.object(launcher, "docker", side_effect=[
            image(service_id, [service_ref]), image(browser_id, [browser_ref]),
        ]):
            launcher.verify_images()
        with (patch.object(launcher, "docker", side_effect=[
            image(service_id, [service_ref]), image(service_id, [browser_ref]),
        ]), self.assertRaisesRegex(ValueError, "different image IDs")):
            launcher.verify_images()

    def test_container_arguments_and_start_order(self):
        launcher = Launcher(self.settings(journal_directory=str(self.root)))
        commands = []
        ids = iter([char * 64 for char in "bc"])

        def docker(*args, **_):
            commands.append(args)
            if args[0] == "create":
                return next(ids)
            if args[:2] == ("network", "create"):
                return "e" * 64
            return ""

        def configure():
            commands.append(("policy+route ready",))
            return "a" * 64

        def wait(container, _):
            commands.append(("ready", container))

        with (patch.object(launcher, "docker", side_effect=docker),
              patch.object(launcher, "configure_network", side_effect=configure),
              patch.object(launcher, "wait", side_effect=wait),
              patch.object(launcher, "alive"),
              patch.object(launcher, "stopping", True)):
            launcher.start()
        self.assertEqual(commands[0], ("policy+route ready",))
        browser, service = (args for args in commands if args[0] == "create")
        self.assertLess(commands.index(("ready", "b" * 64)), commands.index(service))
        self.assertIn("--network=container:" + "a" * 64, browser)
        self.assertEqual([arg for arg in browser if arg.startswith("--mount")],
                         [launcher.bind(launcher.control, "/run/callperch-control")])
        self.assertIn(launcher.bind(launcher.control, "/run/callperch-control", readonly=True), service)
        self.assertIn(launcher.bind(self.root, "/var/lib/callperch"), service)
        self.assertFalse(any(arg.startswith(("--publish", "--env-file", "--pid=", "--cap-add"))
                             for arg in browser))
        self.assertIn("--publish=127.0.0.1:8080:8080", service)
        bridge, = (args for args in commands if args[:2] == ("network", "create"))
        self.assertIn("--opt=com.docker.network.bridge.gateway_mode_ipv4=nat", bridge)
        self.assertIn(f"--env-file={self.data['service_env_file']}", service)
        for args in (browser, service):
            for flag in ("--cap-drop=ALL", "--init=false", "--pull=never", "--restart=no",
                         "--stop-signal=SIGTERM", "--security-opt=no-new-privileges",
                         "--user", "10001:10001"):
                self.assertIn(flag, args)
        self.assertEqual(browser[-1], "browser-sidecar")
        self.assertIn("--pids-limit=256", browser)
        self.assertIn("--tmpfs=/tmp:rw,nosuid,nodev,noexec,size=128m,mode=1777", browser)
        self.assertTrue(any(arg.startswith("--tmpfs=/run/callperch-profiles:") for arg in browser))
        self.assertEqual(service[-1], "serve")

    def test_account_browser_mounts_and_order(self):
        launcher = self.account_fixture()
        self.key.chmod(0o400)
        launcher.prepare_account()
        self.ancestors.assert_any_call(self.profile)
        self.ancestors.assert_any_call(self.key)
        self.chown.assert_any_call(launcher.setup, 10001, 10001)
        self.chown.assert_any_call(launcher.unlock, 10001, 10001)
        self.assertEqual(stat.S_IMODE(launcher.setup.stat().st_mode), 0o700)
        self.assertTrue(stat.S_ISFIFO(launcher.unlock.stat().st_mode))
        self.assertEqual(stat.S_IMODE(launcher.unlock.stat().st_mode), 0o400)

        commands = []
        ids = iter([char * 64 for char in "abc"])

        def docker(*args, **_):
            commands.append(args)
            if args[0] == "create":
                return next(ids)
            if args[:2] == ("network", "create"):
                return "e" * 64
            return ""

        def configure():
            keeper = launcher.create("net", launcher.cfg.browser_image, "/bin/sh", ["--network=none"])
            commands.append(("policy+route ready",))
            return keeper

        def wait(container, probe):
            commands.append(("ready", container, probe))

        def unlock(container):
            commands.append(("unlock", container))
            launcher.unlock.unlink()

        with (patch.object(launcher, "docker", side_effect=docker),
              patch.object(launcher, "configure_network", side_effect=configure),
              patch.object(launcher, "write_unlock", side_effect=unlock),
              patch.object(launcher, "wait", side_effect=wait),
              patch.object(launcher, "alive"), patch.object(launcher, "stopping", True)):
            launcher.start()
            self.assertTrue(launcher.cleanup())

        keeper, browser, service = (args for args in commands if args[0] == "create")
        self.assertLess(commands.index(("policy+route ready",)), commands.index(browser))
        unlock = commands.index(("unlock", "b" * 64))
        ready = commands.index(("ready", "b" * 64, launcher.socket_ready))
        self.assertLess(commands.index(("start", "b" * 64)), unlock)
        self.assertLess(unlock, ready)
        self.assertLess(ready, commands.index(service))
        info = self.profile.stat()
        self.assertEqual(browser[browser.index("--name") + 1], f"cp-profile-{info.st_dev:x}-{info.st_ino:x}")
        self.assertEqual(browser[browser.index("--entrypoint") + 1], "/usr/local/bin/callperch-account-browser")
        self.assertEqual(browser[-1], launcher.cfg.browser_image)
        self.assertEqual([arg for arg in browser if arg.startswith("--mount=")], [
            f"--mount=type=bind,src={self.profile},dst=/run/callperch-profile,bind-recursive=disabled",
            f"--mount=type=bind,src={launcher.setup},dst=/run/callperch-setup,bind-recursive=disabled",
            f"--mount=type=bind,src={launcher.control},dst=/run/callperch-control",
        ])
        for flag in ("--network=container:" + "a" * 64, "--shm-size=128m", "--pids-limit=512",
                     "--tmpfs=/tmp:rw,nosuid,nodev,noexec,size=192m,mode=1777",
                     "--env=CALLPERCH_BROWSER_SOCKET=/run/callperch-control/control.sock",
                     f"--security-opt=seccomp={self.seccomp}", "--read-only", "--init=false",
                     "--cap-drop=ALL", "--security-opt=no-new-privileges", "10001:10001"):
            self.assertIn(flag, browser)
        self.assertFalse(any(arg.startswith(("--publish", "--env-file", "--pid=", "--cap-add", "--privileged"))
                             for arg in browser))
        for value in (str(self.key), str(launcher.unlock), "keyring", "synthetic key"):
            self.assertNotIn(value, " ".join(browser))
        for args in (keeper, service):
            for source in (self.profile, self.key, launcher.unlock, launcher.setup):
                self.assertNotIn(str(source), " ".join(args))
        self.assertIn(launcher.bind(launcher.control, "/run/callperch-control", readonly=True), service)
        self.assertIn("--publish=127.0.0.1:8080:8080", service)
        self.assertFalse(launcher.state.exists())
        self.assertTrue(self.profile.is_dir())
        self.assertEqual(self.key.read_bytes(), b"synthetic key\n")

    def test_account_profile_requires_real_private_mount_and_trusted_ancestors(self):
        launcher = self.account_fixture()
        for mode, uid, gid, mounted in ((0o755, 10001, 10001, True), (0o700, 0, 10001, True),
                                        (0o700, 10001, 0, True), (0o700, 10001, 10001, False)):
            with self.subTest(mode=mode, uid=uid, gid=gid, mounted=mounted):
                self.profile.chmod(mode)
                self.profile_uid, self.profile_gid = uid, gid
                self.write_mountinfo(profile=mounted)
                with self.assertRaisesRegex(ValueError, "private mounted volume"):
                    launcher.prepare_account()
        self.write_mountinfo()
        self.ancestors.side_effect = ValueError("untrusted ancestor")
        with self.assertRaisesRegex(ValueError, "untrusted ancestor"):
            launcher.prepare_account()
        self.ancestors.side_effect = None
        original = self.profile.with_suffix(".original")
        self.profile.rename(original)
        self.profile.symlink_to(original, target_is_directory=True)
        with self.assertRaisesRegex(ValueError, "private mounted volume"):
            launcher.prepare_account()
        self.assertFalse(launcher.unlock.exists())

    def test_account_profile_rejects_overlaps_including_bind_aliases(self):
        launcher = self.account_fixture()
        for mounts in (((self.profile, self.journal),), ((self.profile, self.journal / "nested"),),
                       ((self.profile / "etc", self.key.parent),), ((self.profile, self.runtime),)):
            with self.subTest(mounts=mounts), self.assertRaisesRegex(ValueError, "account profile overlaps"):
                self.write_mountinfo(extra=mounts)
                launcher.prepare_account()
        self.write_mountinfo()
        launcher.cfg.journal_directory = self.profile
        with self.assertRaisesRegex(ValueError, "account profile overlaps"):
            launcher.prepare_account()
        self.assertFalse(launcher.unlock.exists())

    def test_account_key_rejects_untrusted_modes_symlinks_and_shared_files(self):
        launcher = self.account_fixture()
        for mode, uid in ((0o644, 0), (0o200, 0), (0o700, 0), (0o400, 10001)):
            with self.subTest(mode=mode, uid=uid), self.assertRaises(ValueError):
                self.key.chmod(mode)
                self.key_uid = uid
                launcher.prepare_account()
        self.key_uid = 0
        self.key.chmod(0o600)
        for other in (self.env, self.seccomp):
            with self.subTest(other=other), self.assertRaisesRegex(ValueError, "must be separate"):
                other.unlink()
                os.link(self.key, other)
                try:
                    launcher.prepare_account()
                finally:
                    other.unlink()
                    other.touch()
        self.key.unlink()
        self.key.symlink_to(self.env)
        with self.assertRaises(ValueError):
            launcher.prepare_account()
        self.assertFalse(launcher.unlock.exists())

    def test_account_unlock_is_bounded_and_uses_a_single_writer(self):
        launcher = self.account_fixture()
        for size in (0, 4097):
            self.key.write_bytes(b"x" * size)
            with self.assertRaisesRegex(ValueError, "1 to 4096 bytes"):
                launcher.prepare_account()
            self.assertFalse(launcher.setup.exists())

        self.key.write_bytes(b"x" * 4096)
        launcher.prepare_account()
        launcher.unlock.chmod(0o600)  # The portable fixture writer is not root.
        reader = os.open(launcher.unlock, os.O_RDONLY | os.O_NONBLOCK)
        self.addCleanup(os.close, reader)
        write = os.write

        def consume(writer, data):
            launcher.unlock.unlink()  # The session unlinks after both ends open.
            return write(writer, data)

        with (patch.object(launcher, "alive"),
              patch("launch.os.write", side_effect=consume) as writer):
            launcher.write_unlock("b" * 64)
        writer.assert_called_once()
        self.assertEqual(os.read(reader, 4096), self.key.read_bytes())
        self.assertEqual(os.read(reader, 1), b"")
        self.assertFalse(launcher.unlock.exists())

    def test_account_handoff_stops_if_browser_exits_waiting_for_fifo_reader(self):
        launcher = self.account_fixture()
        launcher.prepare_account()
        launcher.unlock.chmod(0o600)
        with (patch.object(launcher, "alive", side_effect=[None, RuntimeError("browser exited")]) as alive,
              patch("launch.time.sleep"), patch("launch.os.write") as writer,
              self.assertRaisesRegex(RuntimeError, "browser exited")):
            launcher.write_unlock("b" * 64)
        self.assertEqual(alive.call_count, 2)
        writer.assert_not_called()

    def test_account_handoff_refuses_replaced_fifo_without_writing_password(self):
        launcher = self.account_fixture()
        launcher.prepare_account()
        launcher.unlock.rename(launcher.setup / "original")
        os.mkfifo(launcher.unlock, 0o600)
        reader = os.open(launcher.unlock, os.O_RDONLY | os.O_NONBLOCK)
        self.addCleanup(os.close, reader)
        with (patch.object(launcher, "alive"), patch("launch.os.write") as writer,
              self.assertRaisesRegex(RuntimeError, "FIFO changed")):
            launcher.write_unlock("b" * 64)
        writer.assert_not_called()
        self.assertEqual(os.read(reader, 1), b"")

    def test_profile_name_conflict_keeps_the_other_container_and_removes_losing_fifo(self):
        owner = self.account_fixture()
        contender = self.account_launcher(router_namespace="contender")
        owner.prepare_account()
        contender.prepare_account()
        with (patch.object(owner, "docker", side_effect=["b" * 64, ""]) as docker,
              patch.object(owner, "write_unlock")):
            owner.start_browser("a" * 64)
        owner_create = docker.call_args_list[0].args
        with patch.object(contender, "docker", side_effect=[RuntimeError("name in use"), ""]) as docker:
            with self.assertRaisesRegex(RuntimeError, "name in use"):
                contender.start_browser("e" * 64)
            self.assertTrue(contender.cleanup())
        contender_create, query = (call.args for call in docker.call_args_list)
        self.assertEqual(query[:2], ("container", "ls"))
        self.assertIn(f"label={contender.label}", query)
        self.assertEqual(contender_create[3], owner_create[3])
        self.assertFalse(contender.state.exists())
        self.assertTrue(owner.unlock.exists())

    def test_account_cleanup_keeps_expected_artifacts_and_lease_until_removal_is_confirmed(self):
        launcher = self.account_fixture()
        launcher.prepare_account()
        launcher.containers["browser"] = "b" * 64
        viewer = launcher.setup / "viewer.sock"
        viewer_pending = launcher.setup / "viewer.pending.sock"
        lock = launcher.setup / "viewer.lock"
        preparation = launcher.setup / "8e98576f-d649-4650-829a-05c64c9d9061.teams-join.json"
        control = launcher.control / "control.sock"
        self.account_socket(viewer, 0o600)
        self.account_socket(viewer_pending, 0o600)
        self.account_socket(control, 0o000)
        lock.mkdir(mode=0o700)
        preparation.touch(mode=0o600)
        second = launcher.setup / "77abcb52-8490-4c36-8c28-a79f97b6d04c.teams-join.json"
        staged = launcher.setup / f"{second.name}.staged01.pending"
        second.touch(mode=0o600)
        staged.touch(mode=0o600)
        for path in (lock, preparation, second, staged):
            self.account_owners[path] = (10001, 10001)
        artifacts = (launcher.unlock, viewer, viewer_pending, lock, preparation, second, staged, control)
        with patch.object(launcher, "docker", side_effect=["", RuntimeError("remove failed")]):
            self.assertFalse(launcher.cleanup())
        self.assertTrue(all(path.exists() for path in artifacts))
        self.assertTrue((launcher.state / "run").exists())
        unexpected = launcher.setup / "unexpected"
        unexpected.touch()
        with patch.object(launcher, "docker", return_value=""):
            self.assertFalse(launcher.cleanup())
        self.assertFalse(any(path.exists() for path in artifacts))
        self.assertTrue(unexpected.exists())
        self.assertTrue((launcher.state / "run").exists())

    def test_account_cleanup_preserves_wrong_owner_and_symlink_at_expected_paths(self):
        launcher = self.account_fixture()
        launcher.prepare_account()
        self.key.chmod(0o600)
        preparation = launcher.setup / "8e98576f-d649-4650-829a-05c64c9d9061.teams-join.json"
        preparation.symlink_to(self.key)
        viewer = launcher.setup / "viewer.sock"
        self.account_socket(viewer, 0o600, owner=(10001, 0))
        self.assertFalse(launcher.cleanup())
        self.assertTrue(viewer.exists())
        self.assertTrue(preparation.is_symlink())
        viewer.unlink()
        self.assertFalse(launcher.cleanup())
        self.assertTrue(preparation.is_symlink())
        self.assertTrue((launcher.state / "run").exists())
        self.assertEqual(self.key.read_bytes(), b"synthetic key\n")

    def test_account_cleanup_preserves_lease_with_unexpected_top_level_entry(self):
        launcher = self.account_fixture()
        launcher.prepare_account()
        unexpected = launcher.state / "unexpected"
        unexpected.touch()
        self.assertFalse(launcher.cleanup())
        self.assertTrue(unexpected.exists())
        self.assertTrue((launcher.state / "run").exists())

    def test_account_failed_create_recovers_and_retires_only_its_own_container(self):
        launcher = self.account_fixture()
        launcher.prepare_account()
        browser = "b" * 64
        info = self.profile.stat()
        name = f"cp-profile-{info.st_dev:x}-{info.st_ino:x}"
        result = f"{launcher.name}-net {'a' * 64}\n{name} {browser}"
        with patch.object(launcher, "docker", side_effect=[RuntimeError("create failed"), result, "", ""]) as docker:
            with self.assertRaisesRegex(RuntimeError, "create failed"):
                launcher.start_browser("a" * 64)
            self.assertTrue(launcher.cleanup())
        self.assertEqual([call.args[-1] for call in docker.call_args_list[2:]], [browser, browser])
        self.assertFalse(launcher.state.exists())

    def test_account_cleanup_retains_setup_when_docker_cannot_confirm_failed_service_create(self):
        launcher = self.account_fixture()
        launcher.prepare_account()
        with patch.object(launcher, "docker", side_effect=[RuntimeError("create failed"), RuntimeError("list failed")]):
            with self.assertRaisesRegex(RuntimeError, "create failed"):
                launcher.create("service", launcher.cfg.service_image, "", [])
            self.assertFalse(launcher.cleanup())
        self.assertTrue(launcher.unlock.exists())
        self.assertTrue((launcher.state / "run").exists())

    def test_account_startup_failure_retires_browser_before_releasing_lease(self):
        launcher = self.account_fixture()
        launcher.prepare_account()
        browser = "b" * 64
        control = launcher.control / "control.sock"
        self.account_socket(control, 0o000)
        responses = [browser, "", '{"Running": true}', '{"Running": false, "ExitCode": 1}', "", ""]
        with (patch.object(launcher, "configure_network", return_value="a" * 64),
              patch.object(launcher, "write_unlock", side_effect=lambda _: launcher.unlock.unlink()),
              patch.object(launcher, "docker", side_effect=responses) as docker,
              patch("launch.time.sleep")):
            with self.assertRaisesRegex(RuntimeError, "browser exited with code 1"):
                launcher.start()
            self.assertTrue(launcher.cleanup())
        self.assertEqual([call.args[0] for call in docker.call_args_list],
                         ["create", "start", "inspect", "inspect", "stop", "rm"])
        self.assertEqual(docker.call_args.args[-1], browser)
        self.assertFalse(launcher.state.exists())

    def test_account_readiness_requires_published_owner_socket_and_consumed_fifo(self):
        launcher = self.account_fixture()
        launcher.prepare_account()
        control = launcher.control / "control.sock"
        self.account_socket(control, 0o000)
        self.assertFalse(launcher.socket_ready())
        control.chmod(0o600)
        with self.assertRaisesRegex(RuntimeError, "FIFO still present"):
            launcher.socket_ready()
        launcher.unlock.unlink()
        self.account_owners[control] = (10001, 0)
        with self.assertRaisesRegex(RuntimeError, "control socket group"):
            launcher.socket_ready()
        self.account_owners[control] = (10001, 10001)
        self.assertTrue(launcher.socket_ready())

    def test_account_cleanup_retains_lease_if_docker_create_identity_is_unknown(self):
        launcher = self.account_fixture()
        launcher.prepare_account()
        with patch.object(launcher, "docker", return_value="unknown") as docker:
            with self.assertRaisesRegex(ValueError, "invalid container identity"):
                launcher.start_browser("a" * 64)
            self.assertFalse(launcher.cleanup())
        docker.assert_called_once()
        self.assertTrue(launcher.unlock.exists())
        self.assertTrue((launcher.state / "run").exists())

    def test_account_profile_replacement_prevents_browser_creation(self):
        launcher = self.account_fixture()
        launcher.prepare_account()
        self.profile.rename(self.profile.with_suffix(".original"))
        self.profile.mkdir(mode=0o700)
        with patch.object(launcher, "docker") as docker:
            with self.assertRaisesRegex(RuntimeError, "profile changed"):
                launcher.start_browser("a" * 64)
            self.assertTrue(launcher.cleanup())
        docker.assert_not_called()
        self.assertFalse(launcher.state.exists())

    def test_failed_egress_prevents_any_workload_start(self):
        launcher = Launcher(self.settings())
        with (patch.object(launcher, "configure_network", side_effect=RuntimeError("nft failed")),
              patch.object(launcher, "docker") as docker, self.assertRaises(RuntimeError)):
            launcher.start()
        docker.assert_not_called()

    def test_cleanup_retires_roles_in_order_and_preserves_filters_on_link_failure(self):
        launcher = Launcher(self.settings())
        launcher.containers = {"net": "netid", "browser": "browserid", "service": "serviceid"}
        launcher.pair_created = launcher.policy_attempted = True
        with (patch.object(launcher, "router", side_effect=RuntimeError("link busy")) as router,
              patch.object(launcher, "docker") as docker):
            self.assertFalse(launcher.cleanup())
        self.assertEqual([call.args[-1] for call in docker.call_args_list if call.args[0] == "rm"],
                         ["serviceid", "browserid", "netid"])
        router.assert_called_once_with("ip", "link", "delete", "dev", launcher.edge)

    def test_cleanup_preserves_unexpected_entries(self):
        launcher = Launcher(self.settings())
        launcher.state = self.root
        launcher.control = self.root / "control"
        launcher.control.mkdir()
        (self.root / "run").touch()
        collision = launcher.control / "control.sock"
        collision.write_text("untouched")
        self.assertFalse(launcher.cleanup())
        self.assertEqual(collision.read_text(), "untouched")
        self.assertTrue((self.root / "run").exists())

    def test_socket_mode_can_settle_after_bind(self):
        launcher = Launcher(self.settings())
        launcher.control = self.root
        path = self.root / "control.sock"
        path.touch()
        with (patch.object(Path, "lstat", side_effect=lambda: self.socket_stat(path.stat())),
              patch("launch.UID", os.getuid())):
            path.chmod(0o755)
            self.assertFalse(launcher.socket_ready())
            path.chmod(0o600)
            self.assertTrue(launcher.socket_ready())

    def test_startup_deadline_prevents_further_commands(self):
        launcher = Launcher(self.settings())
        launcher.deadline = 0
        with patch("launch.subprocess.run") as run, self.assertRaisesRegex(RuntimeError, "90 seconds"):
            launcher.run("docker", "start")
        run.assert_not_called()


if __name__ == "__main__":
    unittest.main()
