//! Fast, database-free tests for the planners and label renderers. Every
//! planned task is executed through the real domain reducer, so a plan that
//! names a command the server would reject fails here in milliseconds.
use proptest::prelude::*;
use serde_json::{json, Value};
use stateset_warehouse::{batch_pick, cycle_counts, domain::*, labels, putaway, replenishment};
use std::collections::BTreeMap;

fn apply(s: &mut State, c: Command) -> String {
    let (next, result) = s
        .execute(&c, "test:planner")
        .expect("valid test transition");
    *s = next;
    result["entity_id"].as_str().expect("entity ID").into()
}

fn product(s: &mut State, sku: &str) {
    apply(
        s,
        Command::CreateProduct {
            serial_controlled: false,
            sku: sku.into(),
            name: format!("Synthetic {sku}"),
            category: "Test".into(),
            reorder_point: 0,
        },
    );
}

fn bin(s: &mut State, code: &str, zone: &str) {
    apply(
        s,
        Command::CreateLocation {
            code: code.into(),
            zone: zone.into(),
            kind: "storage".into(),
        },
    );
}

fn count(s: &mut State, sku: &str, lot: &str, location: &str, counted: i64) {
    apply(
        s,
        Command::CountStock {
            sku: sku.into(),
            lot: lot.into(),
            location: location.into(),
            counted,
            reason: "Synthetic count".into(),
        },
    );
}

fn warehouse() -> State {
    let mut s = State::empty(Warehouse {
        id: "test".into(),
        code: "TEST".into(),
        name: "Test".into(),
        city: "Test".into(),
        timezone: "UTC".into(),
    });
    for sku in ["SKU-A", "SKU-B", "SKU-C"] {
        product(&mut s, sku);
    }
    for (code, zone) in [("A-1", "Z1"), ("A-2", "Z1"), ("A-10", "Z1"), ("B-1", "Z2")] {
        bin(&mut s, code, zone);
    }
    s
}

/// Run each `{command}` task in order; return the final state.
fn execute_all(mut s: State, tasks: &[Value]) -> State {
    for task in tasks {
        let command: Command =
            serde_json::from_value(task["command"].clone()).expect("plan names a typed command");
        apply(&mut s, command);
    }
    s
}

fn order(s: &mut State, reference: &str, priority: &str, quantity: i64) -> String {
    let id = apply(
        s,
        Command::CreateOrder {
            reference: reference.into(),
            source_order_id: None,
            customer: "Synthetic".into(),
            destination: "Synthetic".into(),
            priority: priority.into(),
            lines: vec![LineInput {
                id: "line".into(),
                sku: "SKU-A".into(),
                quantity,
            }],
        },
    );
    apply(
        s,
        Command::Allocate {
            order_id: id.clone(),
        },
    );
    id
}

// ---------------------------------------------------------------- putaway

#[test]
fn putaway_prefers_same_lot_then_same_sku_then_empty_bins() {
    let mut s = warehouse();
    count(&mut s, "SKU-A", "L1", "A-2", 3);
    count(&mut s, "SKU-B", "L5", "A-10", 1);
    count(&mut s, "SKU-A", "L1", "RECV-01", 4);
    count(&mut s, "SKU-B", "L6", "RECV-01", 2);
    count(&mut s, "SKU-C", "L7", "RECV-01", 1);
    let plan = putaway::plan(&s, &putaway::PlanRequest::default(), &BTreeMap::new()).expect("plan");
    let tasks = plan["tasks"].as_array().expect("tasks");
    let to = |sku: &str| {
        let t = tasks
            .iter()
            .find(|t| t["command"]["sku"] == sku)
            .expect("task");
        (t["command"]["to"].clone(), t["reason"].clone())
    };
    assert_eq!(to("SKU-A"), (json!("A-2"), json!("consolidate_same_lot")));
    assert_eq!(to("SKU-B"), (json!("A-10"), json!("consolidate_same_sku")));
    assert_eq!(
        to("SKU-C"),
        (json!("A-1"), json!("empty_bin")),
        "lowest empty bin"
    );
    let after = execute_all(s, tasks);
    assert!(after.validate().is_ok());
    assert!(
        putaway::plan(&after, &putaway::PlanRequest::default(), &BTreeMap::new()).expect("replan")
            ["tasks"]
            .as_array()
            .expect("tasks")
            .is_empty()
    );
}

