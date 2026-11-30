//! Formal return QC disposition ledger (`restock`, `quarantine`, `refurbish`,
//! `scrap`) bound to received customer return lines. Append-only and enforced
//! in PostgreSQL so disposed quantity can never exceed physically received units.
use crate::{
    api::App,
    domain,
    store::{Error, Identity, Result},
};
use axum::{
    extract::{Path, State},
    Extension, Json,
};
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::Row;

const DISPOSITIONS: [&str; 4] = ["restock", "quarantine", "refurbish", "scrap"];

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecordDispositionRequest {
    pub line_id: String,
    pub disposition: String,
    pub quantity: i64,
    pub notes: String,
    pub command_request_id: Option<String>,
}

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

pub async fn list(
    State(app): State<App>,
    Extension(identity): Extension<Identity>,
    Path((warehouse, receipt_id)): Path<(String, String)>,
) -> Result<Json<Value>> {
    let mut tx = app.store.pool.begin().await?;
    let is_return: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM wms_return_lines WHERE tenant=$1 AND warehouse_id=$2 AND receipt_id=$3)",
    )
    .bind(&identity.tenant)
    .bind(&warehouse)
    .bind(&receipt_id)
    .fetch_one(&mut *tx)
    .await?;
    if !is_return {
        return Err(Error::new(404, "Return receipt not found"));
    }
    let lines = sqlx::query(
        "SELECT r.line_id,r.sku,r.lot,r.order_id,r.order_line_id,l.quantity,l.received,
          COALESCE((SELECT sum(d.quantity) FROM wms_return_dispositions d
            WHERE d.tenant=r.tenant AND d.warehouse_id=r.warehouse_id
             AND d.receipt_id=r.receipt_id AND d.line_id=r.line_id),0)::bigint AS disposed
         FROM wms_return_lines r
         JOIN wms_receipt_lines l ON l.tenant=r.tenant AND l.warehouse_id=r.warehouse_id AND l.receipt_id=r.receipt_id AND l.id=r.line_id
         WHERE r.tenant=$1 AND r.warehouse_id=$2 AND r.receipt_id=$3
         ORDER BY r.line_id",
    )
    .bind(&identity.tenant)
    .bind(&warehouse)
    .bind(&receipt_id)
    .fetch_all(&mut *tx)
    .await?;
    let records = sqlx::query(
        "SELECT id,line_id,disposition,quantity,notes,decided_by,
          to_char(decided_at AT TIME ZONE 'UTC','YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"') AS decided_at,
          command_request_id
         FROM wms_return_dispositions
         WHERE tenant=$1 AND warehouse_id=$2 AND receipt_id=$3
         ORDER BY decided_at ASC, id ASC",
    )
    .bind(&identity.tenant)
    .bind(&warehouse)
    .bind(&receipt_id)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    let summary: Vec<Value> = lines
        .into_iter()
        .map(|r| {
            let received: i64 = r.try_get("received")?;
            let disposed: i64 = r.try_get("disposed")?;
            Ok(json!({
                "line_id": r.try_get::<String, _>("line_id")?,
                "sku": r.try_get::<String, _>("sku")?,
                "lot": r.try_get::<String, _>("lot")?,
                "order_id": r.try_get::<String, _>("order_id")?,
                "order_line_id": r.try_get::<String, _>("order_line_id")?,
                "authorized": r.try_get::<i64, _>("quantity")?,
                "received": received,
                "disposed": disposed,
                "remaining_for_qc": (received - disposed).max(0),
            }))
        })
        .collect::<Result<_>>()?;
    let dispositions: Vec<Value> = records
        .into_iter()
        .map(|r| {
            Ok(json!({
                "id": r.try_get::<String, _>("id")?,
                "line_id": r.try_get::<String, _>("line_id")?,
                "disposition": r.try_get::<String, _>("disposition")?,
                "quantity": r.try_get::<i64, _>("quantity")?,
                "notes": r.try_get::<String, _>("notes")?,
                "decided_by": r.try_get::<String, _>("decided_by")?,
                "decided_at": r.try_get::<String, _>("decided_at")?,
                "command_request_id": r.try_get::<Option<String>, _>("command_request_id")?,
            }))
        })
        .collect::<Result<_>>()?;
    Ok(Json(json!({
        "schema_version": 1,
        "warehouse_id": warehouse,
        "receipt_id": receipt_id,
        "lines": summary,
        "dispositions": dispositions,
    })))
}

