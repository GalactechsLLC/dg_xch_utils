"""Run deterministic standard .gplot tests serially on a mounted macOS RAM disk."""

import argparse
import hashlib
import os
import plistlib
import re
import shutil
import subprocess
import tempfile
from pathlib import Path


def require_ram_disk(mount):
    images = plistlib.loads(subprocess.check_output(["/usr/bin/hdiutil", "info", "-plist"]))
    for image in images["images"]:
        if not image.get("image-path", "").startswith("ram://") or image.get("shadow-path"):
            continue
        for entity in image["system-entities"]:
            if entity.get("mount-point") == str(mount) and mount.is_mount():
                return
    raise SystemExit(f"Refusing to write outside a mounted ram:// volume: {mount}")


def swapouts():
    pressure = subprocess.check_output(
        ["/usr/sbin/sysctl", "-n", "kern.memorystatus_vm_pressure_level"]
    )
    if int(pressure) != 1:
        raise SystemExit("Memory pressure above normal, stopping")
    stats = subprocess.check_output(["/usr/bin/vm_stat"], text=True)
    match = re.search(r"^Swapouts:\s+(\d+)", stats, re.MULTILINE)
    if not match:
        raise SystemExit("Unable to read system swap-out counter")
    return int(match[1])


def run(binary, directory, backend, k, budget):
    output = directory / f"{backend}-{k}.gplot"
    if shutil.disk_usage(directory).free < (128 << 20) + (4 << k):
        raise SystemExit("Insufficient space for another plot on the RAM disk")
    command = [
        binary, "--backend", backend, "--k", str(k),
        "--memory-mib", str(budget), "--output", output,
    ]
    env = os.environ.copy()
    for name in ("HOME", "TMPDIR", "TMP", "TEMP", "XDG_CACHE_HOME"):
        env[name] = str(directory)
    initial = swapouts()
    with subprocess.Popen(command, cwd=directory, env=env) as child:
        try:
            while child.poll() is None:
                try:
                    child.wait(timeout=0.25)
                except subprocess.TimeoutExpired:
                    pass
                if swapouts() != initial:
                    raise SystemExit("System swap-outs increased, stopping")
        finally:
            if child.poll() is None:
                child.kill()
        if child.returncode:
            raise SystemExit(f"{backend} failed with status {child.returncode}")
    digest = hashlib.sha256()
    with output.open("rb") as source:
        for chunk in iter(lambda: source.read(1 << 20), b""):
            digest.update(chunk)
    output.unlink()
    print(f"k={k} {backend} sha256={digest.hexdigest()}", flush=True)
    return digest.digest()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("mount", type=Path)
    parser.add_argument("--binary", type=Path)
    parser.add_argument("--k", type=int, nargs="+", choices=range(18, 29, 2), default=[18])
    parser.add_argument("--backend", choices=["cpu", "metal", "both"], default="both")
    args = parser.parse_args()
    mount = args.mount.resolve(strict=True)
    require_ram_disk(mount)
    binary = (args.binary or mount / "target/release/examples/mac_gplot").resolve(strict=True)
    backends = ["cpu", "metal"] if args.backend == "both" else [args.backend]
    with tempfile.TemporaryDirectory(dir=mount) as temp:
        for k in args.k:
            results = []
            for backend in backends:
                # Allow the CPU's partitioned match index at k28 strength 2.
                k28 = 9216 if backend == "cpu" else 10240
                budget = {24: 1024, 26: 3072, 28: k28}.get(k, 512)
                results.append(run(binary, Path(temp), backend, k, budget))
            if len(set(results)) != 1:
                raise SystemExit(f"k={k} CPU and Metal outputs differ")


if __name__ == "__main__":
    main()