#[test]
fn putaway_never_reuses_one_empty_bin_for_two_skus_in_one_plan() {
    let mut s = warehouse();
    count(&mut s, "SKU-A", "L1", "RECV-01", 1);
    count(&mut s, "SKU-B", "L1", "RECV-01", 1);
    let plan = putaway::plan(&s, &putaway::PlanRequest::default(), &BTreeMap::new()).expect("plan");
    let bins: Vec<_> = plan["tasks"]
        .as_array()
        .expect("tasks")
        .iter()
        .map(|t| t["command"]["to"].clone())
        .collect();
    assert_eq!(bins, vec![json!("A-1"), json!("A-2")]);
}

#[test]
fn putaway_rejects_unknown_bins_skus_and_zones() {
    let s = warehouse();
    for request in [
        json!({"from":["A-1"]}),
        json!({"skus":["NOPE"]}),
        json!({"zone":"NOPE"}),
        json!({"surprise":true}),
    ] {
        let parsed: std::result::Result<putaway::PlanRequest, _> =
            serde_json::from_value(request.clone());
        let ok = parsed.is_ok_and(|r| putaway::plan(&s, &r, &BTreeMap::new()).is_ok());
        assert!(!ok, "{request} should be rejected");
    }
}

// ----------------------------------------------------------- batch picking

#[test]
fn batch_plan_ranks_urgent_first_and_groups_shared_bins() {
    let mut s = warehouse();
    count(&mut s, "SKU-A", "L1", "A-2", 2);
    count(&mut s, "SKU-A", "L1", "A-10", 2);
    let normal = order(&mut s, "SO-N", "normal", 2);
    let urgent = order(&mut s, "SO-U", "urgent", 2);
    let plan = batch_pick::plan(&s, &batch_pick::PlanRequest::default()).expect("plan");
    assert_eq!(plan["totes"][0]["order_id"], urgent.as_str());
    assert_eq!(plan["totes"][1]["order_id"], normal.as_str());
    let locations: Vec<_> = plan["stops"]
        .as_array()
        .expect("stops")
        .iter()
        .map(|s| s["location"].clone())
        .collect();
    assert_eq!(
        locations,
        vec![json!("A-2"), json!("A-10")],
        "natural bin order"
    );
}

