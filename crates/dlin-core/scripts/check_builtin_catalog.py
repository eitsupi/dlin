"""Check the builtin macro catalog against a dbt Fusion checkout.

Usage: python3 check_builtin_catalog.py <dbt-core checkout>

The checkout is https://github.com/dbt-labs/dbt-core. The script reads the
catalog in src/parser/jinja/interp/builtin_macros.rs and guards the
assumptions of its audit, when moving to another revision:

- the bundled packages, by the name in each dbt_project.yml, are the ones
  the catalog lists;
- for each entry, the definitions it can select, the wrapper and every
  `<prefix>__<name>` macro, are the audited ones, each defined once;
- each definition takes the declared required parameters, including any
  implementation-specific parameter names;
- the wrapper is exactly `{{ return(adapter.dispatch('<name>', 'dbt')(<params>)) }}`;
- the Jinja in each implementation only renders its parameters: it calls
  nothing but `api.Column.translate_type` and `dbt.default__<name>`
  (possibly through `return`), and uses only the `join` and `length` filters
  and `if`/`else`. Anything else, such as `ref`, `builtins`, `set`,
  `caller`, `return(field)` or calling a parameter, fails;
- an implementation reviewed by hand instead (`reviewed` in the catalog) has
  the body it was reviewed with, by its SHA-256 digest, and the calls it
  declares: `dbt.<name>` of the entry's `default__` or internal definition,
  which must call no macro itself, positional calls to catalog wrappers or
  explicit dbt dispatches (with no cycles), and unqualified names that no bundled
  package defines. Its Jinja may also set new local values with block `set`,
  compute with them, return one of them and compare an uppercased parameter
  to a string literal in a branch, but may not use any other name,
  method, filter or call outside the exact tag sequences below. These also
  check method receivers and predicate definitions. Recheck the environment
  function tojson at revision changes (dbt-jinja-utils/src/functions/base.rs). That an unqualified name is not a function either
  (`Undefined` in the catalog) is not checked here: when moving to another
  revision, check that dbt Fusion registers no global function of that name;
- each internal definition (`internal`), called directly by `dbt.<name>`, is
  defined once, takes the entry's parameters and only renders them.

It exits with 1 and lists the failures. Audit each one again, update the
catalog (or drop the entry), and set FUSION_REVISION to the checkout's
revision. The check is a guard for these few macros, not a proof of what an
arbitrary macro does.
"""

import collections
import graphlib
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
CALL_KINDS = {"Dbt": "dbt", "Undefined": "unqualified", "Dispatch": "dispatch",
              "Helper": "helper", "Method": "method"}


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


Entry = collections.namedtuple("Entry", "params audited internal reviewed signatures", defaults=[None])


def catalog(source=None):
    """The bundled packages, and each entry by name.

    The catalog is read with regular expressions, which skip an entry or a
    reviewed row whose layout they do not expect, such as one with a comment
    between its fields. So the entries and reviewed rows are also counted
    more loosely, and a mismatch fails."""
    if source is None:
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
        signatures = {}
        for package, definition, digest, own_params, calls in re.findall(
            r'Reviewed \{\s*definition: \("(\w+)", "(\w+)"\),\s*digest: "(\w+)",'
            r"\s*params: &\[(.*?)\],\s*calls: &\[(.*?)\],\s*\}",
            reviewed,
            re.DOTALL,
        ):
            call_pattern = r'BundledCall::(\w+)\("(\w+)"\)'
            parsed = set(re.findall(call_pattern, calls))
            if (re.sub(call_pattern, "", calls).strip(" ,\t\r\n")
                    or any(kind not in CALL_KINDS for kind, _ in parsed)):
                raise SystemExit(f"cannot read calls for {package}.{definition}")
            if own_params:
                signatures[(package, definition)] = re.findall(r'"(\w+)"', own_params)
            rows[(package, definition)] = (digest, parsed)
        entries[name] = Entry(
            re.findall(r'"(\w+)"', params),
            set(re.findall(r'\("(\w+)", "(\w+)"\)', audited)),
            set(re.findall(r'\("(\w+)", "(\w+)"\)', internal)),
            rows, signatures,
        )
    named = re.findall(r'^\s*name: "(\w+)",', source, re.MULTILINE)
    if sorted(named) != sorted(entries):
        missed = sorted(set(named) - set(entries))
        raise SystemExit(f"cannot read the catalog entries {missed or named}")
    reviewed_rows = len(re.findall(r"^\s*(?:reviewed: &\[)?Reviewed \{", source, re.MULTILINE))
    if reviewed_rows != sum(len(entry.reviewed) for entry in entries.values()):
        raise SystemExit(f"cannot read every one of the {reviewed_rows} reviewed rows")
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


