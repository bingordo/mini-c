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
IDENTITY = {"__GNUC__", "__GNUC_MINOR__", "__GNUC_PATCHLEVEL__", "__VERSION__",
            "__GXX_ABI_VERSION"}
OPTIONAL_FLOAT = re.compile(r"^__(?:BFLT16|FLT16|FLT32|FLT64|FLT128|DEC32|DEC64|DEC128)(?:X)?_")
ATOMIC_FEATURE = re.compile(r"^__(?:GCC_ATOMIC_|GCC_HAVE_SYNC_|ATOMIC_HLE_)")
FP_CAPABILITY = re.compile(r"^__(?:(?:FLT|DBL|LDBL)_(?:HAS_|IS_IEC_)|STDC_IEC_|GCC_IEC_)")
INTEGER_CONSTRUCTOR = re.compile(r"^__U?INT(?:8|16|32|64|MAX)_C$")
MODE = {"__CET__", "__FINITE_MATH_ONLY__", "__FLT_EVAL_METHOD__",
        "__FLT_EVAL_METHOD_TS_18661_3__", "__NO_INLINE__", "__PIC__", "__PIE__",
        "__pic__", "__pie__", "__SSP_STRONG__", "__code_model_small__", "__STRICT_ANSI__"}
ISA = {"__FXSR__", "__MMX_WITH_SSE__", "__MMX__", "__SEG_FS", "__SEG_GS",
       "__SSE2_MATH__", "__SSE2__", "__SSE_MATH__", "__SSE__", "__k8", "__k8__"}
ENCODING = {"__GNUC_EXECUTION_CHARSET_NAME", "__GNUC_WIDE_EXECUTION_CHARSET_NAME",
            "__STDC_ISO_10646__"}
CAPABILITY = {"__GCC_ASM_FLAG_OUTPUTS__", "__GCC_HAVE_DWARF2_CFI_ASM",
              "__GNUC_STDC_INLINE__", "__HAVE_SPECULATION_SAFE_VALUE",
              "__PRAGMA_REDEFINE_EXTNAME", "__SIZEOF_INT128__"}
ABI = {"__BIGGEST_ALIGNMENT__", "__ELF__", "__GCC_CONSTRUCTIVE_SIZE",
       "__GCC_DESTRUCTIVE_SIZE", "__REGISTER_PREFIX__", "__USER_LABEL_PREFIX__",
       "__amd64", "__x86_64", "__linux", "__unix", "__unix__", "__gnu_linux__"}


def category(name):
    """Group gaps by the evidence needed; category does not imply support."""
    if name in DYNAMIC:
        return "context-dependent"
    if name in IDENTITY:
        return "compiler-identity"
    if name == "_STDC_PREDEF_H":
        return "implicit-system-header"
    if OPTIONAL_FLOAT.match(name) or name in {
        "__DECIMAL_BID_FORMAT__", "__DEC_EVAL_METHOD__",
        "__SIZEOF_FLOAT80__", "__SIZEOF_FLOAT128__"
    }:
        return "optional-floating-type"
    if ATOMIC_FEATURE.match(name):
        return "atomic-capability"
    if FP_CAPABILITY.match(name):
        return "floating-capability"
    if name in MODE:
        return "compiler-mode"
    if name in ISA:
        return "target-isa"
    if name in ENCODING:
        return "character-encoding"
    if name in CAPABILITY:
        return "compiler-capability"
    if name in ABI or INTEGER_CONSTRUCTOR.match(name) or name.startswith("__SIG_ATOMIC_"):
        return "target-abi"
    return "needs-review"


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
        rows.append({"name": name, "status": status, "category": category(name),
                     "gcc": gcc, "mini_c": mini})
    return {"gcc_count": len(reference), "mini_c_count": len(internal),
            "matched": matched, "differences": rows,
            "categories": {kind: sum(row["category"] == kind for row in rows)
                           for kind in sorted({row["category"] for row in rows})},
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