pub async fn record(
    State(app): State<App>,
    Extension(identity): Extension<Identity>,
    Path((warehouse, receipt_id)): Path<(String, String)>,
    Json(input): Json<RecordDispositionRequest>,
) -> Result<Json<Value>> {
    if !matches!(identity.role.as_str(), "operator" | "admin") {
        return Err(Error::new(
            403,
            "Recording return QC dispositions requires an operator or administrator",
        ));
    }
    let line_id = bounded(&input.line_id, "Line ID")?;
    if !DISPOSITIONS.contains(&input.disposition.as_str()) {
        return Err(Error::new(
            422,
            "Disposition must be restock, quarantine, refurbish, or scrap",
        ));
    }
    if !(1..=1_000_000).contains(&input.quantity) {
        return Err(Error::new(422, "Quantity must be 1–1,000,000"));
    }
    let notes = bounded(&input.notes, "QC notes")?;
    let mut tx = app.store.pool.begin().await?;
    let received: Option<i64> = sqlx::query_scalar(
        "SELECT l.received
         FROM wms_return_lines r
         JOIN wms_receipt_lines l ON l.tenant=r.tenant AND l.warehouse_id=r.warehouse_id AND l.receipt_id=r.receipt_id AND l.id=r.line_id
         WHERE r.tenant=$1 AND r.warehouse_id=$2 AND r.receipt_id=$3 AND r.line_id=$4
         FOR UPDATE OF l",
    )
    .bind(&identity.tenant)
    .bind(&warehouse)
    .bind(&receipt_id)
    .bind(&line_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(received) = received else {
        return Err(Error::new(404, "Return receipt line not found"));
    };
    let already_disposed: i64 = sqlx::query_scalar(
        "SELECT COALESCE(sum(quantity),0)::bigint FROM wms_return_dispositions
         WHERE tenant=$1 AND warehouse_id=$2 AND receipt_id=$3 AND line_id=$4",
    )
    .bind(&identity.tenant)
    .bind(&warehouse)
    .bind(&receipt_id)
    .bind(&line_id)
    .fetch_one(&mut *tx)
    .await?;
    if already_disposed + input.quantity > received {
        return Err(Error::new(
            422,
            format!(
                "QC disposition exceeds received units ({already_disposed} already disposed of {received} received)"
            ),
        ));
    }
    let id = domain::id();
    let row = sqlx::query(
        "INSERT INTO wms_return_dispositions(tenant,warehouse_id,id,receipt_id,line_id,disposition,quantity,notes,decided_by,command_request_id)
         VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10)
         RETURNING id,line_id,disposition,quantity,notes,decided_by,
          to_char(decided_at AT TIME ZONE 'UTC','YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"') AS decided_at,
          command_request_id",
    )
    .bind(&identity.tenant)
    .bind(&warehouse)
    .bind(&id)
    .bind(&receipt_id)
    .bind(&line_id)
    .bind(&input.disposition)
    .bind(input.quantity)
    .bind(&notes)
    .bind(&identity.actor)
    .bind(&input.command_request_id)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Json(json!({
        "id": row.try_get::<String, _>("id")?,
        "receipt_id": receipt_id,
        "line_id": row.try_get::<String, _>("line_id")?,
        "disposition": row.try_get::<String, _>("disposition")?,
        "quantity": row.try_get::<i64, _>("quantity")?,
        "notes": row.try_get::<String, _>("notes")?,
        "decided_by": row.try_get::<String, _>("decided_by")?,
        "decided_at": row.try_get::<String, _>("decided_at")?,
        "command_request_id": row.try_get::<Option<String>, _>("command_request_id")?,
    })))
}
