//! Two-stage blind cycle counting: operators submit observed whole-unit counts
//! without holding admin adjustment privileges. Exact matches auto-verify;
//! variances wait in a supervisor approval queue that executes the canonical
//! `Command::CountStock` through `Store::execute` on approval.
use crate::{
    api::App,
    domain::{self, Command},
    store::{Error, Identity, Request, Result},
};
use axum::{
    extract::{Path, Query, State},
    Extension, Json,
};
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::Row;

fn bounded(value: &str, field: &str) -> Result<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed.len() > 240 || trimmed.chars().any(char::is_control) {
        return Err(Error::new(
            422,
            format!("{field} must be 1–240 characters without control characters"),
        ));
    }
    Ok(trimmed.to_string())
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubmitObservationRequest {
    pub sku: String,
    pub lot: String,
    pub location: String,
    pub counted: i64,
    pub reason: String,
    pub work_task_id: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListObservationsQuery {
    pub status: Option<String>,
    pub sku: Option<String>,
    pub location: Option<String>,
    pub limit: Option<i64>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewDecisionRequest {
    pub reason: String,
}

fn format_row(row: &sqlx::postgres::PgRow, reveal_expected: bool) -> Result<Value> {
    let expected: i64 = row.try_get("expected_on_hand")?;
    let variance: i64 = row.try_get("variance")?;
    let status: String = row.try_get("status")?;
    let mut obj = json!({
        "id": row.try_get::<String, _>("id")?,
        "sku": row.try_get::<String, _>("sku")?,
        "lot": row.try_get::<String, _>("lot")?,
        "location": row.try_get::<String, _>("location")?,
        "counted": row.try_get::<i64, _>("counted")?,
        "variance_detected": variance != 0,
        "reason": row.try_get::<String, _>("reason")?,
        "observed_by": row.try_get::<String, _>("observed_by")?,
        "observed_at": row.try_get::<String, _>("observed_at")?,
        "status": status,
        "reviewed_by": row.try_get::<Option<String>, _>("reviewed_by")?,
        "reviewed_at": row.try_get::<Option<String>, _>("reviewed_at")?,
        "review_reason": row.try_get::<Option<String>, _>("review_reason")?,
        "command_request_id": row.try_get::<Option<String>, _>("command_request_id")?,
        "work_task_id": row.try_get::<Option<String>, _>("work_task_id")?,
    });
    if reveal_expected || status != "pending_approval" {
        obj["expected_on_hand"] = json!(expected);
        obj["variance"] = json!(variance);
    }
    Ok(obj)
}

const OBS_SELECT: &str = "id,sku,lot,location,counted,expected_on_hand,variance,reason,observed_by,
    to_char(observed_at AT TIME ZONE 'UTC','YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"') AS observed_at,
    status,reviewed_by,
    to_char(reviewed_at AT TIME ZONE 'UTC','YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"') AS reviewed_at,
    review_reason,command_request_id,work_task_id";

pub async fn submit(
    State(app): State<App>,
    Extension(identity): Extension<Identity>,
    Path(warehouse): Path<String>,
    Json(input): Json<SubmitObservationRequest>,
) -> Result<Json<Value>> {
    if !matches!(identity.role.as_str(), "operator" | "admin") {
        return Err(Error::new(
            403,
            "Submitting blind counts requires an operator or administrator",
        ));
    }
    let sku = bounded(&input.sku, "SKU")?;
    let lot = bounded(&input.lot, "Lot")?;
    let location = bounded(&input.location, "Location")?;
    let reason = bounded(&input.reason, "Count reason")?;
    if !(0..=1_000_000).contains(&input.counted) {
        return Err(Error::new(422, "Counted quantity must be 0–1,000,000"));
    }
    let mut tx = app.store.pool.begin().await?;
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM wms_warehouses WHERE tenant=$1 AND warehouse_id=$2)",
    )
    .bind(&identity.tenant)
    .bind(&warehouse)
    .fetch_one(&mut *tx)
    .await?;
    if !exists {
        return Err(Error::new(404, "Warehouse not found"));
    }
    let has_product: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM wms_products WHERE tenant=$1 AND warehouse_id=$2 AND sku=$3)",
    )
    .bind(&identity.tenant)
    .bind(&warehouse)
    .bind(&sku)
    .fetch_one(&mut *tx)
    .await?;
    if !has_product {
        return Err(Error::new(404, format!("Product {sku} not found")));
    }
    let loc_kind: Option<String> = sqlx::query_scalar(
        "SELECT kind FROM wms_locations WHERE tenant=$1 AND warehouse_id=$2 AND code=$3",
    )
    .bind(&identity.tenant)
    .bind(&warehouse)
    .bind(&location)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(kind) = loc_kind else {
        return Err(Error::new(404, format!("Location {location} not found")));
    };
    if kind == "staging" {
        return Err(Error::new(
            422,
            "Staging stock is controlled by fulfillment allocations",
        ));
    }
    let expected: i64 = sqlx::query_scalar(
        "SELECT on_hand FROM wms_stock WHERE tenant=$1 AND warehouse_id=$2 AND sku=$3 AND lot=$4 AND location=$5",
    )
    .bind(&identity.tenant)
    .bind(&warehouse)
    .bind(&sku)
    .bind(&lot)
    .bind(&location)
    .fetch_optional(&mut *tx)
    .await?
    .unwrap_or(0);
    let variance = input.counted - expected;
    let status = if variance == 0 {
        "verified_match"
    } else {
        "pending_approval"
    };
    let id = domain::id();
    let sql = format!(
        "INSERT INTO wms_count_observations(tenant,warehouse_id,id,sku,lot,location,counted,expected_on_hand,variance,reason,observed_by,status,work_task_id)
         VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13)
         RETURNING {OBS_SELECT}"
    );
    let row = sqlx::query(&sql)
        .bind(&identity.tenant)
        .bind(&warehouse)
        .bind(&id)
        .bind(&sku)
        .bind(&lot)
        .bind(&location)
        .bind(input.counted)
        .bind(expected)
        .bind(variance)
        .bind(&reason)
        .bind(&identity.actor)
        .bind(status)
        .bind(&input.work_task_id)
        .fetch_one(&mut *tx)
        .await?;
    if let Some(ref task_id) = input.work_task_id {
        let batch_id: Option<Option<String>> = sqlx::query_scalar(
            "UPDATE wms_wave_tasks
             SET status='completed',completed_by=$4,completed_at=now(),lease_until=NULL,updated_at=now()
             WHERE tenant=$1 AND warehouse_id=$2 AND id=$3 AND kind='cycle_count'
              AND status IN('open','claimed')
              AND ($5 OR assigned_to IS NULL OR assigned_to=$4)
             RETURNING batch_id",
        )
        .bind(&identity.tenant)
        .bind(&warehouse)
        .bind(task_id)
        .bind(&identity.actor)
        .bind(identity.role == "admin")
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(Some(ref bid)) = batch_id {
            let open: i64 = sqlx::query_scalar(
                "SELECT count(*)::bigint FROM wms_wave_tasks
                 WHERE tenant=$1 AND warehouse_id=$2 AND batch_id=$3 AND status IN('open','claimed')",
            )
            .bind(&identity.tenant)
            .bind(&warehouse)
            .bind(bid)
            .fetch_one(&mut *tx)
            .await?;
            if open == 0 {
                sqlx::query(
                    "UPDATE wms_work_batches SET status='completed'
                     WHERE tenant=$1 AND warehouse_id=$2 AND id=$3 AND status='open'",
                )
                .bind(&identity.tenant)
                .bind(&warehouse)
                .bind(bid)
                .execute(&mut *tx)
                .await?;
            }
        }
    }
    tx.commit().await?;
    Ok(Json(format_row(&row, identity.role == "admin")?))
}

