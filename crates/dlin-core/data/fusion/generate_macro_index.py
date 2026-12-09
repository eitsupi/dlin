"""Generate the index of the macros that dbt Fusion bundles.

Usage: python3 generate_macro_index.py <dbt-core checkout> > macro_index.tsv

The checkout is https://github.com/dbt-labs/dbt-core at the revision named in
the output header. The index holds the name of every macro, materialization
and generic test defined in the SQL files of each bundled package, and a
digest of its definition. It holds no macro source.

It is the inventory the builtin catalog is audited against, found by
scanning the files. It does not record which packages dbt Fusion loads for
an adapter (such as postgres for redshift), nor the order it registers
them in.

To update: check out a new revision, regenerate, and review the diff of the
names and digests. A changed digest of a macro the builtin catalog lists
(builtin_macros.rs) means its audit must be redone; the catalog's tests fail
until it is.
"""

import hashlib
import pathlib
import re
import subprocess
import sys

ASSETS = "crates/dbt-loader/src/dbt_macro_assets"

# `{% macro name(`, `{% test name(` and `{% materialization name, adapter %}`.
BLOCK = re.compile(
    r"\{%[-+]?\s*(macro|test|materialization)\s+(\w+)(.*?)[-+]?%\}(.*?)\{%[-+]?\s*end\1\s*[-+]?%\}",
    re.DOTALL,
)
# Comments and raw blocks define nothing.
IGNORED = re.compile(
    r"\{#.*?#\}|\{%[-+]?\s*raw\s*[-+]?%\}.*?\{%[-+]?\s*endraw\s*[-+]?%\}",
    re.DOTALL,
)
ADAPTER = re.compile(r"""adapter\s*=\s*['"](\w+)['"]""")


def registered_name(kind, name, header):
    if kind == "macro":
        return name
    if kind == "test":
        return f"test_{name}"
    adapters = ADAPTER.findall(header)
    return f"materialization_{name}_{adapters[0] if adapters else 'default'}"


def package_name(project_file):
    for line in project_file.read_text().splitlines():
        if line.startswith("name:"):
            return line.split(":", 1)[1].strip().strip("'\"")
    raise SystemExit(f"no name in {project_file}")


def main(checkout):
    root = pathlib.Path(checkout)
    revision = subprocess.run(
        ["git", "-C", str(root), "rev-parse", "HEAD"],
        check=True,
        capture_output=True,
        text=True,
    ).stdout.strip()
    rows = []
    for package_dir in sorted((root / ASSETS).iterdir()):
        project_file = package_dir / "dbt_project.yml"
        if not project_file.is_file():
            continue
        package = package_name(project_file)
        for path in sorted(package_dir.rglob("*.sql")):
            if "target" in path.relative_to(package_dir).parts:
                continue
            source = path.read_text()
            # Blank them out, keeping offsets, to hash the definitions as written.
            masked = IGNORED.sub(lambda m: " " * len(m.group(0)), source)
            for match in BLOCK.finditer(masked):
                kind, name, header, _ = match.groups()
                block = source[match.start() : match.end()]
                digest = hashlib.sha256(block.encode()).hexdigest()[:16]
                rows.append((package, registered_name(kind, name, header), digest))
    print(f"# dbt Fusion bundled macros, generated from dbt-labs/dbt-core {revision}")
    print("# package\tname\tdefinition digest")
    for row in sorted(rows):
        print("\t".join(row))


if __name__ == "__main__":
    main(sys.argv[1])
