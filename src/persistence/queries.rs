//! Paginated, filterable operational read endpoints so large facilities never
//! have to load monolithic snapshots just to browse catalog, bins, stock, orders
//! or receipts.
use super::{decode, Error, Result, Store};
use crate::domain::{Location, Product, Stock, Warehouse};
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::{PgConnection, Row};

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StockPageQuery {
    pub sku: Option<String>,
    pub location: Option<String>,
    pub zone: Option<String>,
    #[serde(default)]
    pub nonzero_only: bool,
    pub after: Option<String>,
    pub limit: Option<i64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProductPageQuery {
    pub q: Option<String>,
    pub category: Option<String>,
    #[serde(default)]
    pub include_inactive: bool,
    pub after: Option<String>,
    pub limit: Option<i64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LocationPageQuery {
    pub zone: Option<String>,
    pub kind: Option<String>,
    #[serde(default)]
    pub include_inactive: bool,
    pub after: Option<String>,
    pub limit: Option<i64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OrderPageQuery {
    pub status: Option<String>,
    pub priority: Option<String>,
    pub q: Option<String>,
    pub before: Option<i64>,
    pub limit: Option<i64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReceiptPageQuery {
    pub status: Option<String>,
    pub q: Option<String>,
    pub before: Option<i64>,
    pub limit: Option<i64>,
}

fn check_limit(limit: Option<i64>, default: i64, max: i64) -> Result<i64> {
    let value = limit.unwrap_or(default);
    if !(1..=max).contains(&value) {
        return Err(Error::new(
            422,
            format!("Limit must be between 1 and {max}"),
        ));
    }
    Ok(value)
}

async fn warehouse_version(c: &mut PgConnection, tenant: &str, warehouse: &str) -> Result<i64> {
    sqlx::query_scalar("SELECT version FROM wms_warehouses WHERE tenant=$1 AND warehouse_id=$2")
        .bind(tenant)
        .bind(warehouse)
        .fetch_optional(&mut *c)
        .await?
        .ok_or_else(|| Error::new(404, "Warehouse not found"))
}

impl Store {
    pub async fn summary(&self, t: &str, w: &str) -> Result<Value> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
            .execute(&mut *tx)
            .await?;
        let head = sqlx::query(
            "SELECT metadata,version FROM wms_warehouses WHERE tenant=$1 AND warehouse_id=$2",
        )
        .bind(t)
        .bind(w)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| Error::new(404, "Warehouse not found"))?;
        let warehouse: Warehouse = decode(head.try_get("metadata")?)?;
        let version: i64 = head.try_get("version")?;
        let counts = sqlx::query(
            "SELECT
              (SELECT count(*)::bigint FROM wms_products WHERE tenant=$1 AND warehouse_id=$2) AS products,
              (SELECT count(*)::bigint FROM wms_locations WHERE tenant=$1 AND warehouse_id=$2) AS locations,
              (SELECT count(*)::bigint FROM wms_stock WHERE tenant=$1 AND warehouse_id=$2 AND (on_hand>0 OR reserved>0)) AS active_stock_buckets,
              (SELECT COALESCE(sum(on_hand),0)::bigint FROM wms_stock WHERE tenant=$1 AND warehouse_id=$2) AS total_on_hand,
              (SELECT COALESCE(sum(reserved),0)::bigint FROM wms_stock WHERE tenant=$1 AND warehouse_id=$2) AS total_reserved,
              (SELECT count(*)::bigint FROM wms_orders WHERE tenant=$1 AND warehouse_id=$2 AND status NOT IN('shipped','cancelled','closed_partial')) AS open_orders,
              (SELECT count(*)::bigint FROM wms_receipts WHERE tenant=$1 AND warehouse_id=$2 AND status NOT IN('received','cancelled')) AS open_receipts,
              (SELECT count(*)::bigint FROM wms_exceptions WHERE tenant=$1 AND warehouse_id=$2 AND status='open') AS open_exceptions",
        )
        .bind(t)
        .bind(w)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(json!({
            "schema_version": 1,
            "warehouse": warehouse,
            "version": version,
            "counts": {
                "products": counts.try_get::<i64, _>("products")?,
                "locations": counts.try_get::<i64, _>("locations")?,
                "active_stock_buckets": counts.try_get::<i64, _>("active_stock_buckets")?,
                "total_on_hand": counts.try_get::<i64, _>("total_on_hand")?,
                "total_reserved": counts.try_get::<i64, _>("total_reserved")?,
                "open_orders": counts.try_get::<i64, _>("open_orders")?,
                "open_receipts": counts.try_get::<i64, _>("open_receipts")?,
                "open_exceptions": counts.try_get::<i64, _>("open_exceptions")?,
            }
        }))
    }

    pub async fn page_stocks(&self, t: &str, w: &str, q: &StockPageQuery) -> Result<Value> {
        let limit = check_limit(q.limit, 100, 200)?;
        let after: Option<(String, String, String)> = match &q.after {
            Some(raw) if !raw.is_empty() => {
                let parts: Vec<String> = serde_json::from_str(raw)
                    .map_err(|_| Error::new(422, "Invalid stock page cursor"))?;
                if parts.len() != 3 {
                    return Err(Error::new(422, "Invalid stock page cursor"));
                }
                Some((parts[0].clone(), parts[1].clone(), parts[2].clone()))
            }
            _ => None,
        };
        let mut tx = self.pool.begin().await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
            .execute(&mut *tx)
            .await?;
        let version = warehouse_version(&mut tx, t, w).await?;
        let rows = sqlx::query(
            "SELECT s.sku,s.lot,s.location,s.on_hand,s.reserved
             FROM wms_stock s
             JOIN wms_locations l ON l.tenant=s.tenant AND l.warehouse_id=s.warehouse_id AND l.code=s.location
             WHERE s.tenant=$1 AND s.warehouse_id=$2
              AND ($3::text IS NULL OR s.sku=$3)
              AND ($4::text IS NULL OR s.location=$4)
              AND ($5::text IS NULL OR l.data->>'zone'=$5)
              AND (NOT $6 OR s.on_hand>0 OR s.reserved>0)
              AND ($7::text IS NULL OR (s.sku,s.lot,s.location) > ($7,$8,$9))
             ORDER BY s.sku,s.lot,s.location
             LIMIT $10",
        )
        .bind(t)
        .bind(w)
        .bind(q.sku.as_deref())
        .bind(q.location.as_deref())
        .bind(q.zone.as_deref())
        .bind(q.nonzero_only)
        .bind(after.as_ref().map(|a| a.0.as_str()))
        .bind(after.as_ref().map(|a| a.1.as_str()))
        .bind(after.as_ref().map(|a| a.2.as_str()))
        .bind(limit + 1)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        let has_more = rows.len() > limit as usize;
        let items: Vec<Stock> = rows
            .into_iter()
            .take(limit as usize)
            .map(|r| {
                Ok(Stock {
                    sku: r.try_get("sku")?,
                    lot: r.try_get("lot")?,
                    location: r.try_get("location")?,
                    on_hand: r.try_get("on_hand")?,
                    reserved: r.try_get("reserved")?,
                })
            })
            .collect::<Result<_>>()?;
        let next_after = if has_more {
            items
                .last()
                .map(|s| json!([s.sku, s.lot, s.location]).to_string())
        } else {
            None
        };
        Ok(json!({
            "schema_version": 1,
            "warehouse_id": w,
            "version": version,
            "items": items,
            "next_after": next_after,
        }))
    }

    pub async fn page_products(&self, t: &str, w: &str, q: &ProductPageQuery) -> Result<Value> {
        let limit = check_limit(q.limit, 100, 200)?;
        let search = q.q.as_deref().map(str::trim).filter(|s| !s.is_empty());
        let mut tx = self.pool.begin().await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
            .execute(&mut *tx)
            .await?;
        let version = warehouse_version(&mut tx, t, w).await?;
        let rows = sqlx::query(
            "SELECT sku,data
             FROM wms_products
             WHERE tenant=$1 AND warehouse_id=$2
              AND ($3::text IS NULL OR data->>'category'=$3)
              AND ($4::boolean OR COALESCE((data->>'inactive')::boolean,false)=false)
              AND ($5::text IS NULL OR position(lower($5) in lower(sku || ' ' || COALESCE(data->>'name','')))>0)
              AND ($6::text IS NULL OR sku>$6)
             ORDER BY sku
             LIMIT $7",
        )
        .bind(t)
        .bind(w)
        .bind(q.category.as_deref())
        .bind(q.include_inactive)
        .bind(search)
        .bind(q.after.as_deref().filter(|s| !s.is_empty()))
        .bind(limit + 1)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        let has_more = rows.len() > limit as usize;
        let items: Vec<Product> = rows
            .into_iter()
            .take(limit as usize)
            .map(|r| decode(r.get("data")))
            .collect::<Result<_>>()?;
        let next_after = if has_more {
            items.last().map(|p| p.sku.clone())
        } else {
            None
        };
        Ok(json!({
            "schema_version": 1,
            "warehouse_id": w,
            "version": version,
            "items": items,
            "next_after": next_after,
        }))
    }

    pub async fn page_locations(&self, t: &str, w: &str, q: &LocationPageQuery) -> Result<Value> {
        let limit = check_limit(q.limit, 100, 200)?;
        let mut tx = self.pool.begin().await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
            .execute(&mut *tx)
            .await?;
        let version = warehouse_version(&mut tx, t, w).await?;
        let rows = sqlx::query(
            "SELECT code,data
             FROM wms_locations
             WHERE tenant=$1 AND warehouse_id=$2
              AND ($3::text IS NULL OR data->>'zone'=$3)
              AND ($4::text IS NULL OR kind=$4)
              AND ($5::boolean OR COALESCE((data->>'inactive')::boolean,false)=false)
              AND ($6::text IS NULL OR code>$6)
             ORDER BY code
             LIMIT $7",
        )
        .bind(t)
        .bind(w)
        .bind(q.zone.as_deref())
        .bind(q.kind.as_deref())
        .bind(q.include_inactive)
        .bind(q.after.as_deref().filter(|s| !s.is_empty()))
        .bind(limit + 1)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        let has_more = rows.len() > limit as usize;
        let items: Vec<Location> = rows
            .into_iter()
            .take(limit as usize)
            .map(|r| decode(r.get("data")))
            .collect::<Result<_>>()?;
        let next_after = if has_more {
            items.last().map(|l| l.code.clone())
        } else {
            None
        };
        Ok(json!({
            "schema_version": 1,
            "warehouse_id": w,
            "version": version,
            "items": items,
            "next_after": next_after,
        }))
    }

    pub async fn page_orders(&self, t: &str, w: &str, q: &OrderPageQuery) -> Result<Value> {
        let limit = check_limit(q.limit, 50, 100)?;
        if q.before.is_some_and(|b| b < 1) {
            return Err(Error::new(422, "Cursor before must be positive"));
        }
        let search = q.q.as_deref().map(str::trim).filter(|s| !s.is_empty());
        let mut tx = self.pool.begin().await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
            .execute(&mut *tx)
            .await?;
        let version = warehouse_version(&mut tx, t, w).await?;
        let rows = sqlx::query(
            "SELECT seq,data
             FROM wms_orders
             WHERE tenant=$1 AND warehouse_id=$2
              AND ($3::text IS NULL OR status=$3)
              AND ($4::text IS NULL OR data->>'priority'=$4)
              AND ($5::text IS NULL OR position(lower($5) in lower(reference || ' ' || COALESCE(data->>'customer','') || ' ' || COALESCE(source_order_id,'')))>0)
              AND seq<$6
             ORDER BY seq DESC
             LIMIT $7",
        )
        .bind(t)
        .bind(w)
        .bind(q.status.as_deref())
        .bind(q.priority.as_deref())
        .bind(search)
        .bind(q.before.unwrap_or(i64::MAX))
        .bind(limit + 1)
        .fetch_all(&mut *tx)
        .await?;
        let has_more = rows.len() > limit as usize;
        let raw: Vec<Value> = rows
            .iter()
            .take(limit as usize)
            .map(|r| r.get("data"))
            .collect();
        let canonical = Self::canonical_records(&mut tx, t, w, "orders", raw).await?;
        let next_before = if has_more {
            rows.get(limit as usize - 1).map(|r| r.get::<i64, _>("seq"))
        } else {
            None
        };
        tx.commit().await?;
        Ok(json!({
            "schema_version": 1,
            "warehouse_id": w,
            "version": version,
            "items": canonical,
            "next_before": next_before,
        }))
    }

    pub async fn page_receipts(&self, t: &str, w: &str, q: &ReceiptPageQuery) -> Result<Value> {
        let limit = check_limit(q.limit, 50, 100)?;
        if q.before.is_some_and(|b| b < 1) {
            return Err(Error::new(422, "Cursor before must be positive"));
        }
        let search = q.q.as_deref().map(str::trim).filter(|s| !s.is_empty());
        let mut tx = self.pool.begin().await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
            .execute(&mut *tx)
            .await?;
        let version = warehouse_version(&mut tx, t, w).await?;
        let rows = sqlx::query(
            "SELECT seq,data
             FROM wms_receipts
             WHERE tenant=$1 AND warehouse_id=$2
              AND ($3::text IS NULL OR status=$3)
              AND ($4::text IS NULL OR position(lower($4) in lower(reference || ' ' || COALESCE(data->>'supplier','')))>0)
              AND seq<$5
             ORDER BY seq DESC
             LIMIT $6",
        )
        .bind(t)
        .bind(w)
        .bind(q.status.as_deref())
        .bind(search)
        .bind(q.before.unwrap_or(i64::MAX))
        .bind(limit + 1)
        .fetch_all(&mut *tx)
        .await?;
        let has_more = rows.len() > limit as usize;
        let raw: Vec<Value> = rows
            .iter()
            .take(limit as usize)
            .map(|r| r.get("data"))
            .collect();
        let canonical = Self::canonical_records(&mut tx, t, w, "receipts", raw).await?;
        let next_before = if has_more {
            rows.get(limit as usize - 1).map(|r| r.get::<i64, _>("seq"))
        } else {
            None
        };
        tx.commit().await?;
        Ok(json!({
            "schema_version": 1,
            "warehouse_id": w,
            "version": version,
            "items": canonical,
            "next_before": next_before,
        }))
    }
}
