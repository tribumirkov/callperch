"""Bind Trivy's config ID to the Docker or OCI artifact named by the caller."""

import hashlib
import json
from pathlib import Path
import sys
import tarfile


def digest(data):
    return "sha256:" + hashlib.sha256(data).hexdigest()


def read_identity(archive, image):
    def read(name):
        return archive.extractfile(name).read()

    entry, = json.loads(read("manifest.json"))
    config_bytes = read(entry["Config"])
    config_id = digest(config_bytes)
    config = json.loads(config_bytes)
    if (config["os"], config["architecture"]) != (image["Os"], image["Architecture"]):
        raise ValueError("Docker archive platform differs from inspected image")
    if config["rootfs"]["diff_ids"] != image["RootFS"]["Layers"]:
        raise ValueError("Docker archive layers differ from inspected image")

    descriptor = image.get("Descriptor")
    manifest = None
    if descriptor:
        def resolve(item):
            item_id = item["digest"]
            data = read("blobs/" + item_id.replace(":", "/"))
            if digest(data) != item_id:
                raise ValueError(f"OCI descriptor content mismatch: {item_id}")
            document = json.loads(data)
            if "config" in document:
                return item_id, document
            platform = (config["os"], config["architecture"])
            child, = [desc for desc in document["manifests"] if (
                desc.get("platform", {}).get("os"),
                desc.get("platform", {}).get("architecture"),
            ) == platform]
            return resolve(child)

        manifest, document = resolve(descriptor)
        if document["config"]["digest"] != config_id:
            raise ValueError("OCI manifest references a different image config")
        if [layer["digest"].replace(":", "/") for layer in document["layers"]] != [
            layer.removeprefix("blobs/") for layer in entry["Layers"]
        ]:
            raise ValueError("OCI manifest references different layer blobs")
    elif image["Id"] != config_id:
        raise ValueError("Cannot map Docker image ID to archive config")

    return {"config": config_id, "manifest": manifest, "image": image["Id"],
            "platform": f"{config['os']}/{config['architecture']}"}


folder = Path(sys.argv[1])
image, = json.loads((folder / "image.json").read_bytes())
with tarfile.open(folder / "image.tar") as archive:
    evidence = read_identity(archive, image)
reference = (folder / "requested-reference").read_text().strip()
if "@" in reference:
    requested_digest = reference.rsplit("@", 1)[1]
    available = {ref.rsplit("@", 1)[1] for ref in image["RepoDigests"] or ()}
    if requested_digest not in available or evidence["manifest"] != requested_digest:
        sys.exit("Requested repository digest is not the verified local platform manifest")
elif evidence["image"] != reference:
    sys.exit("Inspected image does not match the requested immutable image ID")
print(json.dumps(evidence))
