"""Portable checks of the deployment contract. No Docker or root required."""

from copy import deepcopy
import json
import os
from pathlib import Path
import socket
import tempfile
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
        self.assertEqual(service[-1], "serve")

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
        with socket.socket(socket.AF_UNIX) as listener, patch("launch.UID", os.getuid()):
            listener.bind(str(path))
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
