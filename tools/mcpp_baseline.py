#!/usr/bin/env python3
"""Inventory the MCPP 2.7.2 test-t corpus against independent C99 preprocessors.

This is a differential baseline with an explicit regression manifest, not a certification.
Keep every case in the report, including excluded and inconclusive cases.
"""
import argparse
import collections
import json
import re
from pathlib import Path
import subprocess

from mcpp_pp_tokens import normalize

# Some MCPP "normal" tests intentionally execute #error.
ERROR_DIRECTIVE_CASES = {"n_3_4.t", "n_8.t", "n_8_2.t"}
# C99 6.10.6: unrecognized pragmas are ignored. GCC/Clang preserve these
# implementation-defined directives in -E output; Mini-C drops them.
IMPLEMENTATION_PRAGMAS = {
    "n_9.t": ("who",),
    "n_pragma.t": ("vfunction", "ivdep", "duplicate"),
    "n_std.t": ("who",),
    "n_std99.t": ("vfunction", "ivdep", "duplicate"),
}

# This fixture exercises implementation-defined narrow-character UTF-8
# conversions; GCC is the implementation profile, not a second ISO oracle.
GCC_UTF8_CASES = {"n_ucn1.t"}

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
    return "negative" if path.name.startswith("e_") or path.name in ERROR_DIRECTIVE_CASES else "positive"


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


def classify(kind, statuses, tokens, diagnostics, gcc_utf8_profile=False):
    gcc, clang, mini = statuses
    if any(not isinstance(s, int) or s < 0 for s in statuses):
        return "execution-failure"
    if gcc_utf8_profile:
        if kind != "positive" or any(s not in (0, 1) for s in statuses):
            return "execution-failure"
        if gcc != 0:
            return "reference-inconclusive"
        if mini != 0:
            return "internal-rejection"
        if tokens[0] is None or tokens[2] is None or (clang == 0 and tokens[1] is None):
            return "normalization-failure"
        return "matching-gcc-utf8-profile" if tokens[0] == tokens[2] else "token-mismatch"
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


def diagnostic_present(stderr, message):
    # Do not count source snippets or warnings as errors.
    return any(message.encode() in match[1] for match in
               re.finditer(rb"(?m)^.*?: error(?:\[E[0-9]+\])?: ([^\r\n]*)", stderr))


def gate_failures(rows, expected):
    """An established result cannot regress or silently cease being comparable."""
    by_name = {row["case"]: row for row in rows}
    failures = []
    for name, expectation in sorted(expected.items()):
        row = by_name.get(name, {})
        if row.get("status") != expectation["status"]:
            failures.append(f"{name}: expected {expectation['status']}, got {row.get('status', 'missing')}")
        elif expectation.get("diagnostic") not in (None, ""):
            if not row.get("expected_diagnostic_present", False):
                failures.append(f"{name}: missing expected diagnostic {expectation['diagnostic']!r}")
    for row in rows:
        if row["status"] in ("execution-failure", "normalization-failure"):
            failures.append(f"{row['case']}: {row['status']}")
    return failures


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--suite", type=Path, required=True)
    parser.add_argument("--probe", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--timeout", type=float, default=10)
    parser.add_argument("--expect", type=Path, help="Gate established named results and diagnostics")
    args = parser.parse_args()
    expected = json.loads(args.expect.read_text()) if args.expect else {}
    if args.expect and not expected:
        parser.error("empty regression manifest")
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
        gcc_utf8_profile = path.name in GCC_UTF8_CASES
        if gcc_utf8_profile:
            row["scope"] = "gcc-utf8-implementation"
        rows.append(row)
        if path.name == "e_14_10.t":
            # Entire test is guarded by __STDC_VERSION__ < 199901L.
            row["status"] = "not-applicable-c99"
            continue
        if kind not in ("positive", "negative"):
            row["status"] = "excluded"
            continue
        out = args.output / "cases" / path.name
        out.mkdir(parents=True, exist_ok=True)
        commands = [
            ["gcc", "-E", "-x", "c", "-std=c99", "-pedantic-errors", str(path)],
            ["clang", "-E", "-x", "c", "-std=c99", "-pedantic-errors",
             "-Wno-keyword-macro", str(path)],
            [str(probe), "--preprocess", str(path), "-E"],
        ]
        if path.name == "e_intmax.t":
            # Clang diagnoses signed constant-expression overflow as a
            # warning even with -pedantic-errors; require a rejection for
            # this intentionally invalid test just as GCC does.
            commands[1].insert(-1, "-Werror")
        statuses, tokens, diagnostics = [], [], []
        ignored = IMPLEMENTATION_PRAGMAS.get(path.name, ())
        if ignored:
            row["ignored_implementation_pragmas"] = list(ignored)
        for name, command in zip(("gcc", "clang", "mini"), commands):
            status, stdout, stderr = run(command, out, name, args.timeout)
            statuses.append(status)
            diagnostics.append(bool(stderr.strip()))
            normalized = None
            if status == 0 and kind == "positive":
                try:
                    normalized = normalize(stdout, ignored)
                except ValueError as error:
                    (out / (name + ".tokens.err")).write_text(str(error) + "\n")
                else:
                    (out / (name + ".tokens.out")).write_text(
                        json.dumps(normalized, ensure_ascii=True) + "\n")
            if name == "mini" and expected.get(path.name, {}).get("diagnostic"):
                row["expected_diagnostic_present"] = (
                    diagnostic_present(stderr, expected[path.name]["diagnostic"]))
            tokens.append(normalized)
        row["exit_status"] = dict(zip(("gcc", "clang", "mini"), statuses))
        row["status"] = classify(kind, statuses, tokens, diagnostics, gcc_utf8_profile)
        row["artifacts"] = str(out.relative_to(args.output))
    counts = dict(collections.Counter(row["status"] for row in rows))
    failures = gate_failures(rows, expected) if args.expect else []
    report = {"suite": "MCPP 2.7.2 test-t", "counts": counts, "cases": rows,
              "gate_failures": failures}
    (args.output / "report.json").write_text(json.dumps(report, indent=2) + "\n")
    print(json.dumps(counts, sort_keys=True))
    for row in rows:
        if row["status"] not in ("excluded", "not-applicable-c99", "matching-tokens", "matching-rejection", "matching-gcc-utf8-profile"):
            print(f'{row["scope"]}: {row["case"]}: {row["status"]} {row["exit_status"]}')
    if failures:
        raise SystemExit("MCPP regression gate failed:\n" + "\n".join(failures))
    # A corpus/infrastructure failure is not a successful baseline. Known or
    # unknown semantic mismatches remain visible in the report pending triage.
    if not any(r["status"] in ("matching-tokens", "token-mismatch")
               for r in rows):
        raise SystemExit("No usable positive differential cases")


if __name__ == "__main__":
    main()
