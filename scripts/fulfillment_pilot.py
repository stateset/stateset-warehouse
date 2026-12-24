"""Replay a sanitized, single-facility outbound cohort. No live warehouse access."""
import json
import math
import statistics
import sys


EXCLUSIONS = ("outside_flow", "cancelled_before_entry", "test")
REASONS = ("missing_advice", "missing_scan", "quantity_conflict", "other")
INCIDENTS = ("duplicate_effect", "false_approval", "false_shipment", "excess_hold", "disclosure")
MATCH_WINDOW_SECONDS = 15 * 60


def require(condition):
    if not condition:
        raise ValueError("Invalid pilot export")


def fields(obj, *names):
    require(isinstance(obj, dict) and obj.keys() == set(names))


def natural(value):
    # JSON booleans are integers in Python. Reject them as timestamps and counts.
    require(type(value) is int and 0 <= value <= 2**53 - 1)
    return value


def observed(value, start, end):
    require(start <= natural(value) <= end)
    return value


def add_key(seen, key):
    require(natural(key) not in seen)
    seen.add(key)


def ratio(count, total):
    # Retain the exact denominator. An empty cohort does not imply success.
    return {"count": count, "total": total}


def last_required_input(line, end, missing):
    """A 997 acknowledges a document. A 945 still needs each carrier scan."""
    start = observed(line["entered"], 0, end)
    require(natural(line["deadline"]) >= start)
    if line["ack_997"] is not None:
        observed(line["ack_997"], start, end)
    advice = line["advice_945"]
    if advice is None:
        missing["advice_lines"] += 1
    else:
        observed(advice, start, end)

    packages = line["packages"]
    if packages is None:
        # The expected set can be unavailable during a feed outage. Keep
        # the line eligible without inventing a count of missing scans.
        missing["unknown_package_set_lines"] += 1
        return None
    require(isinstance(packages, list) and packages)
    seen = set()
    scans = []
    for package in packages:
        fields(package, "key", "carrier_scan")
        add_key(seen, package["key"])
        if package["carrier_scan"] is not None:
            scans.append(observed(package["carrier_scan"], start, end))
    if len(scans) < len(packages):
        missing["carrier_lines"] += 1
        missing["carrier_packages"] += len(packages) - len(scans)
        return None
    return None if advice is None else max(advice, max(scans))


def exception_stats(cases, end):
    durations = sorted(closed - case["opened"] for case, closed in cases if closed is not None)
    pending = [case for case, closed in cases if closed is None]
    return {
        "cases": len(cases),
        "closed": len(durations),
        "median_seconds": statistics.median(durations) if durations else None,
        "p95_seconds": durations[math.ceil(0.95 * len(durations)) - 1] if durations else None,
        "open": len(pending),
        "unassigned_open": sum(not case["assigned"] for case in pending),
        "overdue_open": ratio(sum(case["due"] < end for case in pending), len(pending)),
        "oldest_open_seconds": max((end - case["opened"] for case in pending), default=None),
    }


def replay(export):
    fields(export, "version", "elapsed_seconds", "lines", "incidents")
    require(natural(export["version"]) == 1)
    end = natural(export["elapsed_seconds"])
    fields(export["incidents"], *INCIDENTS)
    incidents = {key: natural(export["incidents"][key]) for key in INCIDENTS}
    require(isinstance(export["lines"], list))

    seen = set()
    excluded = dict.fromkeys(EXCLUSIONS, 0)
    missing = dict.fromkeys(("advice_lines", "carrier_lines", "carrier_packages", "unknown_package_set_lines"), 0)
    cases = []
    eligible = due = covered = complete = automatic = accountable = 0
    for line in export["lines"]:
        require(isinstance(line, dict) and "key" in line)
        add_key(seen, line["key"])
        if "exclude" in line:
            fields(line, "key", "exclude")
            require(line["exclude"] in EXCLUSIONS)
            excluded[line["exclude"]] += 1
            continue

        fields(line, "key", "entered", "deadline", "ack_997", "advice_945", "packages", "match", "case")
        eligible += 1
        last = last_required_input(line, end, missing)
        if last is not None:
            complete += 1
        if line["deadline"] <= end:
            due += 1
            if last is not None:
                covered += 1

        case = line["case"]
        match = line["match"]
        closed = None
        if match is not None:
            fields(match, "at", "method")
            require(last is not None and match["method"] in ("automatic", "manual"))
            closed = observed(match["at"], last, end)
            if match["method"] == "automatic" and closed - last <= MATCH_WINDOW_SECONDS:
                automatic += 1

        if case is not None:
            fields(case, "reason", "assigned", "opened", "due")
            require(case["reason"] in REASONS and type(case["assigned"]) is bool)
            opened = observed(case["opened"], line["entered"], closed if closed is not None else end)
            require(natural(case["due"]) >= opened)
            cases.append((case, closed))
        if closed is not None or (case is not None and case["assigned"]):
            accountable += 1

    return {
        "version": 1, "elapsed_seconds": end, "eligible_lines": eligible, "excluded": excluded,
        "coverage": ratio(covered, due), "missing": missing,
        "automatic_within_15_minutes": ratio(automatic, complete),
        "accounted_for": ratio(accountable, eligible),
        "exceptions": exception_stats(cases, end),
        "by_reason": {
            reason: exception_stats([pair for pair in cases if pair[0]["reason"] == reason], end)
            for reason in REASONS
        },
        "incidents": incidents,
    }


def unique_fields(pairs):
    obj = dict(pairs)
    require(len(obj) == len(pairs))
    return obj


def main():
    try:
        report = replay(json.load(sys.stdin, object_pairs_hook=unique_fields))
    except (ValueError, RecursionError):
        # Never echo rows, unrecognized fields or parser details to operator logs.
        print("Invalid fulfillment pilot export (expected v1).", file=sys.stderr)
        return 2
    print(json.dumps(report, sort_keys=True, allow_nan=False, indent=2))
    return 0


if __name__ == "__main__":
    sys.exit(main())