pub async fn list(
    State(app): State<App>,
    Extension(identity): Extension<Identity>,
    Path(warehouse): Path<String>,
    Query(q): Query<ListObservationsQuery>,
) -> Result<Json<Value>> {
    let limit = q.limit.unwrap_or(100);
    if !(1..=200).contains(&limit) {
        return Err(Error::new(422, "Limit must be 1–200"));
    }
    let mut tx = app.store.pool.begin().await?;
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM wms_warehouses WHERE tenant=$1 AND warehouse_id=$2)",
    )
    .bind(&identity.tenant)
    .bind(&warehouse)
    .fetch_one(&mut *tx)
    .await?;
    if !exists {
        return Err(Error::new(404, "Warehouse not found"));
    }
    let sql = format!(
        "SELECT {OBS_SELECT}
         FROM wms_count_observations
         WHERE tenant=$1 AND warehouse_id=$2
          AND ($3::text IS NULL OR status=$3)
          AND ($4::text IS NULL OR sku=$4)
          AND ($5::text IS NULL OR location=$5)
         ORDER BY observed_at DESC
         LIMIT $6"
    );
    let rows = sqlx::query(&sql)
        .bind(&identity.tenant)
        .bind(&warehouse)
        .bind(q.status.as_deref())
        .bind(q.sku.as_deref())
        .bind(q.location.as_deref())
        .bind(limit)
        .fetch_all(&mut *tx)
        .await?;
    tx.commit().await?;
    let reveal = identity.role == "admin";
    let observations: Vec<Value> = rows
        .iter()
        .map(|r| format_row(r, reveal))
        .collect::<Result<_>>()?;
    Ok(Json(json!({
        "schema_version": 1,
        "warehouse_id": warehouse,
        "observations": observations,
    })))
}

