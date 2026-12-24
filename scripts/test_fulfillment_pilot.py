"""Synthetic read-only replay checks for the outbound evidence pilot."""
from copy import deepcopy
import json
from pathlib import Path
import subprocess
import sys
import unittest

import fulfillment_pilot as pilot


def snapshot(*lines):
    return {"version": 1, "elapsed_seconds": 2000, "lines": list(lines),
            "incidents": dict.fromkeys(pilot.INCIDENTS, 0)}


def line(key=1, **updates):
    return {"key": key, "entered": 0, "deadline": 500, "ack_997": 50, "advice_945": 100,
            "packages": [{"key": 1, "carrier_scan": 200}, {"key": 2, "carrier_scan": 300}],
            "match": None, "case": None, **updates}


def case(assigned=True, **updates):
    return {"assigned": assigned, "reason": "missing_scan", "opened": 250, "due": 600, **updates}


def automatic(at):
    return {"at": at, "method": "automatic"}


class FulfillmentPilotTests(unittest.TestCase):
    def test_no_eligible_lines_keeps_zero_denominators(self):
        report = pilot.replay(snapshot({"key": 1, "exclude": "test"}))
        self.assertEqual(report["excluded"]["test"], 1)
        for field in ("coverage", "automatic_within_15_minutes", "accounted_for"):
            self.assertEqual(report[field], {"count": 0, "total": 0})
        self.assertIsNone(report["exceptions"]["median_seconds"])
        self.assertIsNone(report["exceptions"]["oldest_open_seconds"])

    def test_package_feed_outage_keeps_due_lines_in_coverage(self):
        data = snapshot(line(1, packages=None, advice_945=None), line(2, packages=None),
                        line(3, ack_997=None, match=automatic(300)))
        report = pilot.replay(data)
        self.assertEqual(report["coverage"], {"count": 1, "total": 3})
        self.assertEqual(report["automatic_within_15_minutes"], {"count": 1, "total": 1})
        self.assertEqual(report["missing"]["unknown_package_set_lines"], 2)
        self.assertEqual(report["missing"]["carrier_packages"], 0)
        self.assertEqual(report["missing"]["advice_lines"], 1)
        data["lines"][1]["match"] = automatic(300)
        with self.assertRaises(ValueError):
            pilot.replay(data)

    def test_partial_carrier_evidence_stays_open_until_late_scan(self):
        partial = line(case=case(), deadline=2000)
        partial["packages"][1]["carrier_scan"] = None
        data = snapshot(partial)
        report = pilot.replay(data)
        self.assertEqual(report["coverage"], {"count": 0, "total": 1})
        self.assertEqual(report["missing"]["carrier_lines"], 1)
        self.assertEqual(report["missing"]["carrier_packages"], 1)
        self.assertEqual(report["accounted_for"]["count"], 1)
        self.assertEqual(report["exceptions"]["overdue_open"], {"count": 1, "total": 1})
        self.assertEqual(report["exceptions"]["oldest_open_seconds"], 1750)
        partial["match"] = automatic(2000)
        with self.assertRaises(ValueError):
            pilot.replay(data)
        partial["packages"][1]["carrier_scan"] = 1999
        after = pilot.replay(data)
        self.assertEqual(after["exceptions"]["open"], 0)
        self.assertEqual(after["by_reason"]["missing_scan"]["closed"], 1)
        self.assertEqual(after["exceptions"]["median_seconds"], 1750)
        self.assertEqual(after["automatic_within_15_minutes"]["count"], 1)

    def test_exact_deadline_last_input_and_automatic_window_are_distinct(self):
        data = snapshot(
            line(1, match=automatic(1200)),
            line(2, match=automatic(1201)),
            line(3, match=automatic(1500), advice_945=600, deadline=2001),
            line(4, match={"method": "manual", "at": 300}, case=case(reason="quantity_conflict")),
            line(5, case=case(assigned=False)),  # Complete inputs, no validated match.
            line(6, advice_945=None, case=case(reason="missing_advice")),
            line(7, advice_945=None, deadline=2001),
        )
        data["incidents"]["false_shipment"] = 1
        report = pilot.replay(data)
        self.assertEqual(report["coverage"], {"count": 4, "total": 5})
        self.assertEqual(report["automatic_within_15_minutes"], {"count": 2, "total": 5})
        self.assertEqual(report["accounted_for"], {"count": 5, "total": 7})
        self.assertEqual(report["missing"]["advice_lines"], 2)
        self.assertEqual(report["exceptions"]["unassigned_open"], 1)
        self.assertEqual(report["incidents"]["false_shipment"], 1)
        data["lines"].reverse()
        self.assertEqual(pilot.replay(data), report)

    def test_fourteen_day_replay_preserves_all_denominators(self):
        data = snapshot()
        data["elapsed_seconds"] = 14 * 86400
        for key in range(1000):
            start = key * 1200
            item = line(key, entered=start, deadline=start + 900, ack_997=start + 30,
                        advice_945=start + 120, packages=[{"key": 1, "carrier_scan": start + 300}])
            if key < 990:
                item["match"] = automatic(start + 360)
                if key < 30:
                    item["case"] = case(opened=start + 200, due=start + 900)
                if key < 4:
                    item["match"]["method"] = "manual"
            else:
                item["packages"][0]["carrier_scan"] = None
                item["case"] = case(opened=start + 900, due=start + 1800)
            data["lines"].append(item)
        report = pilot.replay(data)
        self.assertEqual(report["coverage"], {"count": 990, "total": 1000})
        self.assertEqual(report["automatic_within_15_minutes"], {"count": 986, "total": 990})
        self.assertEqual(report["accounted_for"], {"count": 1000, "total": 1000})
        self.assertEqual(report["exceptions"]["closed"], 30)
        self.assertEqual(report["exceptions"]["open"], 10)

    def test_incident_review_cannot_be_omitted_or_silently_defaulted(self):
        for counts in ({}, dict.fromkeys(pilot.INCIDENTS, False), dict.fromkeys(pilot.INCIDENTS, -1)):
            data = snapshot(line())
            data["incidents"] = counts
            with self.assertRaises(ValueError):
                pilot.replay(data)

    def test_duration_distribution_uses_only_validated_closures(self):
        data = snapshot(*(line(i, case=case(opened=300), match=automatic(300 + i))
                          for i in range(1, 21)), line(21, case=case()))
        exceptions = pilot.replay(data)["exceptions"]
        self.assertEqual(exceptions["closed"], 20)
        self.assertEqual(exceptions["median_seconds"], 10.5)
        self.assertEqual(exceptions["p95_seconds"], 19)

    def test_ambiguous_identity_and_invalid_times_fail(self):
        duplicate = line()
        duplicate["packages"][1]["key"] = 1
        for data in (snapshot(duplicate), snapshot(line(), line()),
                     snapshot(line(), {"key": 1, "exclude": "test"}),
                     snapshot(line(packages=[])), snapshot(line(entered=True)),
                     snapshot(line(ack_997=2001)), snapshot(line(match=automatic(299))),
                     snapshot(line(case=case(opened=301), match=automatic(300))),
                     snapshot(line(case=case(assigned=1))), snapshot(line(advice_945=-1))):
            with self.subTest(data=data), self.assertRaises(ValueError):
                pilot.replay(data)

    def test_cli_redacts_input_and_rejects_ambiguous_json(self):
        def run(payload):
            return subprocess.run([sys.executable, pilot.__file__], text=True, input=payload,
                                  capture_output=True, check=False)

        key = 9173281
        data = snapshot(line(key))
        result = run(json.dumps(data))
        self.assertEqual(result.returncode, 0)
        self.assertEqual(json.loads(result.stdout), pilot.replay(data))
        self.assertNotIn(str(key), result.stdout + result.stderr)
        unsafe = deepcopy(data)
        unsafe["lines"][0]["packages"][0]["customer"] = "PRIVATE_MARKER"
        for payload in (json.dumps(unsafe), "PRIVATE_MARKER", '{"version": 1, ' + json.dumps(data)[1:]):
            result = run(payload)
            self.assertEqual(result.returncode, 2)
            self.assertEqual(result.stdout, "")
            self.assertEqual(result.stderr, "Invalid fulfillment pilot export (expected v1).\n")

    def test_documented_example_replays(self):
        text = (Path(__file__).resolve().parents[1] / "docs" / "fulfillment-pilot.md").read_text()
        data = json.loads(text.split("```json\n", 1)[1].split("```", 1)[0])
        report = pilot.replay(data)
        self.assertEqual(report["coverage"], {"count": 0, "total": 1})
        self.assertEqual(report["exceptions"]["open"], 1)


if __name__ == "__main__":
    unittest.main()
