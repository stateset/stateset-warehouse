//! Putaway, batch picking, cycle counts, saved replenishment, ZPL labels and
//! carrier labels through real HTTP routes and PostgreSQL. Every planned task
//! is executed as the ordinary journaled command it names, proving the plans
//! produce commands the server accepts. All data is synthetic.
use axum::{
    body::Body,
    http::{Request, StatusCode},
    Router,
};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use stateset_warehouse::{
    api::{self, App},
    domain,
    integrations::Connections,
    store::{Identity, Store},
};
use std::sync::Arc;
use tower::ServiceExt;

const W: &str = "wh-main";

struct Fixture {
    app: Router,
    store: Store,
    tenant: String,
}

impl Fixture {
    async fn new() -> Self {
        let url = std::env::var("WMS_TEST_DATABASE_URL").expect("isolated PostgreSQL test URL");
        assert!(url.contains("test"));
        let store = Store::connect(&url).await.expect("current migrations");
        let tenant = format!("planning-{}", domain::id());
        store.provision(&tenant, false).await.expect("tenant");
        let credentials = ["admin", "operator", "viewer"]
            .map(|role| {
                (
                    format!("synthetic-{role}-key-0000000000000000"),
                    Identity {
                        tenant: tenant.clone(),
                        actor: format!("synthetic:{role}"),
                        role: role.into(),
                    },
                )
            })
            .to_vec();
        let app = api::router(App {
            store: store.clone(),
            credentials: Arc::new(credentials),
            demo: false,
            connections: Connections::default(),
        });
        Self { app, store, tenant }
    }

