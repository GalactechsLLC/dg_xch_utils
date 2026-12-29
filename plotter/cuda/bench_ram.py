"""Compare the DGX CUDA helper with xchplot2 on Linux tmpfs using disposable identities."""

import argparse
from collections import Counter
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


def match_threads(value):
    if value == "auto":
        return value
    if not value.isascii() or not value.isdecimal():
        raise argparse.ArgumentTypeError("expected auto or a nonnegative worker count")
    return int(value)


def dgx_options(args):
    # Keep ambient tuning out of both processes. Only forward explicit choices.
    options = {}
    if args.dgx_group_scan != "auto":
        options["DGX_CUDA_GROUP_SCAN"] = "1" if args.dgx_group_scan == "on" else "0"
    if args.dgx_cub != "auto":
        options["DGX_CUDA_CUB"] = "1" if args.dgx_cub == "on" else "0"
    if args.dgx_cub_t0:
        options["DGX_CUDA_CUB_T0"] = "1"
        options["DGX_CUDA_BUCKET_T0"] = "0"
    if args.dgx_early_slot:
        options["DGX_CUDA_EARLY_SLOT"] = "1"
    if args.dgx_early_release:
        options["DGX_CUDA_EARLY_RELEASE"] = "1"
    if args.dgx_match_threads:
        options["DGX_CUDA_MATCH_THREADS"] = str(args.dgx_match_threads)
    return options