def dispatch_call(found, entries, values):
    """Recognize a whole positional call to a wrapper or a dispatch result."""
    if not found or found[0][0] != "name":
        return None
    head = found[0][1]
    if head == "adapter.dispatch":
        if len(found) < 6 or found[2][0] != "string" or found[1:6] != [
            ("punct", "("), found[2], ("punct", ","), ("string", "dbt"), ("punct", ")")
        ]:
            return None
        name = found[2][1]
        args = found[6:]
    elif head.startswith("dbt."):
        name = head[4:]
        args = found[1:]
    else:
        return None
    if name not in entries:
        return None
    arity = len(entries[name].params)
    if (not args or args[0] != ("punct", "(") or args[-1] != ("punct", ")")
            or len(args) != 2 + max(0, 2 * arity - 1)):
        return None
    for i, token in enumerate(args[1:-1]):
        if i % 2:
            if token != ("punct", ","):
                return None
        elif token[0] != "name" or token[1] not in values:
            return None
    return name


def dispatch_problems(entries):
    graph = graphlib.TopologicalSorter()
    for name, entry in entries.items():
        for _, calls in entry.reviewed.values():
            for kind, callee in calls:
                if kind == "Dispatch":
                    if callee not in entries:
                        yield f"{name}: unknown dispatch target {callee}"
                    graph.add(name, callee)
    try:
        graph.prepare()
    except graphlib.CycleError as error:
        yield f"dispatch cycle: {error.args[1]}"


# A method call can invoke a macro stored on its receiver. Match entire
# sequences of Jinja tags, including block scope and the origin of loop
# elements. Never enable individual constructs for all reviewed bodies.
# Each row gives the signature, arguments requiring data checks and tags
# (% statement, = output). Only the names of audited calls are captured.
TAG_SEQUENCES = (
    (("field", "type"), ("field", "type"), r"""%if type.lower().startswith('array') and field is iterable and (field is not string and field is not mapping) and field | length > 0
%set nested_type = type.lower()[6:-1]
%if @helper(nested_type)
=nested_type
%for nested_field in field
=nested_field.strip('"').strip("'")
=',' if not loop.last
%endfor
%else
=nested_type
=field
%endif
%elif type.lower() == 'json' and field is mapping
=dbt.@wrapper(tojson(field))
%elif @helper(type) and field is string
=field.strip('"').strip("'")
=type
%else
=field
=type
%endif"""),
    (("field", "dtype"), (), r"""%if field == 'null'
=dtype | replace("'", "\\'")
=dtype
%else
=field
=dtype
%endif"""),
    (("field", "type"), (), r"""%set t = type | lower
%if t == "boolean"
=field
=field
=type
%elif t.startswith("timestamp")
=field
=field
=type
%elif t == "date"
=field
=field
=type
%elif t.startswith("decimal") or t.startswith("numeric") or t.startswith("number") or t.startswith("double") or t in ["int", "integer", "bigint", "smallint", "tinyint", "float", "real"]
=field
=field
=type
%else
=field
=type
%endif"""),
    (("field", "type"), (), r"""%if type|upper == "GEOMETRY"
=field
%elif type|upper == "GEOGRAPHY"
=field
%elif type|upper != "VARIANT"
%set field_as_string =  dbt.@wrapper(field) if field is number else field
=field_as_string
=type
%else
=adapter.dispatch('@dispatch', 'dbt')(field, type)
%endif"""),
    (("field", "type"), ("field", "type"), r"""%set field_clean = field.strip('"').strip("'") if (@helper(type) and field is string) else field
=field_clean
=type"""),
)