    async fn call(
        &self,
        role: &str,
        method: &str,
        uri: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let request = Request::builder()
            .method(method)
            .uri(uri)
            .header(
                "authorization",
                format!("Bearer synthetic-{role}-key-0000000000000000"),
            )
            .header("content-type", "application/json")
            .body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))
            .expect("request");
        let response = self.app.clone().oneshot(request).await.expect("response");
        let status = response.status();
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("body")
            .to_bytes();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn version(&self) -> i64 {
        self.store
            .state(&self.tenant, W)
            .await
            .expect("state")
            .version
    }

    /// Execute a canonical command, with the plan's reviewed resource versions
    /// when given, otherwise the current warehouse version.
    async fn command(&self, command: Value, resource_versions: Option<Value>) -> Value {
        let mut request = json!({
            "request_id": domain::id(),
            "expected_version": self.version().await,
            "command": command,
        });
        if let Some(versions) = resource_versions.filter(|v| !v.is_null()) {
            request["resource_versions"] = versions;
        }
        let (status, body) = self
            .call(
                "admin",
                "POST",
                &format!("/v1/warehouses/{W}/commands"),
                Some(request),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    }

    async fn setup(&self) {
        for sku in ["SKU-A", "SKU-B"] {
            self.command(json!({"type":"create_product","sku":sku,"name":format!("Synthetic {sku}"),"category":"Synthetic","reorder_point":0}), None).await;
        }
        for (code, zone) in [("S-1", "Z1"), ("S-2", "Z1"), ("S-10", "Z1"), ("S-20", "Z2")] {
            self.command(
                json!({"type":"create_location","code":code,"zone":zone,"kind":"storage"}),
                None,
            )
            .await;
        }
        self.command(json!({"type":"count_stock","sku":"SKU-A","lot":"L1","location":"S-2","counted":4,"reason":"Synthetic opening"}), None).await;
        self.command(json!({"type":"count_stock","sku":"SKU-A","lot":"L1","location":"RECV-01","counted":5,"reason":"Synthetic arrival"}), None).await;
        self.command(json!({"type":"count_stock","sku":"SKU-B","lot":"L9","location":"RECV-01","counted":3,"reason":"Synthetic arrival"}), None).await;
    }

    async fn proof(&self) {
        let (status, report) = self
            .call(
                "admin",
                "GET",
                &format!("/v1/warehouses/{W}/reconciliation"),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(report["ok"], true, "{report}");
    }
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL"]
async fn putaway_plan_consolidates_by_lot_then_zone_and_its_moves_commit() {
    let f = Fixture::new().await;
    f.setup().await;
    let (status, plan) = f
        .call(
            "operator",
            "POST",
            &format!("/v1/warehouses/{W}/putaway/plan"),
            Some(json!({"zone":"Z2"})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{plan}");
    let tasks = plan["tasks"].as_array().expect("tasks");
    assert_eq!(tasks.len(), 2, "{plan}");
    let a = tasks
        .iter()
        .find(|t| t["command"]["sku"] == "SKU-A")
        .expect("SKU-A task");
    assert_eq!(a["command"]["to"], "S-2", "same SKU and lot already there");
    assert_eq!(a["reason"], "consolidate_same_lot");
    assert_eq!(a["command"]["quantity"], 5);
    let b = tasks
        .iter()
        .find(|t| t["command"]["sku"] == "SKU-B")
        .expect("SKU-B task");
    assert_eq!(
        b["command"]["to"], "S-20",
        "requested zone wins for a new SKU"
    );
    assert_eq!(b["reason"], "empty_bin_in_requested_zone");
    // With every empty bin excluded, SKU-B either shares the least mixed
    // bin or, when mixing is disallowed, stays unplaced.
    let only_mixed = json!({"skus":["SKU-B"],"exclude":["S-1","S-10","S-20"]});
    let (_, mixed) = f
        .call(
            "operator",
            "POST",
            &format!("/v1/warehouses/{W}/putaway/plan"),
            Some(only_mixed.clone()),
        )
        .await;
    assert_eq!(mixed["tasks"][0]["command"]["to"], "S-2", "{mixed}");
    assert_eq!(mixed["tasks"][0]["reason"], "mixed_sku_bin");
    let mut strict = only_mixed;
    strict["allow_mixed"] = json!(false);
    let (_, strict) = f
        .call(
            "operator",
            "POST",
            &format!("/v1/warehouses/{W}/putaway/plan"),
            Some(strict),
        )
        .await;
    assert_eq!(strict["tasks"], json!([]), "{strict}");
    assert_eq!(strict["unplaced"][0]["sku"], "SKU-B");
    // Viewers cannot plan physical work.
    let (status, _) = f
        .call(
            "viewer",
            "POST",
            &format!("/v1/warehouses/{W}/putaway/plan"),
            Some(json!({})),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    for task in tasks {
        f.command(
            task["command"].clone(),
            Some(task["resource_versions"].clone()),
        )
        .await;
    }
    let (_, after) = f
        .call(
            "operator",
            "POST",
            &format!("/v1/warehouses/{W}/putaway/plan"),
            Some(json!({})),
        )
        .await;
    assert_eq!(after["tasks"], json!([]), "receiving is empty: {after}");
    f.proof().await;
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL"]
async fn batch_pick_plan_groups_orders_by_bin_and_every_pick_commits() {
    let f = Fixture::new().await;
    f.setup().await;
    let mut orders = vec![];
    for (i, priority) in ["normal", "urgent"].iter().enumerate() {
        let created = f
            .command(
                json!({"type":"create_order","reference":format!("SO-{i}"),"source_order_id":null,
            "customer":"Synthetic customer","destination":"1 Synthetic Way","priority":priority,
            "lines":[{"id":"line-a","sku":"SKU-A","quantity":2}]}),
                None,
            )
            .await;
        let id = created["result"]["entity_id"]
            .as_str()
            .expect("order")
            .to_string();
        f.command(json!({"type":"allocate","order_id":id}), None)
            .await;
        orders.push(id);
    }
    // Default selection ranks urgent first.
    let (status, plan) = f
        .call(
            "operator",
            "POST",
            &format!("/v1/warehouses/{W}/picking/batch-plan"),
            Some(json!({})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{plan}");
    assert_eq!(
        plan["totes"][0]["order_id"], orders[1],
        "urgent order gets tote 1"
    );
    assert_eq!(plan["pick_count"], 2);
    // Both orders draw from the same bin, so they share one stop.
    let stops = plan["stops"].as_array().expect("stops");
    assert_eq!(stops.len(), 1, "{plan}");
    assert_eq!(stops[0]["total"], 4);
    for pick in stops[0]["picks"].as_array().expect("picks") {
        // Picks at one stop advance the same resource version, so each
        // later pick is sent against the refreshed warehouse version.
        f.command(pick["command"].clone(), None).await;
    }
    let (_, after) = f
        .call(
            "operator",
            "POST",
            &format!("/v1/warehouses/{W}/picking/batch-plan"),
            Some(json!({"order_ids":orders})),
        )
        .await;
    assert_eq!(after["pick_count"], 0);
    assert_eq!(
        after["held_orders"].as_array().map(Vec::len),
        Some(2),
        "{after}"
    );
    f.proof().await;
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL"]
async fn cycle_count_plan_is_blind_and_lists_uncounted_bins_first() {
    let f = Fixture::new().await;
    f.setup().await;
    f.command(
        json!({"type":"move_stock","sku":"SKU-A","lot":"L1","from":"S-2","to":"S-1","quantity":1}),
        None,
    )
    .await;
    let (status, plan) = f
        .call(
            "operator",
            "POST",
            &format!("/v1/warehouses/{W}/counts/plan"),
            Some(json!({})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{plan}");
    let tasks = plan["tasks"].as_array().expect("tasks");
    // S-1 was never counted; the other bins were counted moments ago.
    assert_eq!(tasks.len(), 1, "{plan}");
    assert_eq!(tasks[0]["location"], "S-1");
    assert!(tasks[0]["last_counted_at"].is_null());
    assert!(
        tasks[0].get("expected_on_hand").is_none(),
        "blind by default"
    );
    let (_, open) = f
        .call(
            "operator",
            "POST",
            &format!("/v1/warehouses/{W}/counts/plan"),
            Some(json!({"blind":false})),
        )
        .await;
    assert_eq!(open["tasks"][0]["expected_on_hand"], 1);
    let (status, _) = f
        .call(
            "operator",
            "POST",
            &format!("/v1/warehouses/{W}/counts/plan"),
            Some(json!({"interval_days":[30,7,90]})),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let mut command = tasks[0]["command"].clone();
    command["counted"] = json!(1);
    f.command(command, None).await;
    let (_, after) = f
        .call(
            "operator",
            "POST",
            &format!("/v1/warehouses/{W}/counts/plan"),
            Some(json!({})),
        )
        .await;
    assert_eq!(after["tasks"], json!([]), "{after}");
    f.proof().await;
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL"]
async fn saved_replenishment_rules_are_admin_only_audited_and_drive_due_work() {
    let f = Fixture::new().await;
    f.setup().await;
    let uri = format!("/v1/warehouses/{W}/replenishment/rules");
    let rules = json!({"rules":[{"sku":"SKU-A","destination":"S-1","minimum":2,"target":3,"source_zone":null}]});
    let (status, _) = f.call("operator", "PUT", &uri, Some(rules.clone())).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, body) = f.call("admin", "PUT", &uri, Some(rules)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (_, saved) = f.call("viewer", "GET", &uri, None).await;
    assert_eq!(saved["rules"][0]["target"], 3);
    let audits: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM wms_admin_audit WHERE tenant=$1 AND action='replenishment.rules'",
    )
    .bind(&f.tenant)
    .fetch_one(&f.store.pool)
    .await
    .expect("audit");
    assert_eq!(audits, 1);
    let (status, due) = f
        .call(
            "operator",
            "GET",
            &format!("/v1/warehouses/{W}/replenishment/due"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{due}");
    let task = &due["tasks"][0];
    assert_eq!(task["command"]["to"], "S-1");
    assert_eq!(task["command"]["quantity"], 3);
    f.command(
        task["command"].clone(),
        Some(task["resource_versions"].clone()),
    )
    .await;
    let (_, after) = f
        .call(
            "operator",
            "GET",
            &format!("/v1/warehouses/{W}/replenishment/due"),
            None,
        )
        .await;
    assert_eq!(after["tasks"], json!([]), "{after}");
    let (status, _) = f
        .call("admin", "PUT", &uri, Some(json!({"rules":[{"sku":"NOPE","destination":"S-1","minimum":1,"target":1,"source_zone":null}]})))
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (_, cleared) = f
        .call("admin", "PUT", &uri, Some(json!({"rules":[]})))
        .await;
    assert_eq!(cleared["rules"], 0);
    f.proof().await;
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL"]
async fn labels_and_carrier_labels_cover_bins_packages_and_their_lifecycle() {
    let f = Fixture::new().await;
    f.setup().await;
    let created = f
        .command(
            json!({"type":"create_order","reference":"SO-LABEL","source_order_id":null,
        "customer":"Synthetic customer","destination":"1 Synthetic Way","priority":"normal",
        "lines":[{"id":"line-a","sku":"SKU-A","quantity":1}]}),
            None,
        )
        .await;
    let order = created["result"]["entity_id"]
        .as_str()
        .expect("order")
        .to_string();
    f.command(json!({"type":"allocate_available","order_id":order}), None)
        .await;
    let state = f.store.state(&f.tenant, W).await.expect("state");
    let allocation = state
        .orders
        .iter()
        .find(|o| o.id == order)
        .expect("order")
        .allocations[0]
        .clone();
    f.command(json!({"type":"pick","order_id":order,"line_id":"line-a","location":allocation.location,"lot":allocation.lot,"quantity":1}), None).await;
    let packed = f.command(json!({"type":"pack_shipment","order_id":order,"reference":"CARTON-1",
        "lines":[{"line_id":"line-a","location":allocation.location,"lot":allocation.lot,"quantity":1}]}), None).await;
    let package = packed["result"]["entity_id"]
        .as_str()
        .expect("package")
        .to_string();

    let labels = format!("/v1/warehouses/{W}/labels");
    let (status, printed) = f
        .call("viewer", "POST", &labels, Some(json!({"labels":[{"kind":"location","code":"S-1"},{"kind":"product","sku":"SKU-A"},{"kind":"package","id":package}]})))
        .await;
    assert_eq!(status, StatusCode::OK, "{printed}");
    let zpl = printed["zpl"].as_str().expect("zpl");
    assert_eq!(zpl.matches("^XA").count(), 3);
    assert!(
        zpl.contains("^FDS-1^FS")
            && zpl.contains("^FDSKU-A^FS")
            && zpl.contains(&format!("^FD{package}^FS"))
    );
    assert!(zpl.contains("Synthetic customer"));
    let (status, _) = f
        .call(
            "viewer",
            "POST",
            &labels,
            Some(json!({"labels":[{"kind":"location","code":"NOPE"}]})),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = f
        .call("viewer", "POST", &labels, Some(json!({"labels":[]})))
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    let carrier = format!("/v1/warehouses/{W}/packages/{package}/carrier-labels");
    let label = json!({"carrier":"Synthetic Parcel","service":"Ground","tracking_number":"SYN123456789",
        "rate":{"amount":"12.34","currency":"USD"},"carton":{"weight_grams":850,"length_mm":300,"width_mm":200,"height_mm":100},
        "label":{"format":"zpl","data":"^XA^FO50,50^FDSYN123456789^FS^XZ"}});
    let (status, _) = f
        .call("viewer", "POST", &carrier, Some(label.clone()))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, recorded) = f
        .call("operator", "POST", &carrier, Some(label.clone()))
        .await;
    assert_eq!(status, StatusCode::OK, "{recorded}");
    assert_eq!(recorded["rate"]["amount"], "12.34");
    let (status, _) = f
        .call("operator", "POST", &carrier, Some(label.clone()))
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "one active label per package");
    let (_, printed) = f
        .call(
            "viewer",
            "POST",
            &labels,
            Some(json!({"labels":[{"kind":"carrier_label","package_id":package}]})),
        )
        .await;
    assert!(printed["zpl"]
        .as_str()
        .expect("zpl")
        .starts_with("^XA^FO50,50^FDSYN123456789"));
    let id = recorded["id"].as_str().expect("label id");
    let (status, voided) = f
        .call(
            "operator",
            "POST",
            &format!("{carrier}/{id}/void"),
            Some(json!({"reason":"Synthetic reprint"})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{voided}");
    assert_eq!(voided["voided"]["reason"], "Synthetic reprint");
    let (status, _) = f
        .call(
            "operator",
            "POST",
            &format!("{carrier}/{id}/void"),
            Some(json!({"reason":"Again"})),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (status, _) = f
        .call("operator", "POST", &carrier, Some(label.clone()))
        .await;
    assert_eq!(status, StatusCode::OK, "replacement after void");
    // Labels are immutable apart from one void, even for raw SQL.
    let update =
        sqlx::query("UPDATE wms_carrier_labels SET tracking_number='FORGED' WHERE tenant=$1")
            .bind(&f.tenant)
            .execute(&f.store.pool)
            .await;
    assert!(update.is_err());
    // After handoff no new label can be attached.
    f.command(json!({"type":"handoff_shipment","shipment_id":package,"carrier":"Synthetic Parcel","handoff_reference":"SYN123456789"}), None).await;
    let (_, listed) = f.call("viewer", "GET", &carrier, None).await;
    assert_eq!(listed["labels"].as_array().map(Vec::len), Some(2));
    let active = listed["labels"]
        .as_array()
        .expect("labels")
        .iter()
        .find(|l| l["voided"].is_null())
        .expect("active")
        .clone();
    let (status, _) = f
        .call(
            "operator",
            "POST",
            &format!("{carrier}/{}/void", active["id"].as_str().expect("id")),
            Some(json!({"reason":"After handoff"})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "voiding stays possible for records");
    let (status, _) = f.call("operator", "POST", &carrier, Some(label)).await;
    assert_eq!(status, StatusCode::CONFLICT, "package already handed off");
    f.proof().await;
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL"]
async fn gtins_scans_and_bin_capacity_are_reviewed_and_drive_putaway() {
    let f = Fixture::new().await;
    f.setup().await;
    let gtins = format!("/v1/warehouses/{W}/products/SKU-A/gtins");
    let (status, _) = f
        .call(
            "operator",
            "PUT",
            &gtins,
            Some(json!({"gtins":["9506000134352"]})),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, saved) = f
        .call(
            "admin",
            "PUT",
            &gtins,
            Some(json!({"gtins":["9506000134352"]})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    assert_eq!(
        saved["gtins"],
        json!(["09506000134352"]),
        "normalized to GTIN-14"
    );
    let (status, _) = f
        .call(
            "admin",
            "PUT",
            &format!("/v1/warehouses/{W}/products/SKU-B/gtins"),
            Some(json!({"gtins":["09506000134352"]})),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "one product per GTIN");
    let (status, _) = f
        .call(
            "admin",
            "PUT",
            &gtins,
            Some(json!({"gtins":["9506000134353"]})),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "bad check digit");

    let parse = format!("/v1/warehouses/{W}/scans/parse");
    let scan = "]C1010950600013435217261231\u{1d}10L1";
    let (status, parsed) = f
        .call("viewer", "POST", &parse, Some(json!({"data": scan})))
        .await;
    assert_eq!(status, StatusCode::OK, "{parsed}");
    assert_eq!(parsed["sku"], "SKU-A");
    assert_eq!(parsed["lot"], "L1");
    assert_eq!(parsed["expiry_date"], "2026-12-31");
    let (_, unknown) = f
        .call(
            "viewer",
            "POST",
            &parse,
            Some(json!({"data":"(01)00012345678905(10)X"})),
        )
        .await;
    assert!(
        unknown["sku"].is_null(),
        "an unreviewed GTIN identifies nothing"
    );
    let (status, _) = f
        .call(
            "viewer",
            "POST",
            &parse,
            Some(json!({"data":"(01)00012345678906"})),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // S-2 holds 4 units of SKU-A L1; a 6-unit limit leaves room for 2 of
    // the 5 waiting in receiving, so the rest goes to an empty bin.
    let (status, _) = f
        .call(
            "operator",
            "PUT",
            &format!("/v1/warehouses/{W}/locations/S-2/capacity"),
            Some(json!({"max_units":6})),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = f
        .call(
            "admin",
            "PUT",
            &format!("/v1/warehouses/{W}/locations/S-2/capacity"),
            Some(json!({"max_units":6})),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let (_, bins) = f
        .call(
            "viewer",
            "GET",
            &format!("/v1/warehouses/{W}/capacity"),
            None,
        )
        .await;
    assert_eq!(bins["bins"][0]["max_units"], 6);
    let (_, plan) = f
        .call(
            "operator",
            "POST",
            &format!("/v1/warehouses/{W}/putaway/plan"),
            Some(json!({"skus":["SKU-A"]})),
        )
        .await;
    let tasks = plan["tasks"].as_array().expect("tasks");
    assert_eq!(tasks[0]["command"]["to"], "S-2", "{plan}");
    assert_eq!(tasks[0]["command"]["quantity"], 2);
    assert_eq!(tasks[1]["command"]["quantity"], 3);
    for task in tasks {
        f.command(task["command"].clone(), None).await;
    }
    let audits: i64 = sqlx::query_scalar("SELECT count(*) FROM wms_admin_audit WHERE tenant=$1 AND action IN('product.gtins','location.capacity')")
        .bind(&f.tenant).fetch_one(&f.store.pool).await.expect("audit");
    assert_eq!(audits, 2);
    f.proof().await;
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL"]
async fn reallocation_sql_lot_guard_ai02_scan_and_direct_order_package_labels() {
    let f = Fixture::new().await;
    f.setup().await;
    // 1. Unknown warehouse returns 404 on master-data/scan endpoints, and AI (02) + AI (15) parse cleanly.
    let (status, _) = f
        .call("viewer", "GET", "/v1/warehouses/wh-missing/capacity", None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = f
        .call(
            "admin",
            "PUT",
            &format!("/v1/warehouses/{W}/products/SKU-A/gtins"),
            Some(json!({"gtins":["09506000134352"]})),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let (status, parsed) = f
        .call(
            "viewer",
            "POST",
            &format!("/v1/warehouses/{W}/scans/parse"),
            Some(json!({"data":"(02)09506000134352(15)270115(10)L1"})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{parsed}");
    assert_eq!(parsed["sku"], "SKU-A");
    assert_eq!(parsed["best_before_date"], "2027-01-15");

    // 2. Allocate SKU-A L1 (qty 4), release unpicked (released=4), quarantine L1,
    //    then verify SQL trigger blocks net active quantity increase even when NEW.quantity <= OLD.quantity.
    let order_id = f
        .command(
            json!({"type":"create_order","reference":"SO-LOT-GUARD","customer":"Guard Customer","destination":"42 Vault Way","priority":"high","lines":[{"id":"l1","sku":"SKU-A","quantity":4}]}),
            None,
        )
        .await["result"]["entity_id"]
        .as_str()
        .expect("order")
        .to_string();
    f.command(
        json!({"type":"allocate_available","order_id":order_id}),
        None,
    )
    .await;
    f.command(
        json!({"type":"release_unpicked","order_id":order_id,"reason":"Rebalance"}),
        None,
    )
    .await;
    let hold_id = f
        .command(
            json!({"type":"quarantine_lot","sku":"SKU-A","lot":"L1","reason":"QA hold"}),
            None,
        )
        .await["result"]["entity_id"]
        .as_str()
        .expect("hold")
        .to_string();
    // Direct SQL attempt matching AllocateAvailable's net-increase shape (quantity stays 4, released drops from 4 to 2) must fail!
    let raw_bypass = sqlx::query(
        "UPDATE wms_allocations SET quantity=2, released=0 WHERE tenant=$1 AND warehouse_id=$2 AND order_id=$3",
    )
    .bind(&f.tenant)
    .bind(W)
    .bind(&order_id)
    .execute(&f.store.pool)
    .await;
    assert!(
        raw_bypass.is_err(),
        "migration 039 must reject net active allocation increases on quarantined lots even when quantity decreases"
    );
    // Releasing the hold allows AllocateAvailable to succeed and records a lot decision via wms_lot_targets.
    f.command(
        json!({"type":"release_lot_hold","hold_id":hold_id,"reason":"QA passed"}),
        None,
    )
    .await;
    f.command(
        json!({"type":"allocate_available","order_id":order_id}),
        None,
    )
    .await;
    let version = f.version().await;
    let decisions: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM wms_lot_decisions WHERE tenant=$1 AND warehouse_id=$2 AND version=$3 AND kind='allocation' AND sku='SKU-A' AND lot='L1'",
    )
    .bind(&f.tenant)
    .bind(W)
    .bind(version)
    .fetch_one(&f.store.pool)
    .await
    .expect("decision count");
    assert_eq!(
        decisions, 1,
        "re-allocation must record a lot eligibility decision"
    );

    // 3. Unknown SKU on serial label returns 404.
    let (status, _) = f
        .call(
            "viewer",
            "POST",
            &format!("/v1/warehouses/{W}/labels"),
            Some(json!({"labels":[{"kind":"serial","sku":"NOPE","serial":"SN-1"}]})),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // 4. Lightweight summary & only_failures reconciliation filtering.
    let (status, summary) = f
        .call(
            "viewer",
            "GET",
            &format!("/v1/warehouses/{W}/summary"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{summary}");
    assert_eq!(summary["schema_version"], 1);
    assert_eq!(summary["counts"]["products"], 2);
    assert!(summary["counts"]["open_orders"].as_i64().unwrap_or(0) >= 1);

    let (status, filtered) = f
        .call(
            "viewer",
            "GET",
            &format!("/v1/warehouses/{W}/reconciliation?only_failures=true"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{filtered}");
    assert_eq!(filtered["ok"], true);
    assert_eq!(filtered["only_failures"], true);
    assert_eq!(filtered["rows"].as_array().map(Vec::len), Some(0));
    assert!(filtered["checked_counts"]["rows"].as_i64().unwrap_or(0) >= 1);

    // 5. Scoped resource_versions fencing works on ReleaseUnpicked & CancelReceipt across unrelated writes.
    let state_before = f.store.state(&f.tenant, W).await.expect("state");
    let release_cmd = domain::Command::ReleaseUnpicked {
        order_id: order_id.clone(),
        reason: "Scoped release".into(),
    };
    let release_rv =
        stateset_warehouse::concurrency::reviewed_versions(&state_before, &release_cmd)
            .expect("reviewed")
            .expect("scoped release_unpicked");
    // Unrelated catalog write bumps warehouse version without touching order_id or SKU-A stock.
    f.command(
        json!({"type":"create_product","sku":"SKU-UNRELATED","name":"Other","category":"Test","reorder_point":0,"serial_controlled":false}),
        None,
    )
    .await;
    let (status, released) = f
        .call(
            "operator",
            "POST",
            &format!("/v1/warehouses/{W}/commands"),
            Some(json!({
                "request_id": domain::id(),
                "expected_version": state_before.version,
                "resource_versions": release_rv,
                "command": release_cmd,
            })),
        )
        .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "unrelated warehouse version bump must not conflict with scoped release_unpicked: {released}"
    );
    f.proof().await;
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL"]
async fn work_queues_claim_next_skip_locked_release_and_complete() {
    let f = Fixture::new().await;
    f.setup().await;
    let (_, plan) = f
        .call(
            "operator",
            "POST",
            &format!("/v1/warehouses/{W}/putaway/plan"),
            Some(json!({})),
        )
        .await;
    let plan_tasks = plan["tasks"].as_array().expect("tasks");
    assert_eq!(plan_tasks.len(), 2, "{plan}");
    let batch_tasks: Vec<Value> = plan_tasks
        .iter()
        .map(|t| {
            json!({
                "kind": "putaway",
                "zone": t["zone"],
                "sku": t["command"]["sku"],
                "lot": t["command"]["lot"],
                "from_location": t["command"]["from"],
                "to_location": t["command"]["to"],
                "quantity": t["command"]["quantity"],
                "payload": {
                    "command": t["command"],
                    "resource_versions": t["resource_versions"],
                }
            })
        })
        .collect();
    let (status, created) = f
        .call(
            "operator",
            "POST",
            &format!("/v1/warehouses/{W}/work-batches"),
            Some(json!({
                "kind": "putaway",
                "label": "Inbound Wave 1",
                "pack_station": "PACK-01",
                "priority": 5,
                "tasks": batch_tasks,
            })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{created}");
    let batch_id = created["batch_id"].as_str().expect("batch_id").to_string();
    assert_eq!(created["task_count"], 2);

    // Operator claims first task; admin claims second task atomically with no collision.
    let (s1, c1) = f
        .call(
            "operator",
            "POST",
            &format!("/v1/warehouses/{W}/wave-tasks/claim-next"),
            Some(json!({"kind": "putaway", "lease_seconds": 600})),
        )
        .await;
    assert_eq!(s1, StatusCode::OK, "{c1}");
    assert_eq!(c1["claimed"], true);
    let t1_id = c1["task"]["id"].as_str().expect("t1").to_string();
    assert_eq!(c1["task"]["pack_station"], "PACK-01");

    let (s2, c2) = f
        .call(
            "admin",
            "POST",
            &format!("/v1/warehouses/{W}/wave-tasks/claim-next"),
            Some(json!({"kind": "putaway", "lease_seconds": 600})),
        )
        .await;
    assert_eq!(s2, StatusCode::OK, "{c2}");
    assert_eq!(c2["claimed"], true);
    let t2_id = c2["task"]["id"].as_str().expect("t2").to_string();
    assert_ne!(t1_id, t2_id, "claim-next must assign distinct tasks");

    // No third open task remains.
    let (_, c3) = f
        .call(
            "operator",
            "POST",
            &format!("/v1/warehouses/{W}/wave-tasks/claim-next"),
            Some(json!({"kind": "putaway"})),
        )
        .await;
    assert_eq!(c3["claimed"], false);

    // Operator cannot release admin's task.
    let (status, _) = f
        .call(
            "operator",
            "POST",
            &format!("/v1/warehouses/{W}/wave-tasks/{t2_id}/release"),
            Some(json!({})),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Operator releases and re-claims t1, executes command, completes with committed request_id.
    let (status, rel) = f
        .call(
            "operator",
            "POST",
            &format!("/v1/warehouses/{W}/wave-tasks/{t1_id}/release"),
            Some(json!({})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{rel}");
    assert_eq!(rel["status"], "open");

    let (status, reclaimed) = f
        .call(
            "operator",
            "POST",
            &format!("/v1/warehouses/{W}/wave-tasks/{t1_id}/claim"),
            Some(json!({"lease_seconds": 600})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{reclaimed}");
    assert_eq!(reclaimed["status"], "claimed");

    // Bogus request_id is rejected on complete.
    let (status, _) = f
        .call(
            "operator",
            "POST",
            &format!("/v1/warehouses/{W}/wave-tasks/{t1_id}/complete"),
            Some(json!({"request_id": "nonexistent-request-id"})),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    let req1 = domain::id();
    let (status, exec1) = f
        .call(
            "operator",
            "POST",
            &format!("/v1/warehouses/{W}/commands"),
            Some(json!({
                "request_id": req1,
                "expected_version": f.version().await,
                "command": c1["task"]["payload"]["command"],
            })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{exec1}");
    let (status, done1) = f
        .call(
            "operator",
            "POST",
            &format!("/v1/warehouses/{W}/wave-tasks/{t1_id}/complete"),
            Some(json!({"request_id": req1})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{done1}");
    assert_eq!(done1["status"], "completed");

    // Complete second task -> batch auto-completes.
    let req2 = domain::id();
    let (status, _) = f
        .call(
            "admin",
            "POST",
            &format!("/v1/warehouses/{W}/commands"),
            Some(json!({
                "request_id": req2,
                "expected_version": f.version().await,
                "command": c2["task"]["payload"]["command"],
            })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let (status, done2) = f
        .call(
            "admin",
            "POST",
            &format!("/v1/warehouses/{W}/wave-tasks/{t2_id}/complete"),
            Some(json!({"request_id": req2})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{done2}");

    let (status, batches) = f
        .call(
            "viewer",
            "GET",
            &format!("/v1/warehouses/{W}/work-batches"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{batches}");
    let b = batches["batches"]
        .as_array()
        .expect("batches")
        .iter()
        .find(|b| b["id"] == batch_id)
        .expect("batch");
    assert_eq!(b["status"], "completed");
    assert_eq!(b["counts"]["completed"], 2);
    f.proof().await;
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL"]
async fn blind_cycle_counts_two_stage_approval_and_rejection() {
    let f = Fixture::new().await;
    f.setup().await; // S-2 has 4 units of SKU-A / L1

    // Exact match verifies automatically for operator.
    let (status, exact) = f
        .call(
            "operator",
            "POST",
            &format!("/v1/warehouses/{W}/counts/observations"),
            Some(json!({
                "sku": "SKU-A",
                "lot": "L1",
                "location": "S-2",
                "counted": 4,
                "reason": "Routine blind count",
            })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{exact}");
    assert_eq!(exact["status"], "verified_match");
    assert_eq!(exact["variance_detected"], false);

    // Variance queues for approval without exposing expected_on_hand to operator.
    let (status, var) = f
        .call(
            "operator",
            "POST",
            &format!("/v1/warehouses/{W}/counts/observations"),
            Some(json!({
                "sku": "SKU-A",
                "lot": "L1",
                "location": "S-2",
                "counted": 7,
                "reason": "Found 3 extra units",
            })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{var}");
    assert_eq!(var["status"], "pending_approval");
    assert_eq!(var["variance_detected"], true);
    assert!(
        var.get("expected_on_hand").is_none(),
        "blind operator must not see expected_on_hand on pending variance: {var}"
    );
    let obs_id = var["id"].as_str().expect("id").to_string();

    // Operator cannot approve.
    let (status, _) = f
        .call(
            "operator",
            "POST",
            &format!("/v1/warehouses/{W}/counts/observations/{obs_id}/approve"),
            Some(json!({"reason": "Self-approve"})),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Admin sees variance and approves -> commits canonical CountStock!
    let (status, pending) = f
        .call(
            "admin",
            "GET",
            &format!("/v1/warehouses/{W}/counts/observations?status=pending_approval"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{pending}");
    let row = pending["observations"]
        .as_array()
        .expect("observations")
        .iter()
        .find(|o| o["id"] == obs_id)
        .expect("pending obs");
    assert_eq!(row["expected_on_hand"], 4);
    assert_eq!(row["variance"], 3);

    let (status, approved) = f
        .call(
            "admin",
            "POST",
            &format!("/v1/warehouses/{W}/counts/observations/{obs_id}/approve"),
            Some(json!({"reason": "Supervisor recount confirmed 7"})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{approved}");
    assert_eq!(approved["observation"]["status"], "approved");
    assert!(approved["observation"]["command_request_id"].is_string());

    let state = f.store.state(&f.tenant, W).await.expect("state");
    let stock = state
        .stocks
        .iter()
        .find(|s| s.sku == "SKU-A" && s.lot == "L1" && s.location == "S-2")
        .expect("stock");
    assert_eq!(stock.on_hand, 7);

    // Rejecting a second variance leaves stock unchanged.
    let (status, var2) = f
        .call(
            "operator",
            "POST",
            &format!("/v1/warehouses/{W}/counts/observations"),
            Some(json!({
                "sku": "SKU-A",
                "lot": "L1",
                "location": "S-2",
                "counted": 1,
                "reason": "Possible miscount",
            })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{var2}");
    let obs2 = var2["id"].as_str().expect("id");
    let (status, rejected) = f
        .call(
            "admin",
            "POST",
            &format!("/v1/warehouses/{W}/counts/observations/{obs2}/reject"),
            Some(json!({"reason": "Wrong bin scanned"})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{rejected}");
    assert_eq!(rejected["status"], "rejected");

    let state_after = f.store.state(&f.tenant, W).await.expect("state");
    let stock_after = state_after
        .stocks
        .iter()
        .find(|s| s.sku == "SKU-A" && s.lot == "L1" && s.location == "S-2")
        .expect("stock");
    assert_eq!(stock_after.on_hand, 7);
    f.proof().await;
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL"]
async fn return_qc_dispositions_and_paginated_operational_endpoints() {
    let f = Fixture::new().await;
    f.setup().await;
    // Ship 3 units of SKU-A, authorize return for 3, receive 2.
    let order = f
        .command(
            json!({
                "type": "create_order",
                "reference": "SO-RET",
                "source_order_id": null,
                "customer": "Synthetic Buyer",
                "destination": "1 Return Way",
                "priority": "normal",
                "lines": [{"id": "line-1", "sku": "SKU-A", "quantity": 3}]
            }),
            None,
        )
        .await;
    let oid = order["result"]["entity_id"]
        .as_str()
        .expect("oid")
        .to_string();
    f.command(json!({"type": "allocate", "order_id": oid}), None)
        .await;
    f.command(
        json!({"type":"pick","order_id":oid,"line_id":"line-1","location":"S-2","lot":"L1","quantity":3}),
        None,
    )
    .await;
    f.command(json!({"type":"pack","order_id":oid}), None).await;
    f.command(
        json!({"type":"ship","order_id":oid,"carrier":"UPS","handoff_reference":"1ZRET"}),
        None,
    )
    .await;
    let ret = f
        .command(
            json!({
                "type": "create_return",
                "reference": "RMA-001",
                "order_id": oid,
                "reason": "Customer return",
                "lines": [{"id": "rl-1", "order_line_id": "line-1", "lot": "L1", "quantity": 3}]
            }),
            None,
        )
        .await;
    let rid = ret["result"]["entity_id"]
        .as_str()
        .expect("rid")
        .to_string();
    f.command(
        json!({"type":"receive","receipt_id":rid,"line_id":"rl-1","quantity":2,"location":"RECV-01"}),
        None,
    )
    .await;

    let (status, qc0) = f
        .call(
            "viewer",
            "GET",
            &format!("/v1/warehouses/{W}/receipts/{rid}/dispositions"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{qc0}");
    assert_eq!(qc0["lines"][0]["received"], 2);
    assert_eq!(qc0["lines"][0]["remaining_for_qc"], 2);

    let (status, d1) = f
        .call(
            "operator",
            "POST",
            &format!("/v1/warehouses/{W}/receipts/{rid}/dispositions"),
            Some(json!({
                "line_id": "rl-1",
                "disposition": "restock",
                "quantity": 1,
                "notes": "Unopened retail box",
            })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{d1}");
    let d1_id = d1["id"].as_str().expect("id").to_string();

    let (status, d2) = f
        .call(
            "operator",
            "POST",
            &format!("/v1/warehouses/{W}/receipts/{rid}/dispositions"),
            Some(json!({
                "line_id": "rl-1",
                "disposition": "scrap",
                "quantity": 1,
                "notes": "Crushed corner",
            })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{d2}");

    // Exceeding received units is rejected (422).
    let (status, over) = f
        .call(
            "operator",
            "POST",
            &format!("/v1/warehouses/{W}/receipts/{rid}/dispositions"),
            Some(json!({
                "line_id": "rl-1",
                "disposition": "quarantine",
                "quantity": 1,
                "notes": "Too many",
            })),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{over}");

    // Immutability trigger blocks direct SQL UPDATE/DELETE on return dispositions.
    let mutate_err = sqlx::query(
        "DELETE FROM wms_return_dispositions WHERE tenant=$1 AND warehouse_id=$2 AND id=$3",
    )
    .bind(&f.tenant)
    .bind(W)
    .bind(&d1_id)
    .execute(&f.store.pool)
    .await;
    assert!(
        mutate_err.is_err(),
        "return dispositions must be append-only in PostgreSQL"
    );

    // Paginated operational reads: stocks, products, locations, orders, receipts.
    let (status, p1) = f
        .call(
            "viewer",
            "GET",
            &format!("/v1/warehouses/{W}/stocks?nonzero_only=true&limit=2"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{p1}");
    assert_eq!(p1["items"].as_array().map(Vec::len), Some(2));
    let cursor = p1["next_after"].as_str().expect("next_after");
    let next_url = reqwest::Url::parse_with_params(
        &format!("http://localhost/v1/warehouses/{W}/stocks"),
        &[("nonzero_only", "true"), ("limit", "2"), ("after", cursor)],
    )
    .expect("url");
    let next_uri = format!("{}?{}", next_url.path(), next_url.query().expect("query"));
    let (status, p2) = f.call("viewer", "GET", &next_uri, None).await;
    assert_eq!(status, StatusCode::OK, "{p2}");
    assert!(!p2["items"].as_array().expect("items").is_empty());

    for path in [
        format!("/v1/warehouses/{W}/products?limit=1"),
        format!("/v1/warehouses/{W}/locations?kind=storage&limit=2"),
        format!("/v1/warehouses/{W}/orders?status=shipped&limit=10"),
        format!("/v1/warehouses/{W}/receipts?limit=10"),
    ] {
        let (st, page) = f.call("viewer", "GET", &path, None).await;
        assert_eq!(st, StatusCode::OK, "{path}: {page}");
        assert!(
            !page["items"].as_array().expect("items").is_empty(),
            "{path}: {page}"
        );
    }

    // Master data UpdateProduct & UpdateLocation via HTTP (admin ok, operator 403).
    let (st, _) = f
        .call(
            "operator",
            "POST",
            &format!("/v1/warehouses/{W}/commands"),
            Some(json!({
                "request_id": domain::id(),
                "expected_version": f.version().await,
                "command": {
                    "type": "update_product",
                    "sku": "SKU-A",
                    "name": "Nope",
                    "category": "Test",
                    "reorder_point": 1,
                    "inactive": false
                }
            })),
        )
        .await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    f.command(
        json!({
            "type": "update_product",
            "sku": "SKU-A",
            "name": "Updated Widget",
            "category": "Hardware",
            "reorder_point": 5,
            "weight_grams": 250,
            "length_mm": 50,
            "width_mm": 40,
            "height_mm": 30,
            "min_shelf_life_days": 14,
            "inactive": false
        }),
        None,
    )
    .await;
    f.command(
        json!({
            "type": "update_location",
            "code": "S-1",
            "zone": "Z1",
            "pick_sequence": 1,
            "max_weight_grams": 50000,
            "max_volume_cm3": 100000,
            "inactive": false
        }),
        None,
    )
    .await;

    // MCP catalog exposes new operational read & admin tools.
    let mcp_req = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header("host", "localhost:8088")
        .header(
            "authorization",
            "Bearer synthetic-admin-key-0000000000000000",
        )
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .header("mcp-protocol-version", "2025-11-25")
        .body(Body::from(
            json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}}).to_string(),
        ))
        .expect("mcp request");
    let mcp_resp = f.app.clone().oneshot(mcp_req).await.expect("mcp response");
    let st = mcp_resp.status();
    let mcp_bytes = mcp_resp
        .into_body()
        .collect()
        .await
        .expect("body")
        .to_bytes();
    let tools: Value = serde_json::from_slice(&mcp_bytes).unwrap_or(Value::Null);
    assert_eq!(st, StatusCode::OK, "{tools}");
    let names: Vec<&str> = tools["result"]["tools"]
        .as_array()
        .expect("tools")
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    for expected in [
        "wms_warehouse_summary",
        "wms_wave_tasks",
        "wms_count_observations",
        "wms_update_product",
        "wms_update_location",
    ] {
        assert!(names.contains(&expected), "missing MCP tool {expected}");
    }
    f.proof().await;
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL"]
async fn active_serial_commit_scaling_preserves_shipped_custody_and_catches_tampering() {
    let f = Fixture::new().await;
    f.setup().await;
    f.command(
        json!({
            "type": "create_product",
            "sku": "SER-SCALE",
            "name": "Serialized Scale Unit",
            "category": "Hardware",
            "reorder_point": 0,
            "serial_controlled": true
        }),
        None,
    )
    .await;
    let exec_serial = |cmd: Value, serials: Vec<&str>| {
        let f = &f;
        let serials: Vec<String> = serials.into_iter().map(String::from).collect();
        async move {
            let (st, body) = f
                .call(
                    "admin",
                    "POST",
                    &format!("/v1/warehouses/{W}/commands"),
                    Some(json!({
                        "request_id": domain::id(),
                        "expected_version": f.version().await,
                        "serial_inputs": [{"target": [], "sku": "SER-SCALE", "serials": serials}],
                        "command": cmd,
                    })),
                )
                .await;
            assert_eq!(st, StatusCode::OK, "{body}");
            body
        }
    };
    exec_serial(
        json!({"type":"count_stock","sku":"SER-SCALE","lot":"L1","location":"S-1","counted":4,"reason":"Birth 4 serials"}),
        vec!["SN-1", "SN-2", "SN-3", "SN-4"],
    )
    .await;

    // Ship SN-1 and SN-2 so they enter shipped custody.
    let order = f
        .command(
            json!({
                "type": "create_order",
                "reference": "SO-SER-1",
                "source_order_id": null,
                "customer": "Buyer",
                "destination": "1 Way",
                "priority": "normal",
                "lines": [{"id": "l1", "sku": "SER-SCALE", "quantity": 2}]
            }),
            None,
        )
        .await;
    let oid = order["result"]["entity_id"]
        .as_str()
        .expect("oid")
        .to_string();
    f.command(json!({"type": "allocate", "order_id": oid}), None)
        .await;
    exec_serial(
        json!({"type":"pick","order_id":oid,"line_id":"l1","location":"S-1","lot":"L1","quantity":2}),
        vec!["SN-1", "SN-2"],
    )
    .await;
    f.command(json!({"type": "pack", "order_id": oid}), None)
        .await;
    f.command(
        json!({"type":"ship","order_id":oid,"carrier":"UPS","handoff_reference":"1ZSER1"}),
        None,
    )
    .await;

    // Move remaining active serials SN-3 & SN-4 via active-only commit check path.
    exec_serial(
        json!({"type":"move_stock","sku":"SER-SCALE","lot":"L1","from":"S-1","to":"S-2","quantity":2}),
        vec!["SN-3", "SN-4"],
    )
    .await;
    f.proof().await;

    // Verify active-only custody helper & per-unit shipped place validation directly.
    let active_ok: bool =
        sqlx::query_scalar("SELECT wms_serial_scope_active_valid_sku($1,$2,'SER-SCALE')")
            .bind(&f.tenant)
            .bind(W)
            .fetch_one(&f.store.pool)
            .await
            .expect("active scope");
    assert!(active_ok);
    let shipped_ok: bool =
        sqlx::query_scalar("SELECT wms_serial_unit_place_valid($1,'SER-SCALE','SN-1')")
            .bind(&f.tenant)
            .fetch_one(&f.store.pool)
            .await
            .expect("shipped place");
    assert!(shipped_ok);

    // 1. Raw serial place rewrite without advancing revision is blocked immediately.
    let mut tx0 = f.store.pool.begin().await.expect("tx0");
    let direct_err = sqlx::query(
        "UPDATE wms_serial_units SET place=jsonb_set(place,'{location}','\"S-10\"'::jsonb)
         WHERE tenant=$1 AND sku='SER-SCALE' AND serial='SN-3'",
    )
    .bind(&f.tenant)
    .execute(&mut *tx0)
    .await;
    assert!(
        direct_err.is_err(),
        "in-place serial mutation must be blocked by wms_serial_unit_identity"
    );
    tx0.rollback().await.expect("rollback");

    // 2. Active stock vs serial count mismatch is caught at deferred commit via sku_active_scope.
    let mut tx1 = f.store.pool.begin().await.expect("tx1");
    sqlx::query(
        "UPDATE wms_stock SET on_hand=1
         WHERE tenant=$1 AND warehouse_id=$2 AND sku='SER-SCALE' AND lot='L1' AND location='S-2'",
    )
    .bind(&f.tenant)
    .bind(W)
    .execute(&mut *tx1)
    .await
    .expect("raw stock update");
    let err1 = sqlx::query("SET CONSTRAINTS ALL IMMEDIATE")
        .execute(&mut *tx1)
        .await;
    assert!(
        err1.is_err(),
        "active serial custody mismatch must be rejected via sku_active_scope on commit"
    );
    tx1.rollback().await.expect("rollback");

    // 3. Shipped serial mutation is blocked by wms_serial_unit_identity AND forged shipped
    //    place references fail wms_serial_place_references_valid directly.
    let mut tx2 = f.store.pool.begin().await.expect("tx2");
    let shipped_tamper = sqlx::query(
        "UPDATE wms_serial_units SET revision=revision+1,
          place=jsonb_set(place,'{order_id}','\"forged-order\"'::jsonb)
         WHERE tenant=$1 AND sku='SER-SCALE' AND serial='SN-1'",
    )
    .bind(&f.tenant)
    .execute(&mut *tx2)
    .await;
    assert!(
        shipped_tamper.is_err(),
        "forged shipped serial update without a new event must be rejected"
    );
    tx2.rollback().await.expect("rollback");

    let forged_place_ok: bool = sqlx::query_scalar(
        "SELECT wms_serial_place_references_valid(
            tenant, sku, lot, jsonb_set(place,'{order_id}','\"forged-order\"'::jsonb)
         ) FROM wms_serial_units WHERE tenant=$1 AND sku='SER-SCALE' AND serial='SN-1'",
    )
    .bind(&f.tenant)
    .fetch_one(&f.store.pool)
    .await
    .expect("forged place check");
    assert!(
        !forged_place_ok,
        "shipped serial place with forged order_id must fail reference validation"
    );
    f.proof().await;
}
