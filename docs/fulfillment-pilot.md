# Read-only outbound evidence replay

Use this offline check to compare the same outbound flow at one facility across two approved periods. The tool reads one sanitized JSON snapshot from standard input and writes aggregate JSON. It has no database, network, credential or writeback path. It cannot authorize a shipment, authenticate a feed, prove physical custody or qualify a release.

Before capture, freeze the facility, eligible flow, exclusions, evidence deadlines, retention, cost ceiling and review policy. Include consecutive lines even during feed outages. Reconcile source counts and safety incidents independently. Keep both the source and the line-to-key mapping in the restricted review system. Never commit real exports.

## Run

Save the synthetic example as `cohort.json` outside the repository. From the repository root run the following commands.

```bash
python3 scripts/fulfillment_pilot.py < /path/to/cohort.json
python3 -m unittest discover -s scripts -p 'test_fulfillment_pilot.py'
```

The example covers an acknowledged document and warehouse advice for a line split across two packages. One independent carrier scan is missing. Expect zero of one due lines covered, one open case and one of one lines accounted for because someone owns the case.

```json
{
  "version": 1,
  "elapsed_seconds": 7200,
  "incidents": {
    "duplicate_effect": 0, "false_approval": 0, "false_shipment": 0,
    "excess_hold": 0, "disclosure": 0
  },
  "lines": [
    {
      "key": 1, "entered": 0, "deadline": 3600,
      "ack_997": 60, "advice_945": 120,
      "packages": [
        {"key": 1, "carrier_scan": 300},
        {"key": 2, "carrier_scan": null}
      ],
      "case": {"reason": "missing_scan", "assigned": true, "opened": 3600, "due": 5400},
      "match": null
    }
  ]
}
```

## Export contract

- Use one export per facility and period. Times are whole seconds from the same period start through `elapsed_seconds`. Only evidence and case deadlines may be in the future.
- Use synthetic, snapshot-local integer keys for lines and for packages within each line. One row represents the latest validated state of one line, including every expected package. Deduplicate retries before export. Repeated keys, unknown fields and invalid timelines reject the whole snapshot. Omit amounts, quantities, names, addresses, tracking numbers, signatures and free text.
- An excluded row contains only `key` and `exclude`. Use `outside_flow`, `cancelled_before_entry` or `test`. A missing source, delayed input or conflict is never grounds for exclusion.
- `ack_997`, `advice_945` and `carrier_scan` are receipt times or null. Only a validated independent carrier acceptance counts as a scan. Never copy a WMS handoff, shipping label or functional acknowledgment into that field.
- Keep `match` null until a correct reconciliation is validated. Then supply `{"at": 4050, "method": "manual"}`. Use `automatic` only when no human intervention was needed. The timestamp must follow or equal every required input. Do not mark a quantity conflict reconciled without validating the correction.
- Keep one case per line from its first discrepancy through closure. Set `case` to null if none arose. Reasons are `missing_advice`, `missing_scan`, `quantity_conflict` or `other`. Record assignment as a boolean. A validated match closes a case. Retain actual ownership, source revisions and review history separately.
- Supply reviewed nonnegative incident counts, including failed attempts and retries. A missing review must hold evaluation. Do not assume zero.

## Projecting signed package evidence

A trusted exporter must group the current verified package manifests by tenant, store, order and line **before** replacing references with synthetic keys. Check the expected package set against an independent packing record. Never infer it from the number of carrier scans or successful receipts. If the set is unavailable, pass `packages: null`. The line stays eligible and cannot match. The report counts these lines separately in `unknown_package_set_lines` without inventing missing package counts. An empty package list is invalid.

For each package, check issuer authority, source records, freshness, quantities and revision history outside this tool. Project the receipt time from the applicable observation's `collected_at` in seconds since the period start. Set `advice_945` to the latest required advice receipt covering the entire line, or null while any required advice is absent. Use `carrier.acceptance` only for its corresponding package. Do not copy the restricted manifest into the replay. The optional 997 never counts toward package completeness.

## Comparing periods

Coverage counts lines with advice and every scan at replay time among lines whose deadline has arrived. Missing source counters include all eligible lines. They may overlap. Automatic matching counts correct, unattended matches within 900 seconds of the last required input among **all** complete lines, including late, conflicting and unresolved lines. Accountability counts a validated match or owned open case once per eligible line.

Each rate reports its numerator and denominator. A zero denominator means there was no sample. Compare the pilot against the preceding 28 days by facility and reason. Use the median and nearest-rank p95 from closed cases alongside open counts, oldest age and overdue share among open cases. A null duration means there were no qualifying cases. Restrict access to aggregate output, especially small groups.

No score alone authorizes expansion. Source adapters, history integrity, QA sampling, operator signoff, eligibility, costs and safety decisions remain separate review steps.
