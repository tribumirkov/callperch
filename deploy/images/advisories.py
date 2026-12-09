"""Evaluate fresh scanner output for one exact Callperch image."""

from datetime import datetime, timedelta, timezone
from pathlib import Path
import json
import re
import sys


def load(path):
    return json.loads(path.read_bytes())


def require(condition, message):
    if not condition:
        raise ValueError(message)


def fresh(value, source, max_age):
    # Trivy uses Go RFC3339 timestamps with nanosecond precision.
    value = re.sub(r"(\.\d{6})\d+(?=Z|[+-]|$)", r"\1", value)
    timestamp = datetime.fromisoformat(value.replace("Z", "+00:00"))
    if timestamp.tzinfo is None:
        timestamp = timestamp.replace(tzinfo=timezone.utc)
    age = datetime.now(timezone.utc) - timestamp
    require(-timedelta(minutes=5) <= age <= max_age, f"{source} timestamp is stale: {timestamp}")
    print(f"{source} timestamp {timestamp}")


def trivy(folder, image_id, family="debian", version=r"13(?:\.\d+)?"):
    report = load(folder / "trivy.json")
    fresh(load(folder / "trivy-db.json")["UpdatedAt"], "Trivy DB", timedelta(days=2))
    metadata = report["Metadata"]
    distro = metadata["OS"]
    identity = load(folder / "identity.json")
    require(identity["image"] == image_id and metadata["ImageID"] == identity["config"],
            "Trivy scanned a different image")
    require(metadata["DiffIDs"] == load(folder / "image.json")[0]["RootFS"]["Layers"],
            "Trivy scanned different image layers")
    require(
        distro["Family"] == family
        and re.fullmatch(version, distro["Name"])
        and not distro.get("EOSL"),
        f"Unsupported OS or advisory coverage: {distro}",
    )
    os_result, = [
        result for result in report["Results"]
        if result["Class"] == "os-pkgs" and result["Type"] == family
    ]
    packages = {package["Name"]: package for package in os_result["Packages"]}
    require({"libc6", "libgcc-s1"} <= packages.keys(), "Incomplete OS package inventory")
    require(all(package.get("Repository", {}).get("Class") == "official"
                for package in os_result["Packages"]),
            "Package inventory includes a source outside the distro advisory coverage")
    print(f"Trivy inventoried {len(os_result['Packages'])} {family} package entries")
    blocked = False
    for result in report["Results"]:
        for finding in result.get("Vulnerabilities") or ():
            severity = finding["Severity"]
            fixed = finding.get("FixedVersion") or "unfixed"
            print(f"Trivy {severity} {finding['VulnerabilityID']} {finding['PkgName']} "
                  f"{finding['InstalledVersion']} -> {fixed}")
            blocked |= severity in {"HIGH", "CRITICAL"}
    return packages, blocked


def nvd(folder, name):
    report = load(folder / name)
    fresh(report["timestamp"], "NVD", timedelta(hours=2))
    records = report["vulnerabilities"]
    require(report["format"] == "NVD_CVE" and report["startIndex"] == 0
            and report["totalResults"] == len(records), "Incomplete NVD result")
    return [record["cve"] for record in records]


def sqlite(folder):
    version = (folder / "sqlite-version").read_text().strip()
    require(version == "3.54.1", "Unexpected bundled SQLite version")
    control = nvd(folder, "sqlite-control.json")
    require([cve["id"] for cve in control] == ["CVE-2026-119374"],
            "NVD SQLite query missed the known vulnerable 3.53.4 FTS5 control")
    blocked = False
    for cve in nvd(folder, "sqlite-nvd.json"):
        issue = cve["id"]
        description = next(item["value"] for item in cve["descriptions"] if item["lang"] == "en")
        # rusqlite compiles sqlite3.c. The .recover dot-command is implemented
        # in the CLI shell, which is absent from the service image.
        if issue == "CVE-2026-119586" and description.startswith("SQLite command-line shell"):
            print(f"SQLite {version} {issue} affects the absent SQLite CLI")
            continue
        scores = [
            item["cvssData"]["baseScore"]
            for key, items in cve.get("metrics", {}).items() if key.startswith("cvssMetric")
            for item in items
        ]
        print(f"SQLite {version} {issue} {cve['vulnStatus']} CVSS {scores or 'unscored'}")
        blocked |= not scores or max(scores) >= 7
    return blocked


def chrome(folder, packages):
    installed = packages["google-chrome-stable"]
    require(installed["Arch"] == "amd64", "Chrome package must be linux/amd64")
    require(load(folder / "identity.json")["platform"] == "linux/amd64",
            "Account browser image must be linux/amd64")

    def parse(value):
        require(re.fullmatch(r"[0-9]+(?:\.[0-9]+){3}", value), "invalid Chrome version")
        return tuple(map(int, value.split(".")))

    releases = load(folder / "chrome-stable.json")["releases"]
    prefix = "chrome/platforms/linux/channels/stable/versions/"
    require(releases and all(row["name"].startswith(prefix)
                              and "endTime" not in row.get("serving", {}) for row in releases),
            "Chrome stable release response invalid")
    latest = max(parse(row["version"]) for row in releases)
    require(parse(installed["Version"]) == latest,
            f"Chrome {installed['Version']} does not match the current Linux stable release")
    print(f"Google Chrome {installed['Version']} matches the current Linux stable release")


def main():
    image_id, directory, *mode = sys.argv[1:]
    folder = Path(directory)
    if mode == ["account-browser"]:
        packages, blocked = trivy(folder, image_id, "ubuntu", r"26\.04")
        chrome(folder, packages)
        blocked |= sqlite(folder)
        require(not blocked, f"Security gate blocked account browser {image_id}")
        print(f"Security gate passed account browser {image_id}")
        return
    require(not mode or mode == ["service"], "invalid image verification mode")
    packages, blocked = trivy(folder, image_id)
    require("sqlite3" not in packages, "SQLite CLI requires a separate applicability review")
    require(not any(name.startswith("chromium") for name in packages),
            "Service contains an unverified Chromium package")
    blocked |= sqlite(folder)
    require(not blocked, f"Security gate blocked service {image_id}")
    print(f"Security gate passed service {image_id}")


if __name__ == "__main__":
    try:
        main()
    except (ValueError, KeyError, TypeError, OSError) as error:
        sys.exit(f"Image verification failed: {error}")