def sequence_calls(params, body, entries):
    tags = "\n".join(
        "=" + m[1].strip() if m[1] is not None else "%" + m[2].strip()
        for m in TAG.finditer(body)
    )
    for signature, receivers, sequence in TAG_SEQUENCES:
        if tuple(params) != signature:
            continue
        pattern = re.sub(r"@\w+", lambda _: r"(\w+)", re.escape(sequence))
        match = re.fullmatch(pattern, tags)
        if not match:
            continue
        calls = {("method", receiver) for receiver in receivers}
        for kind, target in zip(re.findall(r"@([a-z]+)", sequence), match.groups()):
            if kind == "helper":
                calls.add(("helper", target))
            else:
                arity = 1 if kind == "wrapper" else 2
                if target not in entries or len(entries[target].params) != arity:
                    return f"unknown target or wrong argument count for {target}"
                calls.add(("dispatch", target))
        return calls
    return None


def predicates(source):
    block = re.search(r"const PREDICATES: .*?= &\[(.*?)\];", source, re.DOTALL).group(1)
    row = r'\(\s*"(\w+)",\s*"(\w+)",\s*"(\w+)",\s*"([a-f0-9]{64})",?\s*\)'
    parsed = re.findall(row, block)
    result = {(pkg, name): (param, digest) for pkg, name, param, digest in parsed}
    if len(result) != len(parsed) or re.sub(row, "", block).strip(" ,\t\r\n"):
        raise SystemExit("invalid or duplicate predicate declaration")
    return result


def predicate_problems(entries, definitions, expected):
    required = {
        (package, target)
        for entry in entries.values()
        for (package, _), (_, calls) in entry.reviewed.items()
        for kind, target in calls if kind == "Helper"
    }
    names = {name for _, name in required}
    actual = {key for key in definitions if key[1] in names}
    if actual != required or set(expected) != required:
        yield f"predicate definitions differ: {sorted(actual)} vs {sorted(required)} vs {sorted(expected)}"
    for key in sorted(actual & expected.keys()):
        param, digest = expected[key]
        found = definitions[key]
        if len(found) != 1 or found[0][0] != [param]:
            yield f"{key}: expected exactly one predicate with parameter {param}"
            continue
        body = found[0][1]
        term = re.escape(param) + r"\.lower\(\)(?:\.startswith\('[a-z]+'\)| == '[a-z]+')"
        if (hashlib.sha256(body.encode()).hexdigest() != digest
                or not re.fullmatch(r"\s*\{\{\s*return\(" + term + "(?: or " + term + r")*\)\s*\}\}\s*", body)):
            yield f"{key}: changed or non-boolean predicate"


def reviewed_calls(params, body, entries=None):
    """The calls in the Jinja of a reviewed implementation, as
    `{("dbt" | "dispatch" | "unqualified", name)}`, or a problem.

    Besides its parameters, the Jinja may name the local values it sets with
    a block `set` of a name other than `dbt` and the parameters, after
    setting them, and `return` one of them as the whole of a tag."""
    if {"adapter", "dbt"}.intersection(params):
        return "parameter shadows a dispatch namespace"
    sequence = sequence_calls(params, body, entries or {})
    if sequence is not None:
        return sequence
    local = set()
    calls = set()
    for match in TAG.finditer(body):
        text = match.group(0)
        tag = match.group(1) if match.group(1) is not None else match.group(2)
        found = tokens(tag, REVIEWED_TOKEN)
        if found is None:
            return f"unexpected syntax in {text!r}"
        if match.group(1) is not None:
            target = dispatch_call(found, entries or {}, local.union(params))
            if target is not None:
                calls.add(("dispatch", target))
                continue
        elif (len(found) == 9 and found[0] in (("name", "if"), ("name", "elif"))
              and found[2][0] == "name" and found[2][1] in params
              and found[7][0] == "string" and found[1:] == [
                  ("punct", "("), found[2], ("punct", "|"), ("name", "upper"),
                  ("punct", "="), ("punct", "="), found[7], ("punct", ")")
              ]):
            continue
        if found and found[0] == ("name", "set"):
            if match.group(2) is None or len(found) != 2 or found[1][0] != "name":
                return f"sets other than a block in {text!r}"
            target = found[1][1]
            if target in params or target in REVIEWED_KEYWORDS or target in ("dbt", "adapter") or "." in target:
                return f"sets {target!r} in {text!r}"
            local.add(target)
            continue
        if found and found[0] == ("name", "return"):
            if (
                match.group(1) is None
                or len(found) != 4
                or found[1] != ("punct", "(")
                or found[2][0] != "name"
                or found[2][1] not in local
                or found[3] != ("punct", ")")
            ):
                return f"returns something else in {text!r}"
            continue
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
            if value.startswith("dbt.") and value.count(".") == 1 and called:
                calls.add(("dbt", value[4:]))
            elif "." in value or value in ("return", "set"):
                return f"uses {value!r} in {text!r}"
            elif value in params or value in local or value in REVIEWED_KEYWORDS:
                if called:
                    return f"calls {value!r} in {text!r}"
            elif called:
                calls.add(("unqualified", value))
            else:
                return f"uses {value!r} in {text!r}"
    return calls


