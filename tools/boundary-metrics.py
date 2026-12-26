"""Count dependency and ownership indicators at a Git revision, using only Python 3.11+ and Git."""
from collections import Counter, defaultdict
from io import BytesIO
from pathlib import PurePosixPath
import re
import subprocess
import sys
import tarfile
import tomllib


def snapshot(revision):
    sha = subprocess.check_output(["git", "rev-parse", "--verify", "--end-of-options",
                                   revision + "^{commit}"], text=True).strip()
    print("revision", sha)
    data = subprocess.check_output(["git", "archive", sha, "crates", "Cargo.toml", "Cargo.lock"])
    with tarfile.open(fileobj=BytesIO(data)) as archive:
        return {p.name: archive.extractfile(p).read().decode()
                for p in archive if p.isfile() and p.name.endswith((".rs", ".toml", ".lock"))}


def measure(files):
    workspace = tomllib.loads(files["Cargo.toml"])["workspace"]
    packages = tomllib.loads(files["Cargo.lock"])["package"]
    print("locked packages", len(packages))
    members = {PurePosixPath(path).name for path in workspace["members"]}
    imports = defaultdict(set)
    counters = Counter()
    for root in workspace["members"]:
        name = PurePosixPath(root).name
        manifest = tomllib.loads(files[root + "/Cargo.toml"])
        direct = set()
        for scope in [manifest, *manifest.get("target", {}).values()]:
            for kind in ["dependencies", "dev-dependencies", "build-dependencies"]:
                direct.update(scope.get(kind, {}))
        locked = next(p for p in packages if p["name"] == name)
        assert direct == {dep.split()[0] for dep in locked["dependencies"]}
        print(name, "direct", len(direct), "internal", sorted(direct & members))
        for path, body in sorted(files.items()):
            if not path.startswith(root + "/src/") or not path.endswith(".rs"):
                continue
            rel = PurePosixPath(path).relative_to(root + "/src")
            if "tests" in rel.parts or rel.name == "tests.rs" or rel.name.endswith("_tests.rs"):
                continue
            # Text indicators only. Inline test modules, cfg branches and macros may affect counts.
            code = re.sub(r"(?m)^\s*//.*$", "", body)
            module = name + "/" + rel.parts[0].removesuffix(".rs")
            for target in re.findall(r"\bcrate::([a-z_]\w*)::", code):
                if target != module.split("/")[1]:
                    imports[module].add(name + "/" + target)
            for token in ["Mutex", "RwLock", "Arc", "TianyiClient", "unsafe", "unbounded_channel"]:
                counters[name, token] += len(re.findall(rf"\b{token}\b", code))
            if name in ("tianyi-gui", "tianyi-cli"):
                # Direct endpoint calls only, regardless of whether the receiver is named client.
                endpoints = r"list_files|search_files|get_capacity|get_download_url|create_folder|delete|copy_to|move_to|rename"
                calls = re.findall(rf"\bclient\s*\.\s*({endpoints})\s*\(", code)
                counters[name, "client endpoints"] += len(calls)
    for name in sorted(members):
        print(name, {key: n for (owner, key), n in counters.items() if owner == name})
    inbound = Counter(target for deps in imports.values() for target in deps)
    for module in sorted(set(imports) | set(inbound)):
        print(module, "in", inbound[module], "out", len(imports[module]))


if __name__ == "__main__":
    measure(snapshot(sys.argv[1] if len(sys.argv) > 1 else "HEAD"))
