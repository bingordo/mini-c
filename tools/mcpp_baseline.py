#!/usr/bin/env python3
"""Inventory the MCPP 2.7.2 test-t corpus against independent C99 preprocessors.

This is a differential baseline, not a certification or an expected-failure list.
Keep every case in the report, including excluded and inconclusive cases.
"""
import argparse
import collections
import json
from pathlib import Path
import subprocess

CPP_ONLY = {"n_bool", "n_cnvucn", "n_cplus", "e_operat", "u_cplus"}


def category(path):
    if path.suffix == ".h":
        return "support-header"
    if path.suffix == ".cc" or path.stem in CPP_ONLY:
        return "c++"
    if path.suffix != ".t":
        return "support-file"
    if "_post" in path.stem or path.name[:2] not in ("n_", "i_", "e_"):
        return "quality-or-extension"
    return "negative" if path.name.startswith("e_") else "positive"


def run(command, outdir, name, timeout, data=None):
    try:
        result = subprocess.run(command, input=data, capture_output=True,
                                timeout=timeout, check=False)
        status, stdout, stderr = result.returncode, result.stdout, result.stderr
    except subprocess.TimeoutExpired as error:
        status, stdout, stderr = "timeout", error.stdout or b"", error.stderr or b""
    except OSError as error:
        status, stdout, stderr = "unavailable", b"", str(error).encode()
    (outdir / (name + ".out")).write_bytes(stdout)
    (outdir / (name + ".err")).write_bytes(stderr)
    return status, stdout, stderr


def classify(kind, statuses, tokens, diagnostics):
    gcc, clang, mini = statuses
    if any(not isinstance(s, int) or s < 0 for s in statuses):
        return "execution-failure"
    if kind == "negative":
        # A matching rejection alone cannot establish diagnostic correctness.
        if gcc != 1 or clang != 1:
            return "reference-inconclusive"
        if mini == 0:
            return "missing-diagnostic"
        if mini == 1 and diagnostics[2]:
            return "matching-rejection"
        return "execution-failure"
    if gcc != 0 or clang != 0:
        return "reference-inconclusive"
    if mini != 0:
        return "internal-rejection" if mini == 1 else "execution-failure"
    if any(t is None for t in tokens):
        return "normalization-failure"
    if tokens[0] != tokens[1]:
        return "reference-disagreement"
    return "matching-tokens" if tokens[0] == tokens[2] else "token-mismatch"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--suite", type=Path, required=True)
    parser.add_argument("--probe", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--timeout", type=float, default=10)
    args = parser.parse_args()
    suite, probe = args.suite.resolve(), args.probe.resolve()
    files = sorted(p for p in suite.iterdir() if p.is_file())
    if not any(p.name.startswith("n_") and p.suffix == ".t" for p in files):
        parser.error("MCPP test-t directory has no normal fixtures")
    if not probe.is_file():
        parser.error("missing compiled probe")
    args.output.mkdir(parents=True, exist_ok=True)
    rows = []
    for path in files:
        kind = category(path)
        row = {"case": path.name, "category": kind,
               "scope": {"n_": "normative-c", "i_": "ascii-dependent",
                         "e_": "diagnostic"}.get(path.name[:2], kind)
               if kind in ("positive", "negative") else kind}
        rows.append(row)
        if kind not in ("positive", "negative"):
            row["status"] = "excluded"
            continue
        out = args.output / "cases" / path.name
        out.mkdir(parents=True, exist_ok=True)
        commands = [
            ["gcc", "-E", "-x", "c", "-std=c99", "-pedantic-errors", str(path)],
            ["clang", "-E", "-x", "c", "-std=c99", "-pedantic-errors", str(path)],
            [str(probe), "--preprocess", str(path), "-E"],
        ]
        statuses, tokens, diagnostics = [], [], []
        for name, command in zip(("gcc", "clang", "mini"), commands):
            status, stdout, stderr = run(command, out, name, args.timeout)
            statuses.append(status)
            diagnostics.append(bool(stderr.strip()))
            normalized = None
            if status == 0 and kind == "positive":
                code, result, _ = run([str(probe), "--tokens"], out,
                                      name + ".tokens", args.timeout, stdout)
                if code == 0:
                    normalized = result
            tokens.append(normalized)
        row["exit_status"] = dict(zip(("gcc", "clang", "mini"), statuses))
        row["status"] = classify(kind, statuses, tokens, diagnostics)
        row["artifacts"] = str(out.relative_to(args.output))
    counts = dict(collections.Counter(row["status"] for row in rows))
    report = {"suite": "MCPP 2.7.2 test-t", "counts": counts, "cases": rows}
    (args.output / "report.json").write_text(json.dumps(report, indent=2) + "\n")
    print(json.dumps(counts, sort_keys=True))
    for row in rows:
        if row["status"] not in ("excluded", "matching-tokens", "matching-rejection"):
            print(f'{row["scope"]}: {row["case"]}: {row["status"]} {row["exit_status"]}')
    # A corpus/infrastructure failure is not a successful baseline. Known or
    # unknown semantic mismatches remain visible in the report pending triage.
    if not any(r["status"] in ("matching-tokens", "token-mismatch")
               for r in rows):
        raise SystemExit("No usable positive differential cases")


if __name__ == "__main__":
    main()
