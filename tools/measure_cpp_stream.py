#!/usr/bin/env python3
"""Measure the production internal CPP token stream, not parser or codegen.

Linux only (GNU time). Synthetic sources contain bounded logical lines,
macros, and comment padding; --input measures an existing C translation unit
without copying or publishing it. No workload input is kept after the run.
"""
import argparse
import json
from pathlib import Path
import subprocess
import tempfile

MIB = 1024 * 1024


def generate(path, size):
    prefix = b"#define VALUE 42\nint first = VALUE;\n"
    suffix = b"int item = VALUE;\n"
    # 4 KiB logical chunks; enough macro output to exercise the streaming
    # consumer but not the expanded-token ceiling. Repeated declarations
    # are valid for preprocessing (this benchmark does not parse them).
    chunk = b"/*" + b"x" * (4096 - 5 - len(suffix)) + b"*/\n" + suffix
    assert len(chunk) == 4096
    remaining = size - len(prefix)
    with path.open("wb") as out:
        out.write(prefix)
        count, tail = divmod(remaining, len(chunk))
        for _ in range(count):
            out.write(chunk)
        if tail:
            out.write(b" " * (tail - 1) + b"\n")
    return 5 + 5 * count


def measure(probe, path, rss_file, flags, timeout):
    command = ["/usr/bin/time", "-f", "%M", "-o", str(rss_file), str(probe),
               "--stream-count", str(path), "-E", *flags]
    result = subprocess.run(command, capture_output=True, text=True, timeout=timeout)
    record = {"source_bytes": path.stat().st_size, "exit_status": result.returncode}
    if result.returncode:
        record["diagnostic"] = result.stderr.strip()
    else:
        record.update(json.loads(result.stdout))
        record["peak_rss_kib"] = int(rss_file.read_text().strip())
    return record


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--probe", type=Path, required=True)
    parser.add_argument("--sizes-mib", type=int, nargs="+", default=[1, 16, 64, 100])
    parser.add_argument("--input", type=Path, action="append", default=[])
    parser.add_argument("--flag", action="append", default=[])
    parser.add_argument("--timeout", type=float, default=120)
    args = parser.parse_args()
    if any(size < 1 or size > 100 for size in args.sizes_mib):
        parser.error("synthetic sizes must be 1..100 MiB")
    probe = args.probe.resolve()
    failed = False
    with tempfile.TemporaryDirectory(prefix="mini-c-cpp-bench-") as tmp:
        directory = Path(tmp)
        rss = directory / "rss"
        for path in args.input:
            row = measure(probe, path.resolve(), rss, args.flag, args.timeout)
            row["workload"] = "input"
            print(json.dumps(row), flush=True)
            failed |= row["exit_status"] != 0
        if not args.input:
            for size in args.sizes_mib:
                path = directory / "generated.c"
                expected = generate(path, size * MIB)
                row = measure(probe, path, rss, ["-nostdinc", *args.flag], args.timeout)
                row["workload"] = "synthetic-comment-padded-macros"
                row["expected_tokens"] = expected
                print(json.dumps(row), flush=True)
                failed |= row["exit_status"] != 0 or row.get("tokens") != expected
                path.unlink()
    if failed:
        raise SystemExit("CPP stream measurement failed")


if __name__ == "__main__":
    main()