def direct_targets(name, entry):
    """The definitions a reviewed implementation may call as `dbt.<name>()`:
    the `default__` implementation and the internal definitions, which
    dispatch nothing."""
    return {("dbt", f"default__{name}")} | entry.internal


def terminal_problem(name, entry, target, body):
    """Whether a definition called directly does more than render its
    parameters, or calls a macro."""
    if target in entry.reviewed:
        return "is reviewed, so it may call a macro"
    problem = implementation_problem(name, entry.params, body)
    if problem:
        return problem
    for match in TAG.finditer(body):
        tag = match.group(1) if match.group(1) is not None else match.group(2)
        if re.search(r"\bdbt\.", tag):
            return f"calls a macro in {match.group(0)!r}"
    return None


def reviewed_problem(name, entry, key, body, definitions, entries=None):
    digest, declared = entry.reviewed[key]
    if hashlib.sha256(body.encode()).hexdigest() != digest:
        return "the body is not the one reviewed"
    params = (entry.signatures or {}).get(key, entry.params)
    calls = reviewed_calls(params, body, entries)
    if isinstance(calls, str):
        return calls
    expected = {(CALL_KINDS.get(kind, kind), callee) for kind, callee in declared}
    if calls != expected:
        return f"calls {sorted(calls)}, not the declared {sorted(expected)}"
    for kind, callee in sorted(declared):
        if kind == "Dbt":
            target = ("dbt", callee)
            if target not in direct_targets(name, entry):
                return f"calls dbt.{callee}, which is not a default or internal definition"
            found = definitions.get(target, [])
            problem = (
                terminal_problem(name, entry, target, found[0][1])
                if len(found) == 1
                else "is not defined once"
            )
            if problem:
                return f"dbt.{callee} {problem}"
        if kind == "Undefined" and any(defined == callee for _, defined in definitions):
            return f"{callee!r} is defined by a bundled package"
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
    failures = list(dispatch_problems(entries))
    failures.extend(predicate_problems(entries, definitions, predicates(CATALOG.read_text())))
    for package in sorted(packages - expected_packages):
        failures.append(f"new bundled package: {package}")
    for package in sorted(expected_packages - packages):
        failures.append(f"bundled package gone: {package}")
    for name, entry in sorted(entries.items()):
        params = entry.params
        if ("dbt", name) not in entry.audited or ("dbt", f"default__{name}") not in entry.audited:
            failures.append(f"{name}: missing wrapper or default")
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
            signature = entry.signatures.get(key, params)
            if (own_params != signature or len(signature) != len(params)
                    or len(set(signature)) != len(params)):
                failures.append(f"{name}: {key} takes {own_params}, expected {signature} with arity {len(params)}")
                continue
            if key[1] == name:
                problem = wrapper_problem(name, params, body)
            elif key in entry.reviewed:
                problem = reviewed_problem(name, entry, key, body, definitions, entries)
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
