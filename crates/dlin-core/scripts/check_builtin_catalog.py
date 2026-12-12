"""Check the builtin macro catalog against a dbt Fusion checkout.

Usage: python3 check_builtin_catalog.py <dbt-core checkout>

The checkout is https://github.com/dbt-labs/dbt-core. The script reads the
catalog in src/parser/jinja/interp/builtin_macros.rs and guards the
assumptions of its audit, when moving to another revision:

- the bundled packages, by the name in each dbt_project.yml, are the ones
  the catalog lists;
- for each entry, the definitions it can select, the wrapper and every
  `<prefix>__<name>` macro, are the audited ones, each defined once;
- each of them takes the entry's parameters, all required;
- the wrapper is exactly `{{ return(adapter.dispatch('<name>', 'dbt')(<params>)) }}`;
- the Jinja in each implementation only renders its parameters: it calls
  nothing but `api.Column.translate_type` and `dbt.default__<name>`
  (possibly through `return`), and uses only the `join` and `length` filters
  and `if`/`else`. Anything else, such as `ref`, `builtins`, `set`,
  `caller`, `return(field)` or calling a parameter, fails;
- an implementation reviewed by hand instead (`reviewed` in the catalog) has
  the body it was reviewed with, by its SHA-256 digest, and the calls it
  declares: `dbt.<name>` of an audited or internal definition of the entry,
  and unqualified names that no bundled package defines. Its Jinja may also
  set local variables, compute with them, and return one of them, but may not
  use any other name, method, filter or call;
- each internal definition (`internal`), called directly by `dbt.<name>`, is
  defined once, takes the entry's parameters and only renders them.

It exits with 1 and lists the failures. Audit each one again, update the
catalog (or drop the entry), and set FUSION_REVISION to the checkout's
revision. The check is a guard for these few macros, not a proof of what an
arbitrary macro does.
"""

import collections
import hashlib
import pathlib
import re
import subprocess
import sys

ASSETS = "crates/dbt-loader/src/dbt_macro_assets"
CATALOG = pathlib.Path(__file__).parent.parent / "src/parser/jinja/interp/builtin_macros.rs"

MACRO = re.compile(
    r"\{%[-+]?\s*macro\s+(\w+)\s*\((.*?)\)\s*[-+]?%\}(.*?)\{%[-+]?\s*endmacro\s*[-+]?%\}",
    re.DOTALL,
)
# Comments and raw blocks define nothing.
IGNORED = re.compile(
    r"\{#.*?#\}|\{%[-+]?\s*raw\s*[-+]?%\}.*?\{%[-+]?\s*endraw\s*[-+]?%\}",
    re.DOTALL,
)
TAG = re.compile(r"\{\{[-+]?(.*?)[-+]?\}\}|\{%[-+]?(.*?)[-+]?%\}", re.DOTALL)
TOKEN = re.compile(
    r"\s*(?:(?P<string>'[^'\\]*'|\"[^\"\\]*\")"
    r"|(?P<name>[A-Za-z_]\w*(?:\.[A-Za-z_]\w*)*)"
    r"|(?P<number>\d+)"
    r"|(?P<punct>[|()\[\],<>=!]))"
)
# A reviewed implementation may also compute with its values.
REVIEWED_TOKEN = re.compile(
    r"\s*(?:(?P<string>'[^'\\]*'|\"[^\"\\]*\")"
    r"|(?P<name>[A-Za-z_]\w*(?:\.[A-Za-z_]\w*)*)"
    r"|(?P<number>\d+)"
    r"|(?P<punct>[|()\[\],<>=!+\-*/%~]))"
)
# What the Jinja of an implementation may name, besides its parameters.
KEYWORDS = {"if", "else", "endif"}
FILTERS = {"join", "length"}
REVIEWED_KEYWORDS = KEYWORDS | {
    "elif", "set", "endset", "not", "and", "or", "true", "false", "none",
}
# How each kind of declared call is written.
CALL_KINDS = {"Dbt": "dbt", "Undefined": "unqualified"}


def tokens(text, pattern=TOKEN):
    """The tokens of a tag, as `(kind, value)`, with string literals unquoted;
    None if the tag holds anything else."""
    found = []
    position = 0
    text = text.strip()
    while position < len(text):
        match = pattern.match(text, position)
        if match is None or match.end() == position:
            return None
        kind = match.lastgroup
        value = match.group(kind)
        found.append((kind, value[1:-1] if kind == "string" else value))
        position = match.end()
    return found


def package_name(project_file):
    for line in project_file.read_text().splitlines():
        if line.startswith("name:"):
            return line.split(":", 1)[1].strip().strip("'\"")
    raise SystemExit(f"no name in {project_file}")


