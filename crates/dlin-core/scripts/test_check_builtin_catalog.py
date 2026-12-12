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


def problem(body, *calls, definitions=None):
    entry = reviewed(*calls)
    digest = hashlib.sha256(body.encode()).hexdigest()
    entry.reviewed[("x", "x__split_part")] = (digest, set(calls))
    if definitions is None:
        definitions = {
            ("dbt", "default__split_part"): [(PARAMS, "split({{ string_text }})")],
            ("dbt", "_split_part_negative"): [(PARAMS, "{{ string_text }}")],
            ("dbt", "split_part"): [(PARAMS, "")],
        }
    return check.reviewed_problem("split_part", entry, ("x", "x__split_part"), body, definitions)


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


class CatalogReading(unittest.TestCase):
    def test_reads_every_entry_and_reviewed_row(self):
        _, entries = check.catalog()
        self.assertIn("split_part", entries)
        self.assertTrue(entries["split_part"].reviewed)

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