#[test]
fn batch_plan_holds_blocked_orders_and_rejects_bad_requests() {
    let mut s = warehouse();
    count(&mut s, "SKU-A", "L1", "A-1", 2);
    let id = order(&mut s, "SO-B", "normal", 1);
    apply(
        &mut s,
        Command::ReportException {
            order_id: Some(id.clone()),
            category: "damage".into(),
            detail: "Synthetic blocking exception".into(),
        },
    );
    let plan = batch_pick::plan(
        &s,
        &batch_pick::PlanRequest {
            order_ids: vec![id.clone()],
            ..Default::default()
        },
    )
    .expect("plan");
    assert_eq!(plan["held_orders"][0]["reason"], "blocking_exception");
    assert_eq!(plan["pick_count"], 0);
    for request in [
        batch_pick::PlanRequest {
            order_ids: vec![id.clone(), id.clone()],
            ..Default::default()
        },
        batch_pick::PlanRequest {
            max_orders: Some(0),
            ..Default::default()
        },
        batch_pick::PlanRequest {
            max_orders: Some(51),
            ..Default::default()
        },
        batch_pick::PlanRequest {
            order_ids: vec!["missing".into()],
            ..Default::default()
        },
    ] {
        assert!(batch_pick::plan(&s, &request).is_err());
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]
    /// Whatever the order sizes and priorities, every planned pick executes,
    /// and picking the whole plan leaves nothing to pick.
    #[test]
    fn every_planned_pick_executes_and_the_batch_completes(
        orders in prop::collection::vec((1i64..=4, 0usize..3), 1..6)
    ) {
        let mut s = warehouse();
        count(&mut s, "SKU-A", "L1", "A-1", 10);
        count(&mut s, "SKU-A", "L2", "A-2", 10);
        for (i, (quantity, p)) in orders.iter().enumerate() {
            order(&mut s, &format!("SO-{i}"), ["normal", "high", "urgent"][*p], *quantity);
        }
        let plan = batch_pick::plan(&s, &batch_pick::PlanRequest::default()).expect("plan");
        let picks: Vec<Value> = plan["stops"].as_array().expect("stops").iter()
            .flat_map(|stop| stop["picks"].as_array().expect("picks").clone()).collect();
        let planned: i64 = picks.iter().map(|p| p["quantity"].as_i64().expect("quantity")).sum();
        prop_assert_eq!(planned, orders.iter().map(|o| o.0).sum::<i64>());
        let after = execute_all(s, &picks);
        prop_assert!(after.validate().is_ok());
        let again = batch_pick::plan(&after, &batch_pick::PlanRequest::default()).expect("replan");
        prop_assert_eq!(again["pick_count"].as_i64(), Some(0));
    }
}

// ------------------------------------------------------------ cycle counts

#[test]
fn cycle_counts_are_blind_and_honor_class_intervals() {
    let mut s = warehouse();
    count(&mut s, "SKU-A", "L1", "A-1", 5);
    count(&mut s, "SKU-B", "L1", "A-2", 5);
    let now = chrono::Utc::now();
    let inputs = cycle_counts::Inputs {
        picked: BTreeMap::from([("SKU-A".to_string(), 100)]),
        last_counted: BTreeMap::from([
            (
                ("SKU-A".into(), "L1".into(), "A-1".into()),
                now - chrono::Duration::days(8),
            ),
            (
                ("SKU-B".into(), "L1".into(), "A-2".into()),
                now - chrono::Duration::days(8),
            ),
        ]),
        now,
    };
    let plan =
        cycle_counts::plan(&s, &cycle_counts::PlanRequest::default(), &inputs).expect("plan");
    // SKU-A is class A (7-day interval): due. SKU-B is never picked, class C: not due.
    let tasks = plan["tasks"].as_array().expect("tasks");
    assert_eq!(tasks.len(), 1, "{plan}");
    assert_eq!(tasks[0]["sku"], "SKU-A");
    assert_eq!(tasks[0]["class"], "A");
    assert!(tasks[0].get("expected_on_hand").is_none());
    let mut command = tasks[0]["command"].clone();
    command["counted"] = json!(5);
    let command: Command = serde_json::from_value(command).expect("count command");
    apply(&mut s, command);
}

// ------------------------------------------------------------ replenishment

#[test]
fn replenishment_tasks_refill_the_face_and_execute() {
    let mut s = warehouse();
    count(&mut s, "SKU-A", "L1", "A-10", 9);
    let rules = vec![replenishment::Rule {
        sku: "SKU-A".into(),
        destination: "A-1".into(),
        minimum: 2,
        target: 5,
        source_zone: None,
    }];
    let plan = replenishment::plan(&s, &rules).expect("plan");
    let tasks = plan["tasks"].as_array().expect("tasks");
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0]["command"]["quantity"], 5);
    let after = execute_all(s, tasks);
    assert!(
        replenishment::plan(&after, &rules).expect("replan")["tasks"]
            .as_array()
            .expect("tasks")
            .is_empty()
    );
}

// ------------------------------------------------------------------ labels

