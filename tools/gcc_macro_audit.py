"""Compare actual Mini-C and GCC initial macro inventories; report every gap."""
import argparse
import json
import os
from pathlib import Path
import re
import subprocess

# Token boundaries matter: + + must not compare equal to ++. Preserve strings,
# pp-numbers, identifiers and longest punctuators; ignore inter-token spaces.
TOKEN = re.compile(
    r"""(?:u8|[uUL])?(?:"(?:\\.|[^"\\])*"|'(?:\\.|[^'\\])*')"""
    r"|(?:[0-9]|\.[0-9])(?:[eEpP][+-]|[A-Za-z0-9_.])*"
    r"|[A-Za-z_][A-Za-z_0-9]*"
    r"|%:%:|>>=|<<=|\.\.\.|##|->|\+\+|--|<<|>>|<=|>=|==|!="
    r"|&&|\|\||[+\-*/%&|^]=|<:|:>|<%|%>|%:|[^\s]"
)
DEFINE = re.compile(r"#define\s+([A-Za-z_]\w*)(\([^)]*\))?(?:[ \t]+(.*))?$")
DYNAMIC = {"__FILE__", "__LINE__", "__COUNTER__", "__DATE__", "__TIME__",
           "__TIMESTAMP__", "__BASE_FILE__", "__INCLUDE_LEVEL__"}
IDENTITY = {"__GNUC__", "__GNUC_MINOR__", "__GNUC_PATCHLEVEL__", "__VERSION__"}


def parse_dump(text):
    result = {}
    for line in text.splitlines():
        if not line.strip():
            continue
        match = DEFINE.fullmatch(line)
        if not match:
            raise ValueError(f"unrecognized macro dump line: {line!r}")
        name, params, body = match.groups()
        if name in result:
            raise ValueError(f"duplicate macro: {name}")
        result[name] = {"parameters": params, "body": body or ""}
    return result


def normalized(definition):
    if definition is None:
        return None
    params = definition["parameters"]
    return (None if params is None else TOKEN.findall(params),
            TOKEN.findall(definition["body"]))


def compare(reference, internal):
    rows = []
    matched = 0
    for name in sorted(reference.keys() | internal.keys()):
        gcc, mini = reference.get(name), internal.get(name)
        if normalized(gcc) == normalized(mini):
            matched += 1
            continue
        status = "missing" if mini is None else "extra" if gcc is None else "different"
        category = ("context-dependent" if name in DYNAMIC else
                    "compiler-identity" if name in IDENTITY else "needs-review")
        rows.append({"name": name, "status": status, "category": category,
                     "gcc": gcc, "mini_c": mini})
    return {"gcc_count": len(reference), "mini_c_count": len(internal),
            "matched": matched, "differences": rows,
            "counts": {kind: sum(row["status"] == kind for row in rows)
                       for kind in ("missing", "extra", "different")}}


def invoke(command):
    return subprocess.run(command, check=True, capture_output=True,
                          text=True, timeout=60).stdout


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--mini", default="target/debug/mini-c")
    parser.add_argument("--gcc", default="gcc")
    parser.add_argument("--target", default="x86_64")
    parser.add_argument("--gcc-arg", action="append", default=[])
    parser.add_argument("--mini-arg", action="append", default=[])
    parser.add_argument("--report", type=Path, required=True)
    args = parser.parse_args()
    gcc = [args.gcc, *args.gcc_arg, "-dM", "-E", "-x", "c", os.devnull]
    mini = [args.mini, "dump-predefined", f"--cpp-target={args.target}",
            "-nostdinc", *args.mini_arg]
    report = compare(parse_dump(invoke(gcc)), parse_dump(invoke(mini)))
    report.update({"gcc_command": gcc, "mini_command": mini,
                   "gcc_version": invoke([args.gcc, "--version"]).splitlines()[0],
                   "gcc_machine": invoke([args.gcc, "-dumpmachine"]).strip()})
    args.report.parent.mkdir(parents=True, exist_ok=True)
    args.report.write_text(json.dumps(report, indent=2) + "\n")
    print(json.dumps({key: value for key, value in report.items()
                      if key != "differences"}, indent=2))


if __name__ == "__main__":
    main()
