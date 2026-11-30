//! Persisted, claimable warehouse floor work queues (waves, putaway, batch
//! picking, replenishment, and cycle counts). Multiple operators claim tasks
//! atomically via `FOR UPDATE SKIP LOCKED` with expiring leases so workers never
//! collide, while physical inventory mutations still execute through the exact
//! canonical command journal.
use crate::{
    api::App,
    domain,
    store::{Error, Identity, Result},
};
use axum::{
    extract::{Path, Query, State},
    Extension, Json,
};
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::{PgConnection, Row};

const KINDS: [&str; 5] = [
    "putaway",
    "batch_pick",
    "replenishment",
    "cycle_count",
    "wave",
];

fn worker_role(identity: &Identity) -> Result<()> {
    if !matches!(identity.role.as_str(), "operator" | "admin") {
        return Err(Error::new(
            403,
            "Work queue mutations require an operator or administrator",
        ));
    }
    Ok(())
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

fn opt_bounded(value: &Option<String>, field: &str) -> Result<Option<String>> {
    match value {
        Some(v) if !v.trim().is_empty() => Ok(Some(bounded(v, field)?)),
        _ => Ok(None),
    }
}

async fn require_warehouse(c: &mut PgConnection, tenant: &str, warehouse: &str) -> Result<()> {
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM wms_warehouses WHERE tenant=$1 AND warehouse_id=$2)",
    )
    .bind(tenant)
    .bind(warehouse)
    .fetch_one(&mut *c)
    .await?;
    if !exists {
        return Err(Error::new(404, "Warehouse not found"));
    }
    Ok(())
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskInput {
    pub kind: Option<String>,
    pub priority: Option<i16>,
    pub zone: Option<String>,
    pub pack_station: Option<String>,
    pub sku: Option<String>,
    pub lot: Option<String>,
    pub from_location: Option<String>,
    pub to_location: Option<String>,
    pub quantity: Option<i64>,
    pub payload: Value,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateBatchRequest {
    pub kind: String,
    pub label: String,
    pub zone: Option<String>,
    pub pack_station: Option<String>,
    pub priority: Option<i16>,
    pub tasks: Vec<TaskInput>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListTasksQuery {
    pub batch_id: Option<String>,
    pub kind: Option<String>,
    pub status: Option<String>,
    pub zone: Option<String>,
    pub assigned_to: Option<String>,
    pub limit: Option<i64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClaimNextRequest {
    pub kind: Option<String>,
    pub zone: Option<String>,
    pub batch_id: Option<String>,
    pub lease_seconds: Option<i64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClaimRequest {
    pub lease_seconds: Option<i64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompleteRequest {
    pub request_id: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CancelRequest {
    pub reason: String,
}

fn task_json(row: &sqlx::postgres::PgRow) -> Result<Value> {
    Ok(json!({
        "id": row.try_get::<String, _>("id")?,
        "batch_id": row.try_get::<Option<String>, _>("batch_id")?,
        "kind": row.try_get::<String, _>("kind")?,
        "sequence": row.try_get::<i32, _>("sequence")?,
        "priority": row.try_get::<i16, _>("priority")?,
        "zone": row.try_get::<Option<String>, _>("zone")?,
        "pack_station": row.try_get::<Option<String>, _>("pack_station")?,
        "sku": row.try_get::<Option<String>, _>("sku")?,
        "lot": row.try_get::<Option<String>, _>("lot")?,
        "from_location": row.try_get::<Option<String>, _>("from_location")?,
        "to_location": row.try_get::<Option<String>, _>("to_location")?,
        "quantity": row.try_get::<Option<i64>, _>("quantity")?,
        "payload": row.try_get::<Value, _>("payload")?,
        "status": row.try_get::<String, _>("status")?,
        "assigned_to": row.try_get::<Option<String>, _>("assigned_to")?,
        "claimed_at": row.try_get::<Option<String>, _>("claimed_at")?,
        "lease_until": row.try_get::<Option<String>, _>("lease_until")?,
        "lease_expired": row.try_get::<bool, _>("lease_expired")?,
        "completed_by": row.try_get::<Option<String>, _>("completed_by")?,
        "completed_at": row.try_get::<Option<String>, _>("completed_at")?,
        "completed_request_id": row.try_get::<Option<String>, _>("completed_request_id")?,
        "cancel_reason": row.try_get::<Option<String>, _>("cancel_reason")?,
        "created_at": row.try_get::<String, _>("created_at")?,
    }))
}

const TASK_SELECT: &str = "id,batch_id,kind,sequence,priority,zone,pack_station,sku,lot,from_location,to_location,quantity,payload,status,assigned_to,
    to_char(claimed_at AT TIME ZONE 'UTC','YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"') AS claimed_at,
    to_char(lease_until AT TIME ZONE 'UTC','YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"') AS lease_until,
    (status='claimed' AND lease_until IS NOT NULL AND lease_until <= now()) AS lease_expired,
    completed_by,
    to_char(completed_at AT TIME ZONE 'UTC','YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"') AS completed_at,
    completed_request_id,cancel_reason,
    to_char(created_at AT TIME ZONE 'UTC','YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"') AS created_at";

pub async fn create_batch(
    State(app): State<App>,
    Extension(identity): Extension<Identity>,
    Path(warehouse): Path<String>,
    Json(input): Json<CreateBatchRequest>,
) -> Result<Json<Value>> {
    worker_role(&identity)?;
    if !KINDS.contains(&input.kind.as_str()) {
        return Err(Error::new(
            422,
            "Batch kind must be putaway, batch_pick, replenishment, cycle_count, or wave",
        ));
    }
    let label = bounded(&input.label, "Batch label")?;
    let batch_zone = opt_bounded(&input.zone, "Zone")?;
    let batch_station = opt_bounded(&input.pack_station, "Pack station")?;
    let batch_priority = input.priority.unwrap_or(10);
    if !(0..=100).contains(&batch_priority) {
        return Err(Error::new(422, "Priority must be 0–100"));
    }
    if input.tasks.is_empty() || input.tasks.len() > 500 {
        return Err(Error::new(422, "A work batch requires 1–500 tasks"));
    }
    let mut tx = app.store.pool.begin().await?;
    require_warehouse(&mut tx, &identity.tenant, &warehouse).await?;
    let batch_id = domain::id();
    sqlx::query(
        "INSERT INTO wms_work_batches(tenant,warehouse_id,id,kind,label,zone,pack_station,priority,created_by)
         VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9)",
    )
    .bind(&identity.tenant)
    .bind(&warehouse)
    .bind(&batch_id)
    .bind(&input.kind)
    .bind(&label)
    .bind(&batch_zone)
    .bind(&batch_station)
    .bind(batch_priority)
    .bind(&identity.actor)
    .execute(&mut *tx)
    .await?;

    let mut created_ids = Vec::with_capacity(input.tasks.len());
    for (idx, task) in input.tasks.iter().enumerate() {
        let kind = task.kind.as_deref().unwrap_or(&input.kind);
        if !KINDS.contains(&kind) {
            return Err(Error::new(422, "Invalid work task kind"));
        }
        let priority = task.priority.unwrap_or(batch_priority);
        if !(0..=100).contains(&priority) {
            return Err(Error::new(422, "Task priority must be 0–100"));
        }
        if task.quantity.is_some_and(|q| !(1..=1_000_000).contains(&q)) {
            return Err(Error::new(422, "Task quantity must be 1–1,000,000"));
        }
        if !task.payload.is_object() {
            return Err(Error::new(422, "Task payload must be a JSON object"));
        }
        let zone = opt_bounded(&task.zone, "Task zone")?.or_else(|| batch_zone.clone());
        let station =
            opt_bounded(&task.pack_station, "Pack station")?.or_else(|| batch_station.clone());
        let sku = opt_bounded(&task.sku, "SKU")?;
        let lot = opt_bounded(&task.lot, "Lot")?;
        let from_location = opt_bounded(&task.from_location, "From location")?;
        let to_location = opt_bounded(&task.to_location, "To location")?;
        let task_id = domain::id();
        sqlx::query(
            "INSERT INTO wms_wave_tasks(tenant,warehouse_id,id,batch_id,kind,sequence,priority,zone,pack_station,sku,lot,from_location,to_location,quantity,payload)
             VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15)",
        )
        .bind(&identity.tenant)
        .bind(&warehouse)
        .bind(&task_id)
        .bind(&batch_id)
        .bind(kind)
        .bind(idx as i32)
        .bind(priority)
        .bind(&zone)
        .bind(&station)
        .bind(&sku)
        .bind(&lot)
        .bind(&from_location)
        .bind(&to_location)
        .bind(task.quantity)
        .bind(&task.payload)
        .execute(&mut *tx)
        .await?;
        created_ids.push(task_id);
    }
    tx.commit().await?;
    Ok(Json(json!({
        "schema_version": 1,
        "warehouse_id": warehouse,
        "batch_id": batch_id,
        "kind": input.kind,
        "label": label,
        "task_count": created_ids.len(),
        "task_ids": created_ids,
    })))
}

pub async fn list_batches(
    State(app): State<App>,
    Extension(identity): Extension<Identity>,
    Path(warehouse): Path<String>,
) -> Result<Json<Value>> {
    let mut tx = app.store.pool.begin().await?;
    require_warehouse(&mut tx, &identity.tenant, &warehouse).await?;
    let rows = sqlx::query(
        "SELECT b.id,b.kind,b.label,b.zone,b.pack_station,b.priority,b.status,b.created_by,
          to_char(b.created_at AT TIME ZONE 'UTC','YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"') AS created_at,
          count(t.id)::bigint AS total_tasks,
          count(t.id) FILTER (WHERE t.status='open' OR (t.status='claimed' AND t.lease_until<=now()))::bigint AS open_tasks,
          count(t.id) FILTER (WHERE t.status='claimed' AND (t.lease_until IS NULL OR t.lease_until>now()))::bigint AS claimed_tasks,
          count(t.id) FILTER (WHERE t.status='completed')::bigint AS completed_tasks,
          count(t.id) FILTER (WHERE t.status='cancelled')::bigint AS cancelled_tasks
         FROM wms_work_batches b
         LEFT JOIN wms_wave_tasks t ON t.tenant=b.tenant AND t.warehouse_id=b.warehouse_id AND t.batch_id=b.id
         WHERE b.tenant=$1 AND b.warehouse_id=$2
         GROUP BY b.tenant,b.warehouse_id,b.id
         ORDER BY b.created_at DESC
         LIMIT 100",
    )
    .bind(&identity.tenant)
    .bind(&warehouse)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    let batches: Vec<Value> = rows
        .into_iter()
        .map(|r| {
            Ok(json!({
                "id": r.try_get::<String, _>("id")?,
                "kind": r.try_get::<String, _>("kind")?,
                "label": r.try_get::<String, _>("label")?,
                "zone": r.try_get::<Option<String>, _>("zone")?,
                "pack_station": r.try_get::<Option<String>, _>("pack_station")?,
                "priority": r.try_get::<i16, _>("priority")?,
                "status": r.try_get::<String, _>("status")?,
                "created_by": r.try_get::<String, _>("created_by")?,
                "created_at": r.try_get::<String, _>("created_at")?,
                "counts": {
                    "total": r.try_get::<i64, _>("total_tasks")?,
                    "open": r.try_get::<i64, _>("open_tasks")?,
                    "claimed": r.try_get::<i64, _>("claimed_tasks")?,
                    "completed": r.try_get::<i64, _>("completed_tasks")?,
                    "cancelled": r.try_get::<i64, _>("cancelled_tasks")?,
                }
            }))
        })
        .collect::<Result<_>>()?;
    Ok(Json(json!({
        "schema_version": 1,
        "warehouse_id": warehouse,
        "batches": batches,
    })))
}

pub async fn list_tasks(
    State(app): State<App>,
    Extension(identity): Extension<Identity>,
    Path(warehouse): Path<String>,
    Query(q): Query<ListTasksQuery>,
) -> Result<Json<Value>> {
    let limit = q.limit.unwrap_or(100);
    if !(1..=200).contains(&limit) {
        return Err(Error::new(422, "Limit must be 1–200"));
    }
    let mut tx = app.store.pool.begin().await?;
    require_warehouse(&mut tx, &identity.tenant, &warehouse).await?;
    let sql = format!(
        "SELECT {TASK_SELECT}
         FROM wms_wave_tasks
         WHERE tenant=$1 AND warehouse_id=$2
          AND ($3::text IS NULL OR batch_id=$3)
          AND ($4::text IS NULL OR kind=$4)
          AND ($5::text IS NULL OR status=$5)
          AND ($6::text IS NULL OR zone=$6)
          AND ($7::text IS NULL OR assigned_to=$7)
         ORDER BY priority ASC, sequence ASC, created_at ASC
         LIMIT $8"
    );
    let rows = sqlx::query(&sql)
        .bind(&identity.tenant)
        .bind(&warehouse)
        .bind(q.batch_id.as_deref())
        .bind(q.kind.as_deref())
        .bind(q.status.as_deref())
        .bind(q.zone.as_deref())
        .bind(q.assigned_to.as_deref())
        .bind(limit)
        .fetch_all(&mut *tx)
        .await?;
    tx.commit().await?;
    let tasks: Vec<Value> = rows.iter().map(task_json).collect::<Result<_>>()?;
    Ok(Json(json!({
        "schema_version": 1,
        "warehouse_id": warehouse,
        "tasks": tasks,
    })))
}

pub async fn claim_next(
    State(app): State<App>,
    Extension(identity): Extension<Identity>,
    Path(warehouse): Path<String>,
    Json(input): Json<ClaimNextRequest>,
) -> Result<Json<Value>> {
    worker_role(&identity)?;
    let lease_seconds = input.lease_seconds.unwrap_or(900);
    if !(60..=3600).contains(&lease_seconds) {
        return Err(Error::new(422, "lease_seconds must be 60–3600"));
    }
    let mut tx = app.store.pool.begin().await?;
    require_warehouse(&mut tx, &identity.tenant, &warehouse).await?;
    let selected: Option<String> = sqlx::query_scalar(
        "SELECT id FROM wms_wave_tasks
         WHERE tenant=$1 AND warehouse_id=$2
          AND (status='open' OR (status='claimed' AND lease_until <= now()))
          AND ($3::text IS NULL OR kind=$3)
          AND ($4::text IS NULL OR zone=$4)
          AND ($5::text IS NULL OR batch_id=$5)
         ORDER BY priority ASC, sequence ASC, created_at ASC
         FOR UPDATE SKIP LOCKED
         LIMIT 1",
    )
    .bind(&identity.tenant)
    .bind(&warehouse)
    .bind(input.kind.as_deref())
    .bind(input.zone.as_deref())
    .bind(input.batch_id.as_deref())
    .fetch_optional(&mut *tx)
    .await?;
    let Some(task_id) = selected else {
        tx.commit().await?;
        return Ok(Json(json!({
            "schema_version": 1,
            "warehouse_id": warehouse,
            "claimed": false,
            "task": Value::Null,
        })));
    };
    let update_sql = format!(
        "UPDATE wms_wave_tasks
         SET status='claimed',assigned_to=$4,claimed_at=now(),
             lease_until=now()+($5::bigint * interval '1 second'),updated_at=now()
         WHERE tenant=$1 AND warehouse_id=$2 AND id=$3
         RETURNING {TASK_SELECT}"
    );
    let row = sqlx::query(&update_sql)
        .bind(&identity.tenant)
        .bind(&warehouse)
        .bind(&task_id)
        .bind(&identity.actor)
        .bind(lease_seconds)
        .fetch_one(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(Json(json!({
        "schema_version": 1,
        "warehouse_id": warehouse,
        "claimed": true,
        "task": task_json(&row)?,
    })))
}

pub async fn claim_task(
    State(app): State<App>,
    Extension(identity): Extension<Identity>,
    Path((warehouse, id)): Path<(String, String)>,
    Json(input): Json<ClaimRequest>,
) -> Result<Json<Value>> {
    worker_role(&identity)?;
    let lease_seconds = input.lease_seconds.unwrap_or(900);
    if !(60..=3600).contains(&lease_seconds) {
        return Err(Error::new(422, "lease_seconds must be 60–3600"));
    }
    let mut tx = app.store.pool.begin().await?;
    require_warehouse(&mut tx, &identity.tenant, &warehouse).await?;
    let current = sqlx::query(
        "SELECT status,assigned_to,(lease_until IS NOT NULL AND lease_until > now()) AS lease_active
         FROM wms_wave_tasks WHERE tenant=$1 AND warehouse_id=$2 AND id=$3 FOR UPDATE",
    )
    .bind(&identity.tenant)
    .bind(&warehouse)
    .bind(&id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| Error::new(404, "Work task not found"))?;
    let status: String = current.try_get("status")?;
    let assigned: Option<String> = current.try_get("assigned_to")?;
    let lease_active: bool = current.try_get("lease_active")?;
    if status == "completed" || status == "cancelled" {
        return Err(Error::new(409, "Work task is already closed"));
    }
    if status == "claimed" && lease_active && assigned.as_deref() != Some(identity.actor.as_str()) {
        return Err(Error::new(
            409,
            "Work task is currently claimed by another operator",
        ));
    }
    let update_sql = format!(
        "UPDATE wms_wave_tasks
         SET status='claimed',assigned_to=$4,claimed_at=now(),
             lease_until=now()+($5::bigint * interval '1 second'),updated_at=now()
         WHERE tenant=$1 AND warehouse_id=$2 AND id=$3
         RETURNING {TASK_SELECT}"
    );
    let row = sqlx::query(&update_sql)
        .bind(&identity.tenant)
        .bind(&warehouse)
        .bind(&id)
        .bind(&identity.actor)
        .bind(lease_seconds)
        .fetch_one(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(Json(task_json(&row)?))
}

pub async fn release_task(
    State(app): State<App>,
    Extension(identity): Extension<Identity>,
    Path((warehouse, id)): Path<(String, String)>,
) -> Result<Json<Value>> {
    worker_role(&identity)?;
    let mut tx = app.store.pool.begin().await?;
    require_warehouse(&mut tx, &identity.tenant, &warehouse).await?;
    let current = sqlx::query(
        "SELECT status,assigned_to FROM wms_wave_tasks
         WHERE tenant=$1 AND warehouse_id=$2 AND id=$3 FOR UPDATE",
    )
    .bind(&identity.tenant)
    .bind(&warehouse)
    .bind(&id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| Error::new(404, "Work task not found"))?;
    let status: String = current.try_get("status")?;
    let assigned: Option<String> = current.try_get("assigned_to")?;
    if status != "claimed" {
        return Err(Error::new(409, "Only claimed tasks can be released"));
    }
    if identity.role != "admin" && assigned.as_deref() != Some(identity.actor.as_str()) {
        return Err(Error::new(
            403,
            "Only the assigned operator or an administrator can release this task",
        ));
    }
    let update_sql = format!(
        "UPDATE wms_wave_tasks
         SET status='open',assigned_to=NULL,claimed_at=NULL,lease_until=NULL,updated_at=now()
         WHERE tenant=$1 AND warehouse_id=$2 AND id=$3
         RETURNING {TASK_SELECT}"
    );
    let row = sqlx::query(&update_sql)
        .bind(&identity.tenant)
        .bind(&warehouse)
        .bind(&id)
        .fetch_one(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(Json(task_json(&row)?))
}

async fn sync_batch_status(
    c: &mut PgConnection,
    tenant: &str,
    warehouse: &str,
    batch_id: &Option<String>,
) -> Result<()> {
    let Some(batch_id) = batch_id else {
        return Ok(());
    };
    let open: i64 = sqlx::query_scalar(
        "SELECT count(*)::bigint FROM wms_wave_tasks
         WHERE tenant=$1 AND warehouse_id=$2 AND batch_id=$3 AND status IN('open','claimed')",
    )
    .bind(tenant)
    .bind(warehouse)
    .bind(batch_id)
    .fetch_one(&mut *c)
    .await?;
    if open == 0 {
        sqlx::query(
            "UPDATE wms_work_batches SET status='completed'
             WHERE tenant=$1 AND warehouse_id=$2 AND id=$3 AND status='open'",
        )
        .bind(tenant)
        .bind(warehouse)
        .bind(batch_id)
        .execute(&mut *c)
        .await?;
    }
    Ok(())
}

pub async fn complete_task(
    State(app): State<App>,
    Extension(identity): Extension<Identity>,
    Path((warehouse, id)): Path<(String, String)>,
    Json(input): Json<CompleteRequest>,
) -> Result<Json<Value>> {
    worker_role(&identity)?;
    let mut tx = app.store.pool.begin().await?;
    require_warehouse(&mut tx, &identity.tenant, &warehouse).await?;
    let current = sqlx::query(
        "SELECT status,assigned_to,batch_id FROM wms_wave_tasks
         WHERE tenant=$1 AND warehouse_id=$2 AND id=$3 FOR UPDATE",
    )
    .bind(&identity.tenant)
    .bind(&warehouse)
    .bind(&id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| Error::new(404, "Work task not found"))?;
    let status: String = current.try_get("status")?;
    let assigned: Option<String> = current.try_get("assigned_to")?;
    let batch_id: Option<String> = current.try_get("batch_id")?;
    if status == "completed" || status == "cancelled" {
        return Err(Error::new(409, "Work task is already closed"));
    }
    if status == "claimed"
        && identity.role != "admin"
        && assigned.as_deref() != Some(identity.actor.as_str())
    {
        return Err(Error::new(
            403,
            "Only the assigned operator or an administrator can complete this task",
        ));
    }
    let req_id = opt_bounded(&input.request_id, "Command request ID")?;
    if let Some(ref rid) = req_id {
        let committed: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM wms_commands WHERE tenant=$1 AND warehouse_id=$2 AND request_id=$3)",
        )
        .bind(&identity.tenant)
        .bind(&warehouse)
        .bind(rid)
        .fetch_one(&mut *tx)
        .await?;
        if !committed {
            return Err(Error::new(
                422,
                "Supplied request_id does not match a committed command in this warehouse",
            ));
        }
    }
    let update_sql = format!(
        "UPDATE wms_wave_tasks
         SET status='completed',completed_by=$4,completed_at=now(),
             completed_request_id=$5,lease_until=NULL,updated_at=now()
         WHERE tenant=$1 AND warehouse_id=$2 AND id=$3
         RETURNING {TASK_SELECT}"
    );
    let row = sqlx::query(&update_sql)
        .bind(&identity.tenant)
        .bind(&warehouse)
        .bind(&id)
        .bind(&identity.actor)
        .bind(&req_id)
        .fetch_one(&mut *tx)
        .await?;
    sync_batch_status(&mut tx, &identity.tenant, &warehouse, &batch_id).await?;
    tx.commit().await?;
    Ok(Json(task_json(&row)?))
}

pub async fn cancel_task(
    State(app): State<App>,
    Extension(identity): Extension<Identity>,
    Path((warehouse, id)): Path<(String, String)>,
    Json(input): Json<CancelRequest>,
) -> Result<Json<Value>> {
    worker_role(&identity)?;
    let reason = bounded(&input.reason, "Cancel reason")?;
    let mut tx = app.store.pool.begin().await?;
    require_warehouse(&mut tx, &identity.tenant, &warehouse).await?;
    let current = sqlx::query(
        "SELECT status,batch_id FROM wms_wave_tasks
         WHERE tenant=$1 AND warehouse_id=$2 AND id=$3 FOR UPDATE",
    )
    .bind(&identity.tenant)
    .bind(&warehouse)
    .bind(&id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| Error::new(404, "Work task not found"))?;
    let status: String = current.try_get("status")?;
    let batch_id: Option<String> = current.try_get("batch_id")?;
    if status == "completed" || status == "cancelled" {
        return Err(Error::new(409, "Work task is already closed"));
    }
    let update_sql = format!(
        "UPDATE wms_wave_tasks
         SET status='cancelled',cancel_reason=$4,lease_until=NULL,updated_at=now()
         WHERE tenant=$1 AND warehouse_id=$2 AND id=$3
         RETURNING {TASK_SELECT}"
    );
    let row = sqlx::query(&update_sql)
        .bind(&identity.tenant)
        .bind(&warehouse)
        .bind(&id)
        .bind(&reason)
        .fetch_one(&mut *tx)
        .await?;
    sync_batch_status(&mut tx, &identity.tenant, &warehouse, &batch_id).await?;
    tx.commit().await?;
    Ok(Json(task_json(&row)?))
}