#[test]
fn labels_encode_exact_values_and_refuse_unknown_records() {
    let s = warehouse();
    let bin = labels::location(&s, "A-10").expect("bin label");
    assert!(bin.starts_with("^XA^CI28") && bin.ends_with("^XZ\n"));
    assert!(bin.contains("^FDA-10^FS"));
    let product = labels::product(&s, "SKU-A").expect("product label");
    assert!(product.contains("^FDSKU-A^FS") && product.contains("Synthetic SKU-A"));
    assert!(labels::location(&s, "NOPE").is_err());
    assert!(labels::product(&s, "NOPE").is_err());
    let serial = labels::serial("SKU-A", "Unit~A", "L1", "on_hand").expect("serial label");
    assert!(
        serial.contains("^FDUnit_7EA^FS"),
        "tilde escaped, not dropped"
    );
}

#[test]
fn putaway_splits_across_bins_when_capacity_is_reached() {
    use stateset_warehouse::master_data::Capacity;
    let mut s = warehouse();
    count(&mut s, "SKU-A", "L1", "A-2", 4);
    count(&mut s, "SKU-A", "L1", "RECV-01", 5);
    let capacity = BTreeMap::from([(
        "A-2".to_string(),
        Capacity {
            max_units: 6,
            max_skus: None,
        },
    )]);
    let plan = putaway::plan(&s, &putaway::PlanRequest::default(), &capacity).expect("plan");
    let tasks = plan["tasks"].as_array().expect("tasks");
    let moves: Vec<_> = tasks
        .iter()
        .map(|t| (t["command"]["to"].clone(), t["command"]["quantity"].clone()))
        .collect();
    assert_eq!(
        moves,
        vec![(json!("A-2"), json!(2)), (json!("A-1"), json!(3))],
        "{plan}"
    );
    assert_eq!(tasks[0]["capacity_limited"], true);
    let after = execute_all(s, tasks);
    assert!(after.validate().is_ok());
}

#[test]
fn putaway_respects_distinct_sku_limits_and_full_bins() {
    use stateset_warehouse::master_data::Capacity;
    let mut s = warehouse();
    count(&mut s, "SKU-B", "L1", "A-1", 1);
    count(&mut s, "SKU-A", "L1", "RECV-01", 2);
    // Every other bin is full; A-1 allows only one SKU, so mixing is refused.
    let capacity = BTreeMap::from([
        (
            "A-1".to_string(),
            Capacity {
                max_units: 100,
                max_skus: Some(1),
            },
        ),
        (
            "A-2".to_string(),
            Capacity {
                max_units: 1,
                max_skus: None,
            },
        ),
        (
            "A-10".to_string(),
            Capacity {
                max_units: 1,
                max_skus: None,
            },
        ),
        (
            "B-1".to_string(),
            Capacity {
                max_units: 1,
                max_skus: None,
            },
        ),
    ]);
    count(&mut s, "SKU-C", "L1", "A-2", 1);
    count(&mut s, "SKU-C", "L1", "A-10", 1);
    count(&mut s, "SKU-C", "L1", "B-1", 1);
    let plan = putaway::plan(&s, &putaway::PlanRequest::default(), &capacity).expect("plan");
    let a = plan["tasks"]
        .as_array()
        .expect("tasks")
        .iter()
        .any(|t| t["command"]["sku"] == "SKU-A");
    assert!(!a, "{plan}");
    assert_eq!(plan["unplaced"][0]["sku"], "SKU-A");
    assert_eq!(plan["unplaced"][0]["quantity"], 2);
}