def check_dgx_options(args, stdout, count):
    plots = re.split(r"^benchmark_layout mode=(\w+ carry=\w+)$", stdout, flags=re.M)
    layouts = Counter(plots[1::2])
    sort_marker = r"^benchmark_(cub_sort|t\d+_buckets) table=(\d+)$"
    if not layouts and not dgx_options(args) and not re.search(sort_marker, stdout, re.M):
        # Preserve default comparisons against older helpers.
        print("DGX layout and sorter unreported")
        return
    if re.search(sort_marker, plots[0], re.M):
        raise SystemExit("DGX sort reported before the first layout marker")
    if sum(layouts.values()) != count:
        raise SystemExit("Missing DGX layout markers. Rebuild the CUDA helper.")
    tables = Counter()
    buckets = Counter()
    for layout, plot in zip(plots[1::2], plots[2::2]):
        sorts = re.findall(sort_marker, plot, re.M)
        if args.dgx_cub == "off" and sorts:
            raise SystemExit("CUB or bucket sorting ran despite --dgx-cub off")
        # In auto mode a fallback may omit any CUB marker. Each reported
        # table must still appear once, in order, within its own plot.
        indices = [table for _, table in sorts]
        if indices != [table for table in "0123" if table in indices]:
            raise SystemExit("Invalid, repeated or out-of-order DGX sort marker")
        for method, table in sorts:
            if method == "cub_sort":
                tables[table] += 1
                continue
            if (method != f"t{table}_buckets" or table not in ("0", "1", "2")
                    or layout not in ("Packed carry=true", "Full carry=true")):
                raise SystemExit("Unexpected bucket marker for this layout or table")
            if layout == "Full carry=true" and "0" not in indices:
                raise SystemExit("Full table buckets require a packed T0 sort in the same plot")
            if table == "2" and ("t1_buckets", "1") not in sorts:
                raise SystemExit("T2 buckets require T1 buckets in the same plot")
            buckets[table] += 1
        if args.dgx_cub_t0 and ("cub_sort", "0") not in sorts:
            raise SystemExit("Requested CUB T0 sort did not run on every plot")
        if args.dgx_cub == "on" or args.dgx_cub_t0:
            required = "0123" if args.dgx_cub_t0 else "123"
            if not set(required).issubset(indices):
                raise SystemExit("Requested CUB or bucket sorts did not run on every plot. "
                                 "Check the cub feature, table layout and scratch capacity.")
    print(f"DGX layouts {dict(layouts)}  CUB sort counts {dict(tables)}  "
          f"T0 buckets {buckets['0']}  T1 buckets {buckets['1']}  T2 buckets {buckets['2']}")
    scans = re.findall(r"^benchmark_group_scan device=(true|false)$", stdout, re.M)
    print(f"DGX device directory scan counts {dict(Counter(scans))}")
    if args.dgx_group_scan != "auto":
        expected = "true" if args.dgx_group_scan == "on" else "false"
        if scans != [expected] * count:
            raise SystemExit("Requested directory scan did not run on every plot")
    if args.dgx_early_slot and "benchmark_early_slot allocated=true" not in stdout.splitlines():
        raise SystemExit("The requested early pinned slot was unavailable")
    if args.dgx_early_release and "benchmark_early_release publisher=true" not in stdout.splitlines():
        raise SystemExit("No publisher remained for the requested early release")
    if args.dgx_match_threads:
        workers = re.findall(r"^benchmark_match_threads count=(\d+)$", stdout, re.M)
        if args.dgx_match_threads == "auto":
            if len(workers) != count or len(set(workers)) != 1 or int(workers[0]) == 0:
                raise SystemExit("Automatic CPU matching did not run consistently on every plot")
            print(f"DGX automatic matching used {workers[0]} CPU workers")
        elif workers != [str(args.dgx_match_threads)] * count:
            raise SystemExit("Requested CPU matching threads unavailable. Check the packed "
                             "layout, AES-NI, SSSE3, CPU count and staging memory.")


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
        env.update(dgx_options(args))
        cmd = [
            args.dgx, "--device", str(args.dgx_device), "--k", "28", "--strength", "2",
            "--farmer-key", FARMER, "--contract", "44" * 32,
            "--memory-mib", str(args.dgx_memory_mib),
            "--max-work", "10000000000", "--count", str(count), "--output", output,
        ]
        if args.dgx_max_entries is not None:
            cmd.extend(["--max-entries", str(args.dgx_max_entries)])
    else:
        cmd = [
            args.xchplot2, "bench", "--devices", f"gpu{args.xch_device}", "--tier", "auto",
            "-k", "28", "-s", "2", "-n", str(args.plots), "--warmup", "1",
            "--no-auto-spill", "--keep", "--json", "-o", output,
        ]
        if args.max_vram_mib is not None:
            cmd.extend(["--max-vram", f"{args.max_vram_mib}M"])

    before = counters()
    start = time.monotonic()
    proc = subprocess.run(cmd, cwd=work, env=env, capture_output=True, text=True)
    wall = time.monotonic() - start
    io = [end - begin for end, begin in zip(counters(), before)]
    if proc.returncode:
        raise SystemExit(f"{tool} failed with exit code {proc.returncode}\n{proc.stderr}")
    files = list(output.glob("*.gplot"))
    if len(files) != count or any(not 980_000_000 < f.stat().st_size < 1_020_000_000 for f in files):
        raise SystemExit(f"{tool} did not retain {count} complete k28 files")
    for path in files:
        with path.open("rb") as plot:
            header = plot.read(41)
        if header[:5] != b"PoS2\x02" or header[37:] != bytes([28, 2, 1, 0]):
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
        check_dgx_options(args, proc.stdout, count)
        seconds = (float(rows[-1][1]) - float(rows[0][1])) / args.plots
    else:
        report = json.loads(proc.stdout)["passes"][0]
        if report["plots_written"] != count or report["plots_measured"] != args.plots:
            raise SystemExit("Unexpected xchplot2 measurement window")
        seconds = report["s_per_plot"]
    mean_size = statistics.mean(f.stat().st_size for f in files)
    print(f"{tool}  warm {seconds:.6f} s/plot  wall {wall:.3f} s "
          f"({wall / count:.6f} s/plot)  {mean_size:.0f} bytes/plot  "
          f"input/output blocks {io[:2]}  system swap pages in/out {io[2:]}", flush=True)
    if any(io):
        raise SystemExit("Physical I/O or system swapping detected. Repeat on an idle, warmed host.")
    return seconds, wall / count


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("dgx", type=Path, help="path to dg_xch_plotter_cuda")
    parser.add_argument("xchplot2", type=Path, help="path to the native CUDA reference binary")
    parser.add_argument("--plots", type=int, default=10, help="measured plots per run, plus one warmup")
    parser.add_argument("--ram", type=Path, default=Path("/dev/shm"))
    parser.add_argument("--dgx-device", type=int, default=0, help="DGX CUDA device ordinal")
    parser.add_argument("--xch-device", type=int,
                        help="xchplot2 GPU ordinal (defaults to --dgx-device)")
    parser.add_argument("--dgx-cub", choices=("auto", "off", "on"), default="auto",
                        help="use helper defaults, disable CUB and buckets, or require CUB T1-T3 "
                             "on every plot (bucket sorts allowed for T1 and T2)")
    parser.add_argument("--dgx-cub-t0", action="store_true",
                        help="require CUB on T0 in addition to --dgx-cub on")
    parser.add_argument("--dgx-group-scan", choices=("auto", "off", "on"), default="auto",
                        help="use helper defaults or require a host (off) or GPU (on) directory scan")
    parser.add_argument("--dgx-early-slot", action="store_true", help="require a preallocated host slot")
    parser.add_argument("--dgx-early-release", action="store_true",
                        help="release the workspace before joining the last publisher")
    parser.add_argument("--dgx-match-threads", type=match_threads, default=0,
                        help="require auto or a CPU worker count for packed matching (default off)")
    parser.add_argument("--dgx-memory-mib", type=int, default=12288,
                        help="DGX managed memory budget in MiB")
    parser.add_argument("--dgx-max-entries", type=int,
                        help="override automatic CUDA table sizing")
    parser.add_argument("--max-vram-mib", type=int,
                        help="optional xchplot2 VRAM cap in MiB")
    args = parser.parse_args()
    if args.xch_device is None:
        args.xch_device = args.dgx_device
    if args.dgx_device < 0 or args.xch_device < 0:
        parser.error("device ordinals must be nonnegative")
    if args.dgx_cub == "off" and args.dgx_cub_t0:
        parser.error("--dgx-cub-t0 requires CUB")
    if args.plots < 1:
        parser.error("--plots must be positive")
    if args.dgx_memory_mib < 1:
        parser.error("--dgx-memory-mib must be positive")
    if args.dgx_max_entries is not None and args.dgx_max_entries < 1 << 28:
        parser.error("--dgx-max-entries must allow at least 2^28 rows")
    if args.max_vram_mib is not None and args.max_vram_mib < 1:
        parser.error("--max-vram-mib must be positive")
    args.dgx = args.dgx.resolve(strict=True)
    args.xchplot2 = args.xchplot2.resolve(strict=True)
    ram = args.ram.resolve(strict=True)
    mount = subprocess.check_output(["findmnt", "-n", "-o", "FSTYPE", "-T", ram], text=True)
    if mount.strip() != "tmpfs":
        parser.error("--ram must reside on a tmpfs mount")
    cap = f"{args.max_vram_mib} MiB" if args.max_vram_mib is not None else "auto"
    rows = f"{args.dgx_max_entries} rows" if args.dgx_max_entries is not None else "auto"
    print(f"DGX GPU {args.dgx_device}, managed memory budget {args.dgx_memory_mib} MiB, "
          f"table limit {rows}, options {dgx_options(args)}, "
          f"xchplot2 GPU {args.xch_device}, VRAM limit {cap}", flush=True)

    order = ["xchplot2", "dgx"]
    times = {tool: [] for tool in order}
    for tool in order + order[::-1]:
        # A plot is about 1 GB. Keep an extra GiB for temporary data and caches.
        if shutil.disk_usage(ram).free < (args.plots + 2) * (1 << 30):
            parser.error("insufficient free tmpfs space, reduce --plots")
        with tempfile.TemporaryDirectory(dir=ram, prefix="pos2-") as directory:
            times[tool].append(run(args, tool, Path(directory)))
    # Both processes publish a warmup file. Include it in the wall denominator.
    for i, (label, plots) in enumerate([("warm", args.plots), ("wall", args.plots + 1)]):
        dgx = statistics.mean(run[i] for run in times["dgx"])
        ref = statistics.mean(run[i] for run in times["xchplot2"])
        print(f"{label} {plots * 2} measured plots each  DGX {dgx:.6f} s/plot  "
              f"xchplot2 {ref:.6f} s/plot  DGX throughput change {ref / dgx - 1:+.2%}")


if __name__ == "__main__":
    main()
