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
  `caller`, `return(field)` or calling a parameter, fails.

It exits with 1 and lists the failures. Audit each one again, update the
catalog (or drop the entry), and set FUSION_REVISION to the checkout's
revision. The check is a guard for these few macros, not a proof of what an
arbitrary macro does.
"""

import collections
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
# What the Jinja of an implementation may name, besides its parameters.
KEYWORDS = {"if", "else", "endif"}
FILTERS = {"join", "length"}


def tokens(text):
    """The tokens of a tag, as `(kind, value)`, with string literals unquoted;
    None if the tag holds anything else."""
    found = []
    position = 0
    text = text.strip()
    while position < len(text):
        match = TOKEN.match(text, position)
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


def catalog():
    """The bundled packages, and each entry's parameters and audited rows."""
    source = CATALOG.read_text()
    packages_block = re.search(r"BUNDLED_PACKAGES: &\[&str\] = &\[(.*?)\];", source, re.DOTALL)
    packages = set(re.findall(r'"(\w+)"', packages_block.group(1)))
    entries = {}
    pattern = r'BuiltinMacro \{\s*name: "(\w+)",\s*params: &\[(.*?)\],(.*?)\n    \},'
    for name, params, body in re.findall(pattern, source, re.DOTALL):
        params = re.findall(r'"(\w+)"', params)
        audited = set(re.findall(r'\("(\w+)", "(\w+)"\)', body))
        entries[name] = (params, audited)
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
    for name, (params, audited) in sorted(entries.items()):
        candidates = {
            key for key in definitions if key[1] == name or key[1].endswith(f"__{name}")
        }
        for key in sorted(candidates - audited):
            failures.append(f"{name}: not audited: {key}")
        for key in sorted(audited - candidates):
            failures.append(f"{name}: gone: {key}")
        for key in sorted(candidates & audited):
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