#[test]
fn putaway_isolates_quarantined_lots_from_sellable_bins_and_checks_exclude() {
    let mut s = warehouse();
    count(&mut s, "SKU-A", "GOOD", "A-1", 3);
    count(&mut s, "SKU-A", "BAD", "RECV-01", 2);
    apply(
        &mut s,
        Command::QuarantineLot {
            sku: "SKU-A".into(),
            lot: "BAD".into(),
            reason: "Damage hold".into(),
        },
    );
    let plan = putaway::plan(&s, &putaway::PlanRequest::default(), &BTreeMap::new()).expect("plan");
    let tasks = plan["tasks"].as_array().expect("tasks");
    assert_eq!(tasks.len(), 1);
    assert_ne!(
        tasks[0]["command"]["to"], "A-1",
        "quarantined stock must never consolidate into a sellable bin: {plan}"
    );
    assert_eq!(tasks[0]["command"]["to"], "A-2");
    assert!(putaway::plan(
        &s,
        &putaway::PlanRequest {
            exclude: vec!["NOPE".into()],
            ..Default::default()
        },
        &BTreeMap::new()
    )
    .is_err());
}

#[test]
fn batch_plan_zone_filter_and_expiry_missing_reason() {
    let mut s = warehouse();
    count(&mut s, "SKU-A", "L1", "A-1", 2);
    count(&mut s, "SKU-B", "L1", "B-1", 2);
    // Order 1 only picks from Z1 (A-1); Order 2 only picks from Z2 (B-1).
    let o1 = order(&mut s, "SO-Z1", "urgent", 1);
    let o2 = apply(
        &mut s,
        Command::CreateOrder {
            reference: "SO-Z2".into(),
            source_order_id: None,
            customer: "Synthetic".into(),
            destination: "Synthetic".into(),
            priority: "normal".into(),
            lines: vec![LineInput {
                id: "line".into(),
                sku: "SKU-B".into(),
                quantity: 1,
            }],
        },
    );
    apply(
        &mut s,
        Command::Allocate {
            order_id: o2.clone(),
        },
    );
    // Even with max_orders=1 and urgent o1 in Z1, filtering zone Z2 must pick o2 rather than wasting the slot on o1.
    let plan = batch_pick::plan(
        &s,
        &batch_pick::PlanRequest {
            zone: Some("Z2".into()),
            max_orders: Some(1),
            ..Default::default()
        },
    )
    .expect("zone plan");
    assert_eq!(plan["totes"].as_array().map(Vec::len), Some(1), "{plan}");
    assert_eq!(plan["totes"][0]["order_id"], o2);
    assert_eq!(plan["pick_count"], 1);
    assert!(batch_pick::plan(
        &s,
        &batch_pick::PlanRequest {
            zone: Some("NO-ZONE".into()),
            ..Default::default()
        }
    )
    .is_err());
    // Require expiry on SKU-A after allocation so L1 becomes expiry_missing.
    apply(
        &mut s,
        Command::SetProductExpiryPolicy {
            sku: "SKU-A".into(),
            required: true,
            reason: "Policy change".into(),
        },
    );
    let held = batch_pick::plan(
        &s,
        &batch_pick::PlanRequest {
            order_ids: vec![o1],
            ..Default::default()
        },
    )
    .expect("held plan");
    assert_eq!(held["unavailable"][0]["reason"], "expiry_missing", "{held}");
}

#[test]
fn replenishment_respects_bin_capacity_and_protects_extra_faces() {
    use stateset_warehouse::master_data::Capacity;
    use std::collections::BTreeSet;
    let mut s = warehouse();
    // Put another SKU in A-1 so total occupancy is 3; max_units=5 leaves room for only 2 units of SKU-A.
    count(&mut s, "SKU-B", "L1", "A-1", 3);
    count(&mut s, "SKU-A", "L1", "A-2", 10);
    count(&mut s, "SKU-A", "L1", "A-10", 10);
    let rules = vec![replenishment::Rule {
        sku: "SKU-A".into(),
        destination: "A-1".into(),
        minimum: 2,
        target: 6,
        source_zone: None,
    }];
    let capacity = BTreeMap::from([(
        "A-1".to_string(),
        Capacity {
            max_units: 5,
            max_skus: Some(2),
        },
    )]);
    let extra_faces = BTreeSet::from(["A-2".to_string()]);
    let plan =
        replenishment::plan_with_options(&s, &rules, &capacity, &extra_faces, chrono::Utc::now())
            .expect("plan");
    let tasks = plan["tasks"].as_array().expect("tasks");
    assert_eq!(tasks.len(), 1, "{plan}");
    assert_eq!(
        tasks[0]["command"]["from"], "A-10",
        "A-2 is protected as an extra pick face"
    );
    assert_eq!(
        tasks[0]["command"]["quantity"], 2,
        "capped by remaining bin capacity"
    );
    assert_eq!(tasks[0]["capacity_limited"], true);
    assert_eq!(plan["shortages"][0]["unfilled"], 4);
}

