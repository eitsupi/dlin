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
- the Jinja in each implementation uses only its parameters, `return`,
  `api.Column.translate_type`, `dbt.default__<name>`, the `join` and
  `length` filters, and `if`/`else`. Anything else, such as `ref`,
  `builtins`, `set` or `caller`, fails.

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
STRING = re.compile(r"'[^'\\]*'|\"[^\"\\]*\"")
TOKEN = re.compile(r"\s+|[A-Za-z_]\w*(?:\.[A-Za-z_]\w*)*|\d+|[|()\[\],<>=!]")
KEYWORDS = {"return", "api.Column.translate_type", "join", "length", "if", "else", "endif"}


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
    expected = f"{{{{return(adapter.dispatch('{name}','dbt')({','.join(params)}))}}}}"
    actual = re.sub(r"\s+", "", body).replace("{{-", "{{").replace("-}}", "}}")
    if actual != expected:
        return "the wrapper does not only dispatch its parameters positionally"
    return None


def implementation_problem(name, params, body):
    allowed = KEYWORDS | set(params) | {f"dbt.default__{name}"}
    for match in TAG.finditer(body):
        tag = STRING.sub("''", match.group(1) or match.group(2) or "")
        tag = tag.replace("''", "")
        position = 0
        while position < len(tag):
            token = TOKEN.match(tag, position)
            if token is None:
                return f"unexpected {tag[position:position + 20]!r} in {match.group(0)!r}"
            word = token.group(0)
            if word[0].isalpha() or word[0] == "_":
                if word not in allowed:
                    return f"uses {word!r} in {match.group(0)!r}"
            position = token.end()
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
