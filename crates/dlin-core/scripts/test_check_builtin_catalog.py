"""Tests of the checks check_builtin_catalog.py makes on reviewed definitions.

Usage: python3 -m unittest discover -s crates/dlin-core/scripts
"""

import hashlib
import unittest

import check_builtin_catalog as check

PARAMS = ["string_text", "delimiter_text", "part_number"]


def reviewed(*calls):
    return check.Entry(
        PARAMS,
        {("dbt", "split_part"), ("dbt", "default__split_part"), ("x", "x__split_part")},
        {("dbt", "_split_part_negative")},
        {("x", "x__split_part"): (None, set(calls))},
    )


def problem(body, *calls, definitions=None, entries=None):
    entry = reviewed(*calls)
    digest = hashlib.sha256(body.encode()).hexdigest()
    entry.reviewed[("x", "x__split_part")] = (digest, set(calls))
    if definitions is None:
        definitions = {
            ("dbt", "default__split_part"): [(PARAMS, "split({{ string_text }})")],
            ("dbt", "_split_part_negative"): [(PARAMS, "{{ string_text }}")],
            ("dbt", "split_part"): [(PARAMS, "")],
        }
    return check.reviewed_problem("split_part", entry, ("x", "x__split_part"), body, definitions, entries)


class ReviewedCalls(unittest.TestCase):
    def test_accepts_the_reviewed_forms(self):
        body = (
            "{% set expr %}x{% endset %}{% if part_number >= 0 %}{% set expr %}"
            "{{ part_number - 1 if part_number > 0 else part_number }}{% endset %}"
            "{% else %}{{ dbt._split_part_negative(string_text, delimiter_text, part_number) }}"
            "{{ abs(part_number) }}{% endif %}{{ return(expr) }}"
        )
        self.assertIsNone(
            problem(body, ("Dbt", "_split_part_negative"), ("Undefined", "abs"))
        )

    def test_rejects_a_changed_body(self):
        entry = reviewed()
        entry.reviewed[("x", "x__split_part")] = ("0" * 64, set())
        self.assertEqual(
            check.reviewed_problem("split_part", entry, ("x", "x__split_part"), "x", {}),
            "the body is not the one reviewed",
        )

    def test_rejects_undeclared_and_missing_calls(self):
        self.assertIn("not the declared", problem("{{ ref('a') }}"))
        self.assertIn("not the declared", problem("x", ("Undefined", "abs")))

    def test_rejects_rebinding_dbt_or_a_parameter(self):
        for body in (
            "{% set dbt %}x{% endset %}{{ dbt.default__split_part(string_text) }}",
            "{% set string_text %}x{% endset %}",
            "{% set dbt = string_text %}",
        ):
            self.assertIsNotNone(problem(body, ("Dbt", "default__split_part")), body)

    def test_returns_only_a_local_value(self):
        for body in (
            "{{ return('dbt.x') }}",
            "{{ return(string_text) }}",
            "{{ return(dbt.default__split_part(string_text) ~ string_text) }}",
            "{{ return(expr) }}{% set expr %}x{% endset %}",
        ):
            self.assertIn("returns something else", problem(body), body)

    def test_rejects_methods_filters_and_unknown_names(self):
        for body in (
            "{{ string_text.strip() }}",
            "{{ string_text | upper }}",
            "{{ target.type }}",
            "{{ adapter.dispatch('cast', 'dbt')(string_text) }}",
        ):
            self.assertIsNotNone(problem(body), body)

    def test_direct_calls_reach_a_terminal_default_or_internal(self):
        self.assertIn(
            "not a default or internal",
            problem("{{ dbt.split_part(string_text) }}", ("Dbt", "split_part")),
        )
        looping = {
            ("dbt", "default__split_part"): [
                (PARAMS, "{{ dbt.default__split_part(string_text) }}")
            ],
        }
        self.assertIn(
            "calls a macro",
            problem(
                "{{ dbt.default__split_part(string_text) }}",
                ("Dbt", "default__split_part"),
                definitions=looping,
            ),
        )

    def test_direct_targets_call_no_macro_at_all(self):
        unqualified = {
            ("dbt", "default__split_part"): [(PARAMS, "{{ helper(string_text) }}")],
        }
        self.assertIsNotNone(
            problem(
                "{{ dbt.default__split_part(string_text) }}",
                ("Dbt", "default__split_part"),
                definitions=unqualified,
            )
        )
        entry = reviewed(("Dbt", "_split_part_negative"))
        entry.reviewed[("dbt", "_split_part_negative")] = (None, {("Undefined", "helper")})
        self.assertIn(
            "is reviewed",
            check.terminal_problem(
                "split_part", entry, ("dbt", "_split_part_negative"), "{{ string_text }}"
            ),
        )

    def test_undefined_names_are_defined_by_no_bundled_package(self):
        definitions = {("dbt_fabric", "abs"): [(["x"], "")]}
        self.assertIn(
            "defined by a bundled package",
            problem("{{ abs(part_number) }}", ("Undefined", "abs"), definitions=definitions),
        )