#[test]
fn cycle_counts_filter_by_zone_and_sort_by_natural_walk_order() {
    let mut s = warehouse();
    count(&mut s, "SKU-A", "L1", "A-10", 5);
    count(&mut s, "SKU-A", "L1", "A-2", 5);
    count(&mut s, "SKU-A", "L1", "B-1", 5);
    let now = chrono::Utc::now();
    let inputs = cycle_counts::Inputs {
        picked: BTreeMap::from([("SKU-A".to_string(), 100)]),
        last_counted: BTreeMap::new(),
        now,
    };
    let plan = cycle_counts::plan(
        &s,
        &cycle_counts::PlanRequest {
            zone: Some("Z1".into()),
            ..Default::default()
        },
        &inputs,
    )
    .expect("zone count plan");
    let locs: Vec<_> = plan["tasks"]
        .as_array()
        .expect("tasks")
        .iter()
        .map(|t| t["location"].clone())
        .collect();
    assert_eq!(locs, vec![json!("A-2"), json!("A-10")], "{plan}");
    assert!(cycle_counts::plan(
        &s,
        &cycle_counts::PlanRequest {
            zone: Some("NO-ZONE".into()),
            ..Default::default()
        },
        &inputs
    )
    .is_err());
}

#[test]
fn serpentine_pick_sequence_controls_batch_putaway_and_cycle_count_order() {
    let mut s = warehouse();
    for (code, seq) in [("A-10", 1), ("A-2", 2), ("A-1", 3)] {
        apply(
            &mut s,
            Command::UpdateLocation {
                code: code.into(),
                zone: "Z1".into(),
                pick_sequence: Some(seq),
                max_weight_grams: None,
                max_volume_cm3: None,
                inactive: false,
            },
        );
    }
    // Empty bin putaway chooses A-10 first because pick_sequence=1 precedes A-2 and A-1.
    count(&mut s, "SKU-C", "L1", "RECV-01", 2);
    let put = putaway::plan(&s, &putaway::PlanRequest::default(), &BTreeMap::new()).expect("plan");
    assert_eq!(put["tasks"][0]["command"]["to"], "A-10", "{put}");

    // Batch picking and cycle counts visit A-10 before A-2.
    count(&mut s, "SKU-A", "L1", "A-2", 2);
    count(&mut s, "SKU-A", "L1", "A-10", 2);
    order(&mut s, "SO-SEQ", "normal", 4);
    let batch = batch_pick::plan(&s, &batch_pick::PlanRequest::default()).expect("batch");
    let stops: Vec<_> = batch["stops"]
        .as_array()
        .expect("stops")
        .iter()
        .map(|st| st["location"].clone())
        .collect();
    assert_eq!(stops, vec![json!("A-10"), json!("A-2")], "{batch}");

    let inputs = cycle_counts::Inputs {
        picked: BTreeMap::from([("SKU-A".to_string(), 100)]),
        last_counted: BTreeMap::new(),
        now: chrono::Utc::now(),
    };
    let cc = cycle_counts::plan(
        &s,
        &cycle_counts::PlanRequest {
            zone: Some("Z1".into()),
            ..Default::default()
        },
        &inputs,
    )
    .expect("cc");
    let cc_locs: Vec<_> = cc["tasks"]
        .as_array()
        .expect("tasks")
        .iter()
        .map(|t| t["location"].clone())
        .collect();
    assert_eq!(cc_locs, vec![json!("A-10"), json!("A-2")], "{cc}");
}