pub async fn approve(
    State(app): State<App>,
    Extension(identity): Extension<Identity>,
    Path((warehouse, id)): Path<(String, String)>,
    Json(input): Json<ReviewDecisionRequest>,
) -> Result<Json<Value>> {
    if identity.role != "admin" {
        return Err(Error::new(
            403,
            "Approving cycle count variances requires an administrator",
        ));
    }
    let review_reason = bounded(&input.reason, "Approval reason")?;
    let row = sqlx::query(
        "SELECT sku,lot,location,counted,reason,status FROM wms_count_observations
         WHERE tenant=$1 AND warehouse_id=$2 AND id=$3",
    )
    .bind(&identity.tenant)
    .bind(&warehouse)
    .bind(&id)
    .fetch_optional(&app.store.pool)
    .await?
    .ok_or_else(|| Error::new(404, "Count observation not found"))?;
    let status: String = row.try_get("status")?;
    if status != "pending_approval" {
        return Err(Error::new(
            409,
            "Only pending_approval count observations can be approved",
        ));
    }
    let sku: String = row.try_get("sku")?;
    let lot: String = row.try_get("lot")?;
    let location: String = row.try_get("location")?;
    let counted: i64 = row.try_get("counted")?;
    let obs_reason: String = row.try_get("reason")?;

    let version: i64 = sqlx::query_scalar(
        "SELECT version FROM wms_warehouses WHERE tenant=$1 AND warehouse_id=$2",
    )
    .bind(&identity.tenant)
    .bind(&warehouse)
    .fetch_optional(&app.store.pool)
    .await?
    .ok_or_else(|| Error::new(404, "Warehouse not found"))?;
    let request_id = format!("count-approve-{id}");
    let combined_reason = format!("{obs_reason} | Approved: {review_reason}");
    let bounded_reason: String = combined_reason.chars().take(240).collect();
    let command_result = app
        .store
        .execute(
            &identity,
            &warehouse,
            &Request {
                request_id: request_id.clone(),
                expected_version: version,
                resource_versions: None,
                unit_inputs: vec![],
                serial_inputs: vec![],
                command: Command::CountStock {
                    sku,
                    lot,
                    location,
                    counted,
                    reason: bounded_reason.trim().to_string(),
                },
            },
        )
        .await?;
    let update_sql = format!(
        "UPDATE wms_count_observations
         SET status='approved',reviewed_by=$4,reviewed_at=now(),review_reason=$5,command_request_id=$6
         WHERE tenant=$1 AND warehouse_id=$2 AND id=$3 AND status='pending_approval'
         RETURNING {OBS_SELECT}"
    );
    let updated = sqlx::query(&update_sql)
        .bind(&identity.tenant)
        .bind(&warehouse)
        .bind(&id)
        .bind(&identity.actor)
        .bind(&review_reason)
        .bind(&request_id)
        .fetch_optional(&app.store.pool)
        .await?
        .ok_or_else(|| Error::new(409, "Count observation was already reviewed"))?;
    Ok(Json(json!({
        "observation": format_row(&updated, true)?,
        "command": command_result,
    })))
}

pub async fn reject(
    State(app): State<App>,
    Extension(identity): Extension<Identity>,
    Path((warehouse, id)): Path<(String, String)>,
    Json(input): Json<ReviewDecisionRequest>,
) -> Result<Json<Value>> {
    if identity.role != "admin" {
        return Err(Error::new(
            403,
            "Rejecting cycle count variances requires an administrator",
        ));
    }
    let review_reason = bounded(&input.reason, "Rejection reason")?;
    let update_sql = format!(
        "UPDATE wms_count_observations
         SET status='rejected',reviewed_by=$4,reviewed_at=now(),review_reason=$5
         WHERE tenant=$1 AND warehouse_id=$2 AND id=$3 AND status='pending_approval'
         RETURNING {OBS_SELECT}"
    );
    let updated = sqlx::query(&update_sql)
        .bind(&identity.tenant)
        .bind(&warehouse)
        .bind(&id)
        .bind(&identity.actor)
        .bind(&review_reason)
        .fetch_optional(&app.store.pool)
        .await?;
    let Some(row) = updated else {
        let exists: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM wms_count_observations WHERE tenant=$1 AND warehouse_id=$2 AND id=$3)",
        )
        .bind(&identity.tenant)
        .bind(&warehouse)
        .bind(&id)
        .fetch_one(&app.store.pool)
        .await?;
        return Err(if exists {
            Error::new(409, "Count observation is already resolved")
        } else {
            Error::new(404, "Count observation not found")
        });
    };
    Ok(Json(format_row(&row, true)?))
}