class DispatchCalls(unittest.TestCase):
    def setUp(self):
        _, self.entries = check.catalog()

    def test_wrapper_and_explicit_dispatch(self):
        for body in (
            "{{ dbt.cast(string_text, delimiter_text) }}",
            "{{ adapter.dispatch('cast', 'dbt')(string_text, delimiter_text) }}",
        ):
            self.assertIsNone(problem(body, ("Dispatch", "cast"), entries=self.entries))
            self.assertIsNotNone(problem(body, entries=self.entries))
            self.assertIsNotNone(problem(body, ("Dbt", "cast"), entries=self.entries))
        self.assertIsNone(problem(
            "{{ dbt.string_literal(string_text) }}",
            ("Dispatch", "string_literal"), entries=self.entries,
        ))

    def test_requires_literal_dbt_dispatch_and_positional_arguments(self):
        for call in (
            "adapter.dispatch('cast', 'pkg')(string_text, delimiter_text)",
            "adapter.dispatch(string_text, 'dbt')(string_text, delimiter_text)",
            "adapter.dispatch('cast', 'dbt')",
            "adapter.dispatch('cast', 'dbt')(string_text)",
            "adapter.dispatch('cast', 'dbt')(string_text, type=delimiter_text)",
            "adapter.dispatch('cast', 'dbt')(string_text, delimiter_text)()",
            "dbt.cast(string_text)",
            "dbt.cast(string_text, delimiter_text, part_number)",
            "dbt.cast(string_text, type=delimiter_text)",
            "dbt.cast(ref('hidden'), delimiter_text)",
        ):
            self.assertIsNotNone(problem(
                "{{ " + call + " }}", ("Dispatch", "cast"), entries=self.entries,
            ), call)
        self.assertIsNotNone(problem(
            "{% set adapter %}x{% endset %}{{ adapter.dispatch('cast', 'dbt')(string_text, delimiter_text) }}",
            ("Dispatch", "cast"), entries=self.entries,
        ))

    def test_cycles_and_missing_targets(self):
        self.assertEqual(list(check.dispatch_problems(self.entries)), [])
        for target in ("a", "b", "missing"):
            entries = {"a": reviewed(("Dispatch", target)), "b": reviewed(("Dispatch", "a"))}
            issues = list(check.dispatch_problems(entries))
            self.assertEqual(len(issues), 1)
            self.assertIn("unknown" if target == "missing" else "cycle", issues[0])

    def test_upper_is_limited_to_comparing_a_parameter(self):
        self.assertIsNone(problem("{% if (string_text|upper == 'X') %}x{% endif %}"))
        self.assertIsNotNone(problem("{{ string_text|upper }}"))
        self.assertIsNotNone(problem("{% if (hidden|upper == 'X') %}x{% endif %}"))