#[test]
fn weight_and_volume_limits_bound_putaway_and_replenishment() {
    let mut s = warehouse();
    apply(
        &mut s,
        Command::UpdateProduct {
            sku: "SKU-A".into(),
            name: "Heavy Cube".into(),
            category: "Test".into(),
            reorder_point: 0,
            weight_grams: Some(1_000),
            length_mm: Some(100),
            width_mm: Some(100),
            height_mm: Some(100), // 1000 cm^3 per unit
            min_shelf_life_days: None,
            inactive: false,
        },
    );
    apply(
        &mut s,
        Command::UpdateLocation {
            code: "A-1".into(),
            zone: "Z1".into(),
            pick_sequence: Some(1),
            max_weight_grams: Some(2_500), // fits at most 2 units
            max_volume_cm3: None,
            inactive: false,
        },
    );
    apply(
        &mut s,
        Command::UpdateLocation {
            code: "A-2".into(),
            zone: "Z1".into(),
            pick_sequence: Some(2),
            max_weight_grams: None,
            max_volume_cm3: Some(3_000), // fits at most 3 units
            inactive: false,
        },
    );
    count(&mut s, "SKU-A", "L1", "RECV-01", 5);
    let plan = putaway::plan(
        &s,
        &putaway::PlanRequest {
            exclude: vec!["A-10".into(), "B-1".into()],
            ..Default::default()
        },
        &BTreeMap::new(),
    )
    .expect("plan");
    let tasks = plan["tasks"].as_array().expect("tasks");
    assert_eq!(tasks.len(), 2, "{plan}");
    assert_eq!(tasks[0]["command"]["to"], "A-1");
    assert_eq!(tasks[0]["command"]["quantity"], 2);
    assert_eq!(tasks[1]["command"]["to"], "A-2");
    assert_eq!(tasks[1]["command"]["quantity"], 3);
    let after = execute_all(s, tasks);
    assert!(after.validate().is_ok());

    // Replenishment into A-1 is also bounded by max_weight_grams (already at 2000g of 2500g).
    let mut s2 = after;
    count(&mut s2, "SKU-A", "L1", "A-10", 10);
    count(&mut s2, "SKU-A", "L1", "A-1", 1); // 1000g used -> 1500g free -> at most 1 unit fits
    let rules = vec![replenishment::Rule {
        sku: "SKU-A".into(),
        destination: "A-1".into(),
        minimum: 2,
        target: 5,
        source_zone: None,
    }];
    let rep = replenishment::plan(&s2, &rules).expect("rep");
    assert_eq!(rep["tasks"][0]["command"]["quantity"], 1, "{rep}");
    assert_eq!(rep["tasks"][0]["capacity_limited"], true);
}

