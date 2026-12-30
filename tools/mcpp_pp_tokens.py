"""Compare already-preprocessed C99 text at phase 4, not phase 7.

Independent of the candidate lexer. Preserve spelling except equivalent
identifier UCN encodings and the six alternative punctuator spellings.
Do not repeat trigraph conversion, line splicing or macro expansion.
"""
import re

_UCN = r"(?:\\u[0-9a-fA-F]{4}|\\U[0-9a-fA-F]{8})"
# Non-ASCII identifier characters are accepted here as an implementation
# character-set extension; the preprocessors decide their validity.
_NONDIGIT = rf"(?:[a-zA-Z_]|[^\x00-\x7f]|{_UCN})"
_IDENT = rf"{_NONDIGIT}(?:{_NONDIGIT}|[0-9])*"
_NUMBER = rf"(?:[0-9]|\.[0-9])(?:[eEpP][+-]|[0-9.]|{_NONDIGIT})*"
_LITERAL = r"""L?(?:"(?:[^"\\\r\n]|\\[^\r\n])*"|'(?:[^'\\\r\n]|\\[^\r\n])*')"""
_PUNCT = (
    "%:%:", ">>=", "<<=", "...", "->", "++", "--", "<<", ">>",
    "<=", ">=", "==", "!=", "&&", "||", "*=", "/=", "%=", "+=", "-=",
    "&=", "^=", "|=", "##", "<:", ":>", "<%", "%>", "%:",
)
_ALTERNATE = {"<:": "[", ":>": "]", "<%": "{", "%>": "}", "%:": "#", "%:%:": "##"}
_TOKEN = re.compile(
    rf"(?P<literal>{_LITERAL})|(?P<number>{_NUMBER})|(?P<ident>{_IDENT})|"
    + "(?P<punct>" + "|".join(map(re.escape, _PUNCT)) + ")|(?P<other>[^ \t\v\f\r\n])"
)
_MARKER = re.compile(r'^[ \t]*#[ \t]+[0-9]+[ \t]+"(?:[^"\\\r\n]|\\.)*"(?:[ \t]+[1-4])*[ \t]*\r?$', re.M)
_UCN_RE = re.compile(_UCN)
_SPACE = re.compile(r"[ \t\v\f\r\n]+")


def normalize(data, ignored_pragmas=()):
    """Return PP-token spellings; reject partial quoted literals.

    Whitespace separates tokens but is not emitted. A standalone backslash,
    dollar sign, etc. is a preprocessing token even when invalid in C syntax.
    A literal is kept intact (including escape spelling); identifiers written
    with equivalent UCN lengths/cases or UTF-8 compare equal.
    """
    source = _MARKER.sub("", data.decode("utf-8", errors="surrogateescape"))
    # Ignore only the explicitly adjudicated, implementation-defined pragmas.
    if ignored_pragmas:
        names = "|".join(map(re.escape, ignored_pragmas))
        source = re.sub(r"^[ \t]*#[ \t]*pragma[ \t]+(?:" + names
                        + r")(?=[ \t\r\n]|$)[^\r\n]*", "", source, flags=re.M)
    tokens = []
    pos = 0
    while pos < len(source):
        space = _SPACE.match(source, pos)
        if space:
            pos = space.end()
            continue
        match = _TOKEN.match(source, pos)
        token = match[0]
        if match.lastgroup == "other" and token in ("'", '"'):
            raise ValueError(f"unterminated quoted preprocessing token at {pos}")
        if match.lastgroup in ("ident", "number"):
            token = _UCN_RE.sub(lambda m: chr(int(m[0][2:], 16)), token)
        elif match.lastgroup == "punct":
            token = _ALTERNATE.get(token, token)
        tokens.append(token)
        pos = match.end()
    return tokens
