#!/usr/bin/env python3
"""Configure and access a running Callperch account browser."""

import argparse
import getpass
import json
import os
from pathlib import Path
import re
import stat
import subprocess
import sys
import tempfile
import uuid
import warnings

sys.dont_write_bytecode = True
sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from launch import DOCKER, ENV, RUNTIME, UID, config, trusted_file


def publish(path, content, replace=False):
    """Publish a complete owner-only file on the same mount."""
    with tempfile.NamedTemporaryFile(
        dir=path.parent, prefix=f"{path.name}.", suffix=".pending", delete=False,
    ) as temporary:
        staged = Path(temporary.name)
        try:
            os.fchown(temporary.fileno(), UID, UID)
            temporary.write(content)
            temporary.flush()
            if replace:
                staged.replace(path)
            else:
                os.link(staged, path)
        finally:
            if staged.exists():
                staged.unlink()


def private_directory(path):
    info = path.lstat()
    if not stat.S_ISDIR(info.st_mode) or info.st_uid != UID or stat.S_IMODE(info.st_mode) != 0o700:
        raise ValueError("account browser state directory is not private")


def viewer_command(settings, state):
    profile = settings.account_browser.profile_directory
    info = profile.stat()
    name = f"cp-profile-{info.st_dev:x}-{info.st_ino:x}"
    label = (state / "run").read_text().split()[1]
    docker = [*DOCKER, f"--config={state}"]
    result = subprocess.run([*docker, "inspect", name], capture_output=True, check=True, env=ENV, timeout=5)
    browser, = json.loads(result.stdout)
    key, value = label.split("=", 1)
    if not browser["State"]["Running"] or browser["Config"]["Labels"].get(key) != value:
        raise ValueError("the account browser is not owned by this launcher")
    return [
        *docker, "exec", "--user", f"{UID}:{UID}", name, "/usr/local/bin/callperch-account-viewer",
    ]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("config", type=Path)
    commands = parser.add_subparsers(dest="command", required=True)
    commands.add_parser("viewer", help="open the time-limited viewer and print its temporary password")
    commands.add_parser("viewer-path", help="show where the private viewer socket appears")
    identity = commands.add_parser("identity", help="read the selected provider account email from stdin")
    identity.add_argument("provider", choices=("meet", "teams"))
    prepare = commands.add_parser(
        "prepare-teams",
        help="read the scheduled numeric Teams link and the separate invitation passcode",
        description="Provide the exact scheduled link on stdin and enter the invitation passcode "
                    "at the prompt. With redirected stdin, provide the passcode on the second line.",
    )
    prepare.add_argument("capture_id", type=uuid.UUID)
    args = parser.parse_args()

    try:
        if sys.platform != "linux" or os.geteuid() != 0:
            raise ValueError("account setup requires root on the Linux host")
        trusted_file(args.config.absolute())
        settings = config(args.config)
        if not settings.account_browser:
            raise ValueError("account_browser configuration is required")
        state = RUNTIME / settings.router_namespace
        setup = state / "setup"
        private_directory(setup)

        if args.command == "viewer-path":
            print(setup / "viewer.sock")
        elif args.command == "viewer":
            command = viewer_command(settings, state)
            os.execvpe(command[0], command, ENV)
        elif args.command == "identity":
            email = sys.stdin.readline(321).strip()
            if not re.fullmatch(r"[!-?A-~]+@[!-?A-~]+", email) or len(email) > 320:
                raise ValueError("enter one valid provider account email")
            profile = settings.account_browser.profile_directory
            private_directory(profile)
            publish(profile / f"{args.provider}-account", (email + "\n").encode(), replace=True)
        else:
            url = sys.stdin.readline(4098).rstrip("\n")
            if (args.capture_id.version != 4 or len(url) > 4096
                    or not re.fullmatch(r"https://teams\.microsoft\.com/meet/[0-9]+(?:\?[^#\\]*)?", url)
                    or not re.fullmatch(r"[!-~]+", url)):
                raise ValueError("enter the exact scheduled numeric Teams meeting link")
            if sys.stdin.isatty():
                with warnings.catch_warnings():
                    warnings.simplefilter("error", getpass.GetPassWarning)
                    passcode = getpass.getpass("Invitation passcode: ")
            else:
                passcode = sys.stdin.readline(130).rstrip("\n")
            if not re.fullmatch(r"[!-~]{1,128}", passcode):
                raise ValueError("enter the separate meeting passcode from the invitation")
            body = {"capture_id": str(args.capture_id), "meeting_url": url, "passcode": passcode}
            publish(setup / f"{args.capture_id}.teams-join.json", json.dumps(body).encode())
    except (OSError, ValueError, LookupError, EOFError, getpass.GetPassWarning, subprocess.SubprocessError) as error:
        print(f"Callperch account setup failed ({type(error).__name__})", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