#[test]
fn master_data_deactivation_guards_and_min_shelf_life_allocation() {
    let mut s = warehouse();
    count(&mut s, "SKU-A", "L1", "A-1", 2);
    // Cannot deactivate SKU or location with on-hand stock.
    assert!(s
        .execute(
            &Command::UpdateProduct {
                sku: "SKU-A".into(),
                name: "SKU-A".into(),
                category: "Test".into(),
                reorder_point: 0,
                weight_grams: None,
                length_mm: None,
                width_mm: None,
                height_mm: None,
                min_shelf_life_days: None,
                inactive: true,
            },
            "test:admin"
        )
        .is_err());
    assert!(s
        .execute(
            &Command::UpdateLocation {
                code: "A-1".into(),
                zone: "Z1".into(),
                pick_sequence: None,
                max_weight_grams: None,
                max_volume_cm3: None,
                inactive: true,
            },
            "test:admin"
        )
        .is_err());
    assert!(s
        .execute(
            &Command::UpdateLocation {
                code: "STAGE-01".into(),
                zone: "Outbound".into(),
                pick_sequence: None,
                max_weight_grams: None,
                max_volume_cm3: None,
                inactive: true,
            },
            "test:admin"
        )
        .is_err());

    // Zero stock -> deactivation succeeds, and new receipts/moves are refused.
    count(&mut s, "SKU-A", "L1", "A-1", 0);
    apply(
        &mut s,
        Command::UpdateProduct {
            sku: "SKU-A".into(),
            name: "SKU-A".into(),
            category: "Test".into(),
            reorder_point: 0,
            weight_grams: None,
            length_mm: None,
            width_mm: None,
            height_mm: None,
            min_shelf_life_days: None,
            inactive: true,
        },
    );
    apply(
        &mut s,
        Command::UpdateLocation {
            code: "A-1".into(),
            zone: "Z1".into(),
            pick_sequence: None,
            max_weight_grams: None,
            max_volume_cm3: None,
            inactive: true,
        },
    );
    assert!(s
        .execute(
            &Command::CreateOrder {
                reference: "SO-INACT".into(),
                source_order_id: None,
                customer: "C".into(),
                destination: "D".into(),
                priority: "normal".into(),
                lines: vec![LineInput {
                    id: "l1".into(),
                    sku: "SKU-A".into(),
                    quantity: 1,
                }],
            },
            "test:op"
        )
        .is_err());
    count(&mut s, "SKU-B", "L1", "A-2", 5);
    assert!(s
        .execute(
            &Command::MoveStock {
                sku: "SKU-B".into(),
                lot: "L1".into(),
                from: "A-2".into(),
                to: "A-1".into(),
                quantity: 1,
            },
            "test:op"
        )
        .is_err());

    // Minimum remaining shelf-life filters out expiring lots during allocation.
    apply(
        &mut s,
        Command::UpdateProduct {
            sku: "SKU-B".into(),
            name: "Perishable".into(),
            category: "Food".into(),
            reorder_point: 0,
            weight_grams: None,
            length_mm: None,
            width_mm: None,
            height_mm: None,
            min_shelf_life_days: Some(30),
            inactive: false,
        },
    );
    let soon = (chrono::Utc::now() + chrono::Duration::days(10))
        .format("%Y-%m-%dT00:00:00Z")
        .to_string();
    let far = (chrono::Utc::now() + chrono::Duration::days(60))
        .format("%Y-%m-%dT00:00:00Z")
        .to_string();
    count(&mut s, "SKU-B", "SHORT", "A-2", 5);
    count(&mut s, "SKU-B", "LONG", "A-10", 5);
    apply(
        &mut s,
        Command::RecordLotExpiry {
            sku: "SKU-B".into(),
            lot: "SHORT".into(),
            expires_at: soon,
            reason: "Label".into(),
        },
    );
    apply(
        &mut s,
        Command::RecordLotExpiry {
            sku: "SKU-B".into(),
            lot: "LONG".into(),
            expires_at: far,
            reason: "Label".into(),
        },
    );
    let oid = apply(
        &mut s,
        Command::CreateOrder {
            reference: "SO-SHELF".into(),
            source_order_id: None,
            customer: "C".into(),
            destination: "D".into(),
            priority: "normal".into(),
            lines: vec![LineInput {
                id: "l1".into(),
                sku: "SKU-B".into(),
                quantity: 3,
            }],
        },
    );
    apply(
        &mut s,
        Command::Allocate {
            order_id: oid.clone(),
        },
    );
    let allocated_lots: Vec<&str> = s
        .orders
        .iter()
        .find(|o| o.id == oid)
        .expect("order")
        .allocations
        .iter()
        .map(|a| a.lot.as_str())
        .collect();
    assert_eq!(
        allocated_lots,
        vec!["LONG"],
        "SHORT lot below 30-day min_shelf_life_days must be skipped"
    );
}