def bundled(checkout):
    """The bundled packages, and `(package, name) -> [(params, body)]`."""
    packages = set()
    definitions = collections.defaultdict(list)
    for package_dir in sorted((checkout / ASSETS).iterdir()):
        project_file = package_dir / "dbt_project.yml"
        if not project_file.is_file():
            continue
        package = package_name(project_file)
        packages.add(package)
        for path in sorted(package_dir.rglob("*.sql")):
            if "target" in path.relative_to(package_dir).parts:
                continue
            source = IGNORED.sub("", path.read_text())
            for match in MACRO.finditer(source):
                name, params, body = match.groups()
                params = [param.strip() for param in params.split(",") if param.strip()]
                definitions[(package, name)].append((params, body))
    return packages, definitions


Entry = collections.namedtuple("Entry", "params audited internal reviewed")


def catalog():
    """The bundled packages, and each entry by name."""
    source = CATALOG.read_text()
    packages_block = re.search(r"BUNDLED_PACKAGES: &\[&str\] = &\[(.*?)\];", source, re.DOTALL)
    packages = set(re.findall(r'"(\w+)"', packages_block.group(1)))
    entries = {}
    pattern = (
        r'BuiltinMacro \{\s*name: "(\w+)",\s*params: &\[(.*?)\],'
        r"\s*audited: &\[(.*?)\],\s*internal: &\[(.*?)\],\s*reviewed: &\[(.*?)\],\n    \},"
    )
    for name, params, audited, internal, reviewed in re.findall(pattern, source, re.DOTALL):
        rows = {}
        for package, definition, digest, calls in re.findall(
            r'Reviewed \{\s*definition: \("(\w+)", "(\w+)"\),\s*digest: "(\w+)",'
            r"\s*calls: &\[(.*?)\],\s*\}",
            reviewed,
            re.DOTALL,
        ):
            rows[(package, definition)] = (
                digest,
                set(re.findall(r'BundledCall::(\w+)\("(\w+)"\)', calls)),
            )
        entries[name] = Entry(
            re.findall(r'"(\w+)"', params),
            set(re.findall(r'\("(\w+)", "(\w+)"\)', audited)),
            set(re.findall(r'\("(\w+)", "(\w+)"\)', internal)),
            rows,
        )
    return packages, entries


def wrapper_problem(name, params, body):
    tags = list(TAG.finditer(body))
    expected = (
        [("name", "return"), ("punct", "("), ("name", "adapter.dispatch"), ("punct", "(")]
        + [("string", name), ("punct", ","), ("string", "dbt"), ("punct", ")"), ("punct", "(")]
        + [token for index, param in enumerate(params) for token in
           ([("punct", ",")] if index else []) + [("name", param)]]
        + [("punct", ")"), ("punct", ")")]
    )
    if (
        len(tags) != 1
        or body.strip() != tags[0].group(0)
        or tags[0].group(1) is None
        or tokens(tags[0].group(1)) != expected
    ):
        return "the wrapper does not only dispatch its parameters positionally"
    return None


def implementation_problem(name, params, body):
    """Whether the Jinja of an implementation does more than render its
    parameters: it may call only `api.Column.translate_type`, the
    `dbt.default__<name>` implementation and `return` of one of them, and use
    the `join` and `length` filters and `if`/`else`."""
    calls = {"api.Column.translate_type", f"dbt.default__{name}"}
    for match in TAG.finditer(body):
        tag = match.group(1) if match.group(1) is not None else match.group(2)
        found = tokens(tag)
        if found is None:
            return f"unexpected syntax in {match.group(0)!r}"
        for index, (kind, value) in enumerate(found):
            before = found[index - 1] if index else None
            after = found[index + 1] if index + 1 < len(found) else None
            called = after == ("punct", "(")
            if kind == "punct" and value == "(" and before is not None:
                if before[0] in ("string", "number") or before[1] in (")", "]"):
                    return f"calls a value in {match.group(0)!r}"
            if kind != "name":
                continue
            if value == "return":
                following = found[index + 2] if index + 2 < len(found) else None
                if not called or following is None or following[1] not in calls:
                    return f"returns something else in {match.group(0)!r}"
            elif value in calls:
                if not called:
                    return f"uses {value!r} without calling it in {match.group(0)!r}"
            elif value in FILTERS:
                if before != ("punct", "|"):
                    return f"uses {value!r} other than as a filter in {match.group(0)!r}"
            elif value in params or value in KEYWORDS:
                if called:
                    return f"calls {value!r} in {match.group(0)!r}"
            else:
                return f"uses {value!r} in {match.group(0)!r}"
    return None


