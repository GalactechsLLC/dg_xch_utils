"""Compare the DGX CUDA helper with xchplot2 on Linux tmpfs using disposable identities."""

import argparse
import json
import os
from pathlib import Path
import re
import resource
import shutil
import statistics
import subprocess
import tempfile
import time


# Compressed BLS G1 generator. Never use real farming credentials for a benchmark.
FARMER = (
    "97f1d3a73197d7942695638c4fa9ac0fc3688c4f9774b905"
    "a14e3a3f171bac586c55e83ff97a1aeffb3af00adb22c6bb"
)


def counters():
    usage = resource.getrusage(resource.RUSAGE_CHILDREN)
    vm = dict(line.split() for line in Path("/proc/vmstat").read_text().splitlines())
    return usage.ru_inblock, usage.ru_oublock, int(vm["pswpin"]), int(vm["pswpout"])


def run(args, tool, work):
    count = args.plots + 1
    output = work / "plots"
    temp = work / "tmp"
    cache = work / "cache"
    for directory in (output, temp, cache):
        directory.mkdir()
    env = {
        k: v for k, v in os.environ.items()
        if not k.startswith(("DGX_", "XCHPLOT2_"))
    }
    env.update(
        HOME=str(work), TMPDIR=str(temp), TMP=str(temp), TEMP=str(temp),
        CUDA_CACHE_PATH=str(cache), XDG_CACHE_HOME=str(cache),
    )
    if tool != "xchplot2":
        env["DGX_POS2_BENCHMARK_BATCH"] = "1"
        cmd = [
            args.dgx, "--device", "0", "--k", "28", "--strength", "2",
            "--farmer-key", FARMER, "--contract", "44" * 32,
            "--memory-mib", str(args.dgx_memory_mib), "--max-entries", "310000000",
            "--max-work", "10000000000", "--count", str(count), "--output", output,
        ]
        if tool in ("packed", "dense", "indexed", "ranked", "rectangles"):
            cmd.append(f"--{tool}")
    else:
        cmd = [
            args.xchplot2, "bench", "--devices", "gpu0", "--tier", "auto",
            "-k", "28", "-s", "2", "-n", str(args.plots), "--warmup", "1",
            "--keep", "--json", "-o", output,
        ]

    before = counters()
    start = time.monotonic()
    proc = subprocess.run(cmd, cwd=work, env=env, capture_output=True, text=True)
    wall = time.monotonic() - start
    io = [end - begin for end, begin in zip(counters(), before)]
    if proc.returncode:
        raise SystemExit(f"{tool} failed with exit code {proc.returncode}\n{proc.stderr}")
    packed = tool in ("packed", "dense", "indexed", "ranked", "rectangles")
    magic = {"packed": b"DGXP\x01", "dense": b"DGXP\x02", "indexed": b"DGXP\x03",
             "ranked": b"DGXP\x04", "rectangles": b"DGXP\x05"}.get(tool, b"PoS2\x02")
    files = list(output.glob("*.dgplot" if packed else "*.gplot"))
    minimum = {"ranked": 960_000_000, "rectangles": 950_000_000}.get(tool, 980_000_000)
    if len(files) != count or any(not minimum < f.stat().st_size < 1_020_000_000 for f in files):
        raise SystemExit(f"{tool} did not retain {count} complete k28 files")
    for path in files:
        with path.open("rb") as plot:
            header = plot.read(41)
        if header[:5] != magic or header[37:] != bytes([28, 2, 1, 0]):
            raise SystemExit(f"{tool} unexpected file layout in {path.name}")

    if tool != "xchplot2":
        rows = re.findall(r"^plot=(\d+) elapsed=([0-9.]+) ", proc.stdout, re.M)
        expected = list(range(1, count + 1))
        if [int(row[0]) for row in rows] != expected:
            raise SystemExit("Missing DGX publication timestamps")
        encoders = re.findall(r"^benchmark_encoding plot=(\d+) backend=(\w+)$", proc.stdout, re.M)
        if [int(i) for i, _ in encoders] != expected:
            raise SystemExit(
                f"{tool} missing or invalid encoding markers. Rebuild the DGX CUDA helper."
            )
        for ordinal, backend in encoders:
            if backend != "cuda":
                raise SystemExit(
                    f"{tool} plot {ordinal} used {backend} encoding. "
                    "Every retained plot, including the warmup, must use CUDA group packing."
                )
        seconds = (float(rows[-1][1]) - float(rows[0][1])) / args.plots
    else:
        report = json.loads(proc.stdout)["passes"][0]
        if report["plots_written"] != count or report["plots_measured"] != args.plots:
            raise SystemExit("Unexpected xchplot2 measurement window")
        seconds = report["s_per_plot"]
    mean_size = statistics.mean(f.stat().st_size for f in files)
    print(f"{tool}  {seconds:.6f} s/plot  {wall:.3f} s wall  {mean_size:.0f} bytes/plot  "
          f"input/output blocks {io[:2]}  system swap pages in/out {io[2:]}", flush=True)
    if any(io):
        raise SystemExit("Physical I/O or system swapping detected. Repeat on an idle, warmed host.")
    return seconds


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("dgx", type=Path, help="path to dg_xch_plotter_cuda")
    parser.add_argument("xchplot2", type=Path, help="path to the native CUDA reference binary")
    parser.add_argument("--plots", type=int, default=10, help="measured plots per run, plus one warmup")
    parser.add_argument("--ram", type=Path, default=Path("/dev/shm"))
    parser.add_argument("--dgx-memory-mib", type=int, default=12288,
                        help="DGX managed memory budget, use 20480 to allow overlapped V5 batches")
    parser.add_argument("--packed", action="store_true", help="also time experimental DGX .dgplot batches")
    parser.add_argument("--dense", action="store_true", help="also time denser DGXP v2 batches")
    parser.add_argument("--indexed", action="store_true", help="also time indexed DGXP v3 batches")
    parser.add_argument("--ranked", action="store_true", help="also time ranked DGXP v4 batches")
    parser.add_argument("--rectangles", action="store_true", help="also time experimental DGXP v5 batches with GPU detection and CPU rectangle selection")
    args = parser.parse_args()
    if args.plots < 1:
        parser.error("--plots must be positive")
    if args.dgx_memory_mib < 1:
        parser.error("--dgx-memory-mib must be positive")
    args.dgx = args.dgx.resolve(strict=True)
    args.xchplot2 = args.xchplot2.resolve(strict=True)
    ram = args.ram.resolve(strict=True)
    mount = subprocess.check_output(["findmnt", "-n", "-o", "FSTYPE", "-T", ram], text=True)
    if mount.strip() != "tmpfs":
        parser.error("--ram must reside on a tmpfs mount")
    print(f"DGX managed memory budget {args.dgx_memory_mib} MiB", flush=True)

    order = ["xchplot2", "dgx"]
    if args.packed:
        order.append("packed")
    if args.dense:
        order.append("dense")
    if args.indexed:
        order.append("indexed")
    if args.ranked:
        order.append("ranked")
    if args.rectangles:
        order.append("rectangles")
    times = {tool: [] for tool in order}
    for tool in order + order[::-1]:
        # A plot is about 1 GB. Keep an extra GiB for temporary data and caches.
        if shutil.disk_usage(ram).free < (args.plots + 2) * (1 << 30):
            parser.error("insufficient free tmpfs space, reduce --plots")
        with tempfile.TemporaryDirectory(dir=ram, prefix="pos2-") as directory:
            times[tool].append(run(args, tool, Path(directory)))
    dgx = statistics.mean(times["dgx"])
    ref = statistics.mean(times["xchplot2"])
    print(f"{args.plots * 2} measured plots each  DGX {dgx:.6f} s/plot  "
          f"xchplot2 {ref:.6f} s/plot  DGX throughput change {ref / dgx - 1:+.2%}")
    for tool in order[2:]:
        seconds = statistics.mean(times[tool])
        print(f"DGX {tool} {seconds:.6f} s/plot  throughput vs standard DGX "
              f"{dgx / seconds - 1:+.2%}  vs xchplot2 {ref / seconds - 1:+.2%}")


if __name__ == "__main__":
    main()
