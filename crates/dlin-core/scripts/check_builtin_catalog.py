"""Check the builtin macro catalog against a dbt Fusion checkout.

Usage: python3 check_builtin_catalog.py <dbt-core checkout>

The checkout is https://github.com/dbt-labs/dbt-core. The script reads the
catalog in src/parser/jinja/interp/builtin_macros.rs and compares it with the
macros the checkout bundles:

- the bundled packages, by the name in each dbt_project.yml;
- for each catalog entry, every definition it can select: the wrapper and
  every `<prefix>__<name>` macro, with the digest of its block as written.

It exits with 1 and lists the differences when a definition is new, changed
or gone. Audit each one, record it in the catalog (or drop the entry), and
set FUSION_REVISION to the checkout's revision. Macros the audited
definitions call, such as dbt.default__hash, are listed in the catalog but
not found by this script: check them by reading the definitions.
"""

import hashlib
import pathlib
import re
import subprocess
import sys

ASSETS = "crates/dbt-loader/src/dbt_macro_assets"
CATALOG = pathlib.Path(__file__).parent.parent / "src/parser/jinja/interp/builtin_macros.rs"

MACRO = re.compile(
    r"\{%[-+]?\s*macro\s+(\w+)\s*\(.*?\{%[-+]?\s*endmacro\s*[-+]?%\}",
    re.DOTALL,
)
# Comments and raw blocks define nothing.
IGNORED = re.compile(
    r"\{#.*?#\}|\{%[-+]?\s*raw\s*[-+]?%\}.*?\{%[-+]?\s*endraw\s*[-+]?%\}",
    re.DOTALL,
)


def package_name(project_file):
    for line in project_file.read_text().splitlines():
        if line.startswith("name:"):
            return line.split(":", 1)[1].strip().strip("'\"")
    raise SystemExit(f"no name in {project_file}")


def bundled(checkout):
    """The bundled packages and every macro definition of each."""
    packages = set()
    definitions = []
    for package_dir in sorted((checkout / ASSETS).iterdir()):
        project_file = package_dir / "dbt_project.yml"
        if not project_file.is_file():
            continue
        package = package_name(project_file)
        packages.add(package)
        for path in sorted(package_dir.rglob("*.sql")):
            if "target" in path.relative_to(package_dir).parts:
                continue
            source = path.read_text()
            # Blank them out, keeping offsets, to hash definitions as written.
            masked = IGNORED.sub(lambda m: " " * len(m.group(0)), source)
            for match in MACRO.finditer(masked):
                block = source[match.start() : match.end()]
                digest = hashlib.sha256(block.encode()).hexdigest()[:16]
                definitions.append((package, match.group(1), digest))
    return packages, definitions


def catalog():
    """The bundled packages, and the audited definitions of each entry."""
    source = CATALOG.read_text()
    packages_block = re.search(r"BUNDLED_PACKAGES: &\[&str\] = &\[(.*?)\];", source, re.DOTALL)
    packages = set(re.findall(r'"(\w+)"', packages_block.group(1)))
    entries = {}
    for name, body in re.findall(r'BuiltinMacro \{\s*name: "(\w+)",(.*?)\n    \},', source, re.DOTALL):
        entries[name] = set(re.findall(r'\("(\w+)", "(\w+)", "([0-9a-f]{16})"\)', body))
    return packages, entries


def main(path):
    checkout = pathlib.Path(path)
    revision = subprocess.run(
        ["git", "-C", str(checkout), "rev-parse", "HEAD"],
        check=True,
        capture_output=True,
        text=True,
    ).stdout.strip()
    print(f"dbt-labs/dbt-core {revision}")
    packages, definitions = bundled(checkout)
    expected_packages, entries = catalog()
    failed = False
    for package in sorted(packages - expected_packages):
        print(f"new bundled package: {package}")
        failed = True
    for package in sorted(expected_packages - packages):
        print(f"bundled package gone: {package}")
        failed = True
    for name, audited in sorted(entries.items()):
        candidates = {
            row for row in definitions if row[1] == name or row[1].endswith(f"__{name}")
        }
        for row in sorted(candidates - audited):
            print(f"{name}: not audited: {row}")
            failed = True
        for row in sorted(audited - set(definitions)):
            print(f"{name}: changed or gone: {row}")
            failed = True
    print("differences found" if failed else "the catalog matches")
    sys.exit(1 if failed else 0)


if __name__ == "__main__":
    main(sys.argv[1])