def reviewed_calls(params, body):
    """The calls in the Jinja of a reviewed implementation, as
    `{("dbt" | "unqualified", name)}`, or a problem."""
    tags = []
    for match in TAG.finditer(body):
        tag = match.group(1) if match.group(1) is not None else match.group(2)
        found = tokens(tag, REVIEWED_TOKEN)
        if found is None:
            return f"unexpected syntax in {match.group(0)!r}"
        tags.append((match.group(0), found))
    local = {
        found[1][1]
        for _, found in tags
        if len(found) > 1 and found[0] == ("name", "set") and found[1][0] == "name"
    }
    calls = set()
    for text, found in tags:
        for index, (kind, value) in enumerate(found):
            before = found[index - 1] if index else None
            after = found[index + 1] if index + 1 < len(found) else None
            called = after == ("punct", "(")
            if kind == "punct" and value == "(" and before is not None:
                if before[0] in ("string", "number") or before[1] in (")", "]"):
                    return f"calls a value in {text!r}"
            if kind != "name":
                continue
            if before == ("punct", "|"):
                return f"uses the filter {value!r} in {text!r}"
            if value == "return":
                returned = found[index + 2] if index + 2 < len(found) else None
                closing = found[index + 3] if index + 3 < len(found) else None
                direct = returned is not None and returned[1].startswith("dbt.")
                if not called or not (
                    direct or (returned and returned[1] in local and closing == ("punct", ")"))
                ):
                    return f"returns something else in {text!r}"
            elif value.startswith("dbt.") and value.count(".") == 1 and called:
                calls.add(("dbt", value[4:]))
            elif "." in value:
                return f"uses {value!r} in {text!r}"
            elif value in params or value in local or value in REVIEWED_KEYWORDS:
                if called:
                    return f"calls {value!r} in {text!r}"
            elif called:
                calls.add(("unqualified", value))
            else:
                return f"uses {value!r} in {text!r}"
    return calls


def reviewed_problem(entry, key, body, definitions):
    digest, declared = entry.reviewed[key]
    if hashlib.sha256(body.encode()).hexdigest() != digest:
        return "the body is not the one reviewed"
    calls = reviewed_calls(entry.params, body)
    if isinstance(calls, str):
        return calls
    expected = {(CALL_KINDS.get(kind, kind), name) for kind, name in declared}
    if calls != expected:
        return f"calls {sorted(calls)}, not the declared {sorted(expected)}"
    for kind, name in sorted(declared):
        if kind == "Dbt" and ("dbt", name) not in entry.audited | entry.internal:
            return f"calls dbt.{name}, which the entry does not audit"
        if kind == "Undefined" and any(defined == name for _, defined in definitions):
            return f"{name!r} is defined by a bundled package"
    return None


def main(path):
    checkout = pathlib.Path(path)
    revision = subprocess.run(
        ["git", "-C", str(checkout), "rev-parse", "HEAD"],
        capture_output=True,
        text=True,
    ).stdout.strip()
    print(f"dbt-labs/dbt-core {revision or '(not a git checkout)'}")
    packages, definitions = bundled(checkout)
    expected_packages, entries = catalog()
    failures = []
    for package in sorted(packages - expected_packages):
        failures.append(f"new bundled package: {package}")
    for package in sorted(expected_packages - packages):
        failures.append(f"bundled package gone: {package}")
    for name, entry in sorted(entries.items()):
        params = entry.params
        candidates = {
            key for key in definitions if key[1] == name or key[1].endswith(f"__{name}")
        }
        for key in sorted(candidates - entry.audited):
            failures.append(f"{name}: not audited: {key}")
        for key in sorted(entry.audited - candidates):
            failures.append(f"{name}: gone: {key}")
        for key in sorted(set(entry.reviewed) - entry.audited):
            failures.append(f"{name}: reviewed but not audited: {key}")
        for key in sorted(entry.internal):
            if key[0] != "dbt" or key in candidates:
                failures.append(f"{name}: not an internal definition of dbt: {key}")
            elif key not in definitions:
                failures.append(f"{name}: gone: {key}")
        for key in sorted((candidates & entry.audited) | (entry.internal & set(definitions))):
            found = definitions[key]
            if len(found) > 1:
                failures.append(f"{name}: defined {len(found)} times: {key}")
                continue
            own_params, body = found[0]
            if own_params != params:
                failures.append(f"{name}: {key} takes {own_params}, not {params}")
                continue
            if key[1] == name:
                problem = wrapper_problem(name, params, body)
            elif key in entry.reviewed:
                problem = reviewed_problem(entry, key, body, definitions)
            else:
                problem = implementation_problem(name, params, body)
            if problem:
                failures.append(f"{name}: {key}: {problem}")
    for failure in failures:
        print(failure)
    print("audit again" if failures else "the catalog matches")
    sys.exit(1 if failures else 0)


if __name__ == "__main__":
    main(sys.argv[1])