class MethodReviews(unittest.TestCase):
    def setUp(self):
        _, self.entries = check.catalog()
        self.predicates = check.predicates(check.CATALOG.read_text())

    def test_nested_calls_and_method_receivers(self):
        # Reconstitute output vs statement tags for a negative mutation test.
        _, _, sequence = check.TAG_SEQUENCES[0]
        body = "".join(
            "{{ " + line[1:] + " }}" if line.startswith("=")
            else "{% " + line[1:] + " %}"
            for line in sequence.splitlines()
        ).replace("@wrapper", "string_literal").replace("@helper", "predicate")
        params = ["field", "type"]
        expected = {("helper", "predicate"), ("method", "field"),
                    ("method", "type"), ("dispatch", "string_literal")}
        self.assertEqual(check.reviewed_calls(params, body, self.entries), expected)
        for original, replacement in (
            ("tojson(field)", "tojson(type)"),
            ("tojson(field)", "hidden(field)"),
            ("nested_field.strip", "field.strip"),
            ("nested_field in field", "nested_field in type"),
            ("loop.last", "loop.index"),
            ("is iterable", "is callable"),
            ("type.lower()", "type.upper()"),
            ("dbt.string_literal", "dbt.cast"),
            ("[6:-1]", "[0:]"),
        ):
            self.assertIn(original, body)
            self.assertIsInstance(check.reviewed_calls(
                params, body.replace(original, replacement), self.entries
            ), str, original)

    def test_predicate_inventory_and_boolean_body(self):
        body = "{{ return(type.lower().startswith('array') or type.lower() == 'geography') }}"
        digest = hashlib.sha256(body.encode()).hexdigest()
        expected = {key: ("type", digest) for key in self.predicates}
        definitions = {key: [(["type"], body)] for key in expected}
        self.assertEqual(len(expected), 3)
        issues = lambda: list(check.predicate_problems(self.entries, definitions, expected))
        self.assertEqual(issues(), [])
        key = next(iter(expected))
        definitions[("other", key[1])] = definitions[key]
        self.assertTrue(issues())
        del definitions[("other", key[1])]
        del definitions[key]
        self.assertTrue(issues())
        definitions[key] = [(["different"], body)]
        self.assertTrue(issues())
        changed = "{{ return(ref('hidden')) }}"
        definitions[key] = [(["type"], changed)]
        expected[key] = ("type", hashlib.sha256(changed.encode()).hexdigest())
        self.assertTrue(issues())

    def test_signature_is_specific_to_the_definition(self):
        entry = self.entries["safe_cast"]
        self.assertEqual(entry.params, ["field", "type"])
        self.assertEqual(entry.signatures, {
            ("dbt_clickhouse", "clickhouse__safe_cast"): ["field", "dtype"]
        })
        self.assertIsInstance(check.reviewed_calls(["field", "type"], "{{ field.strip() }}"), str)


class CatalogReading(unittest.TestCase):
    def test_reads_every_entry_and_reviewed_row(self):
        _, entries = check.catalog()
        self.assertIn("split_part", entries)
        self.assertTrue(entries["split_part"].reviewed)

    def test_reads_dispatch_declarations_in_single_reviewed_rows(self):
        source = check.CATALOG.read_text().replace(
            "calls: &[],", 'calls: &[BundledCall::Dispatch("string_literal")],', 1
        )
        _, entries = check.catalog(source)
        _, calls = entries["cast"].reviewed[("dbt_snowflake", "snowflake__cast")]
        self.assertEqual(calls, {("Dispatch", "string_literal")})
        with self.assertRaises(SystemExit):
            check.catalog(source.replace("BundledCall::Dispatch(", "BundledCall::Dispatch( "))

    def test_fails_on_an_entry_or_row_it_cannot_read(self):
        source = check.CATALOG.read_text()
        for old, new in (
            ("        reviewed: &[\n            // Computes", "        // Reviewed.\n        reviewed: &[\n            // Computes"),
            ("            Reviewed {\n                definition: (\"dbt_bigquery\"", "            Reviewed {\n                // BigQuery.\n                definition: (\"dbt_bigquery\""),
        ):
            self.assertIn(old, source)
            with self.assertRaises(SystemExit):
                check.catalog(source.replace(old, new, 1))


if __name__ == "__main__":
    unittest.main()
