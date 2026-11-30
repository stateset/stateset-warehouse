-- A+ floor execution tables (claimable work queues, two-stage blind cycle count
-- observations & supervisor approvals, return QC dispositions) and O(active)
-- serial commit-time custody validation eliminating O(lifetime shipped) scans.

-- 1. Persisted claimable work batches & tasks (waves, putaway, batch pick,
--    replenishment, cycle counts). Final stock mutations still go through the
--    exact canonical command journal.
CREATE TABLE wms_work_batches (
 tenant TEXT NOT NULL,
 warehouse_id TEXT NOT NULL,
 id TEXT NOT NULL,
 kind TEXT NOT NULL CHECK(kind IN('putaway','batch_pick','replenishment','cycle_count','wave')),
 label TEXT NOT NULL CHECK(octet_length(label) BETWEEN 1 AND 240 AND label=btrim(label) AND label!~'[[:cntrl:]]'),
 zone TEXT CHECK(zone IS NULL OR (octet_length(zone) BETWEEN 1 AND 240 AND zone=btrim(zone) AND zone!~'[[:cntrl:]]')),
 pack_station TEXT CHECK(pack_station IS NULL OR (octet_length(pack_station) BETWEEN 1 AND 240 AND pack_station=btrim(pack_station) AND pack_station!~'[[:cntrl:]]')),
 priority SMALLINT NOT NULL DEFAULT 10 CHECK(priority BETWEEN 0 AND 100),
 status TEXT NOT NULL DEFAULT 'open' CHECK(status IN('open','completed','cancelled')),
 created_by TEXT NOT NULL CHECK(length(btrim(created_by))>0),
 created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
 PRIMARY KEY(tenant,warehouse_id,id),
 FOREIGN KEY(tenant,warehouse_id) REFERENCES wms_warehouses(tenant,warehouse_id)
);

CREATE TABLE wms_wave_tasks (
 tenant TEXT NOT NULL,
 warehouse_id TEXT NOT NULL,
 id TEXT NOT NULL,
 batch_id TEXT,
 kind TEXT NOT NULL CHECK(kind IN('putaway','batch_pick','replenishment','cycle_count','wave')),
 sequence INT NOT NULL DEFAULT 0 CHECK(sequence>=0),
 priority SMALLINT NOT NULL DEFAULT 10 CHECK(priority BETWEEN 0 AND 100),
 zone TEXT,
 pack_station TEXT,
 sku TEXT,
 lot TEXT,
 from_location TEXT,
 to_location TEXT,
 quantity BIGINT CHECK(quantity IS NULL OR quantity BETWEEN 1 AND 1000000),
 payload JSONB NOT NULL,
 status TEXT NOT NULL DEFAULT 'open' CHECK(status IN('open','claimed','completed','cancelled')),
 assigned_to TEXT,
 claimed_at TIMESTAMPTZ,
 lease_until TIMESTAMPTZ,
 completed_by TEXT,
 completed_at TIMESTAMPTZ,
 completed_request_id TEXT,
 cancel_reason TEXT,
 created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
 updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
 PRIMARY KEY(tenant,warehouse_id,id),
 FOREIGN KEY(tenant,warehouse_id) REFERENCES wms_warehouses(tenant,warehouse_id),
 FOREIGN KEY(tenant,warehouse_id,batch_id) REFERENCES wms_work_batches(tenant,warehouse_id,id)
);

CREATE INDEX wms_wave_tasks_claim_idx
 ON wms_wave_tasks(tenant,warehouse_id,kind,priority,sequence,created_at)
 WHERE status IN('open','claimed');
CREATE INDEX wms_wave_tasks_batch_idx
 ON wms_wave_tasks(tenant,warehouse_id,batch_id,sequence);
CREATE INDEX wms_wave_tasks_assigned_idx
 ON wms_wave_tasks(tenant,warehouse_id,assigned_to)
 WHERE status='claimed';

-- 2. Two-stage blind cycle count observations: operators record physical counts
--    without needing admin stock-adjustment privileges; zero-variance counts are
--    auto-verified while variances wait in a supervisor approval queue that
--    executes the canonical CountStock command on approval.
CREATE TABLE wms_count_observations (
 tenant TEXT NOT NULL,
 warehouse_id TEXT NOT NULL,
 id TEXT NOT NULL,
 sku TEXT NOT NULL,
 lot TEXT NOT NULL,
 location TEXT NOT NULL,
 counted BIGINT NOT NULL CHECK(counted BETWEEN 0 AND 1000000000),
 expected_on_hand BIGINT NOT NULL CHECK(expected_on_hand>=0),
 variance BIGINT NOT NULL,
 reason TEXT NOT NULL CHECK(octet_length(reason) BETWEEN 1 AND 240 AND reason=btrim(reason) AND reason!~'[[:cntrl:]]'),
 observed_by TEXT NOT NULL CHECK(length(btrim(observed_by))>0),
 observed_at TIMESTAMPTZ NOT NULL DEFAULT now(),
 status TEXT NOT NULL CHECK(status IN('verified_match','pending_approval','approved','rejected')),
 reviewed_by TEXT,
 reviewed_at TIMESTAMPTZ,
 review_reason TEXT,
 command_request_id TEXT,
 work_task_id TEXT,
 PRIMARY KEY(tenant,warehouse_id,id),
 FOREIGN KEY(tenant,warehouse_id) REFERENCES wms_warehouses(tenant,warehouse_id),
 FOREIGN KEY(tenant,warehouse_id,sku) REFERENCES wms_products(tenant,warehouse_id,sku),
 FOREIGN KEY(tenant,warehouse_id,location) REFERENCES wms_locations(tenant,warehouse_id,code)
);

CREATE INDEX wms_count_observations_status_idx
 ON wms_count_observations(tenant,warehouse_id,status,observed_at DESC);

-- 3. Return QC dispositions: formal append-only inspection ledger for received
--    customer return lines (restock, quarantine, refurbish, scrap).
CREATE TABLE wms_return_dispositions (
 tenant TEXT NOT NULL,
 warehouse_id TEXT NOT NULL,
 id TEXT NOT NULL,
 receipt_id TEXT NOT NULL,
 line_id TEXT NOT NULL,
 disposition TEXT NOT NULL CHECK(disposition IN('restock','quarantine','refurbish','scrap')),
 quantity BIGINT NOT NULL CHECK(quantity BETWEEN 1 AND 1000000),
 notes TEXT NOT NULL CHECK(octet_length(notes) BETWEEN 1 AND 240 AND notes=btrim(notes) AND notes!~'[[:cntrl:]]'),
 decided_by TEXT NOT NULL CHECK(length(btrim(decided_by))>0),
 decided_at TIMESTAMPTZ NOT NULL DEFAULT now(),
 command_request_id TEXT,
 PRIMARY KEY(tenant,warehouse_id,id),
 FOREIGN KEY(tenant,warehouse_id,receipt_id,line_id)
  REFERENCES wms_return_lines(tenant,warehouse_id,receipt_id,line_id)
);

CREATE INDEX wms_return_dispositions_receipt_idx
 ON wms_return_dispositions(tenant,warehouse_id,receipt_id,line_id);

CREATE FUNCTION wms_return_disposition_guard() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE received_qty BIGINT; already_disposed BIGINT;
BEGIN
 SELECT received INTO received_qty FROM wms_receipt_lines
  WHERE tenant=NEW.tenant AND warehouse_id=NEW.warehouse_id AND receipt_id=NEW.receipt_id AND id=NEW.line_id
  FOR UPDATE;
 IF NOT FOUND THEN
  RAISE EXCEPTION 'Return receipt line not found' USING ERRCODE='23514';
 END IF;
 SELECT COALESCE(sum(quantity),0) INTO already_disposed FROM wms_return_dispositions
  WHERE tenant=NEW.tenant AND warehouse_id=NEW.warehouse_id AND receipt_id=NEW.receipt_id AND line_id=NEW.line_id;
 IF already_disposed + NEW.quantity > received_qty THEN
  RAISE EXCEPTION 'Return QC disposition quantity exceeds received units' USING ERRCODE='23514';
 END IF;
 RETURN NEW;
END $$;

CREATE TRIGGER wms_return_disposition_bound BEFORE INSERT ON wms_return_dispositions
 FOR EACH ROW EXECUTE FUNCTION wms_return_disposition_guard();
CREATE TRIGGER wms_return_dispositions_immutable BEFORE UPDATE OR DELETE ON wms_return_dispositions
 FOR EACH ROW EXECUTE FUNCTION wms_immutable_history();
CREATE TRIGGER wms_return_dispositions_no_truncate BEFORE TRUNCATE ON wms_return_dispositions
 FOR EACH STATEMENT EXECUTE FUNCTION wms_immutable_history();

-- 4. Fast paginated stock reads index (skips zero-balance historical buckets).
CREATE INDEX wms_stock_nonzero
 ON wms_stock(tenant,warehouse_id,sku,lot,location)
 WHERE on_hand>0 OR reserved>0;

-- 5. Active-only serial commit custody checks: routine floor commits (moves,
--    picks, receipts, packs, ships) validate active custody using partial index
--    wms_serial_units_active_wh plus exact per-unit place references instead of
--    scanning all historically shipped serials on every commit.
ALTER TABLE wms_serial_pending_checks DROP CONSTRAINT wms_serial_pending_checks_kind_check;
ALTER TABLE wms_serial_pending_checks ADD CONSTRAINT wms_serial_pending_checks_kind_check
 CHECK(kind IN('event','scope','sku_scope','sku_active_scope','unit_place','mode','modes'));

CREATE FUNCTION wms_serial_scope_active_valid_sku(t TEXT,w TEXT,k_sku TEXT) RETURNS BOOLEAN LANGUAGE SQL STABLE AS $$
 WITH reference_classes AS MATERIALIZED (
  SELECT min(tenant) AS tenant,min(sku) AS sku,min(lot) AS lot,place,
   (place::text) COLLATE "C" AS place_key,count(*)::bigint AS quantity FROM wms_serial_units
  WHERE tenant=t AND sku=k_sku AND place->>'status'<>'shipped'
   AND (place->>'warehouse_id'=w OR place->>'source_warehouse_id'=w OR place->>'destination_warehouse_id'=w)
  GROUP BY tenant COLLATE "C",sku COLLATE "C",lot COLLATE "C",place,(place::text) COLLATE "C"
 ), reference_places AS MATERIALIZED (
  SELECT DISTINCT ON(place_key) place_key,place FROM reference_classes
  WHERE place->>'status' IN('on_hand','missing')
 ), reference_shapes AS MATERIALIZED (
  SELECT place_key,wms_serial_place_valid(place) AS shape FROM reference_places
 ), reference_sources AS MATERIALIZED (
  SELECT u.tenant,u.sku,u.lot,u.place,u.place_key,
   CASE WHEN u.place->>'status' IN('on_hand','missing') THEN
    CASE WHEN NOT shape.shape OR mode.sku IS NULL THEN false ELSE bin.code IS NOT NULL END
   ELSE wms_serial_place_references_valid(u.tenant,u.sku,u.lot,u.place) END AS ok
  FROM reference_classes u LEFT JOIN reference_shapes shape ON shape.place_key=u.place_key
  LEFT JOIN wms_serial_modes mode ON mode.tenant=u.tenant AND mode.sku=u.sku AND mode.controlled
  LEFT JOIN wms_products product ON product.tenant=u.tenant AND product.sku=u.sku
   AND product.warehouse_id=u.place->>'warehouse_id' AND product.data->'serial_controlled'='true'::jsonb
  LEFT JOIN wms_locations bin ON bin.tenant=product.tenant AND bin.warehouse_id=product.warehouse_id
   AND bin.code=u.place->>'location' AND bin.kind IN('storage','receiving')
 ), expected_stock AS (
  SELECT s.sku,s.lot,s.location,s.on_hand AS quantity FROM wms_stock s JOIN wms_serial_modes m ON m.tenant=s.tenant AND m.sku=s.sku AND m.controlled
  WHERE s.tenant=t AND s.warehouse_id=w AND s.sku=k_sku
 ), actual_stock AS (
  SELECT sku,lot,CASE WHEN place->>'status'='staged' THEN 'STAGE-01' ELSE place->>'location' END AS location,sum(quantity)::bigint AS quantity
  FROM reference_classes WHERE place->>'warehouse_id'=w AND place->>'status' IN('on_hand','staged')
  GROUP BY sku,lot,CASE WHEN place->>'status'='staged' THEN 'STAGE-01' ELSE place->>'location' END
 ), expected_staged AS (
  SELECT a.order_id,a.line_id,a.location,a.sku,a.lot,(a.picked-a.shipped)::bigint AS quantity FROM wms_allocations a
  JOIN wms_serial_modes m ON m.tenant=a.tenant AND m.sku=a.sku AND m.controlled WHERE a.tenant=t AND a.warehouse_id=w AND a.sku=k_sku
 ), actual_staged AS (
  SELECT place->>'order_id' AS order_id,place->>'line_id' AS line_id,place->>'allocation_location' AS location,sku,lot,sum(quantity)::bigint AS quantity
  FROM reference_classes WHERE place->>'warehouse_id'=w AND place->>'status'='staged'
  GROUP BY place->>'order_id',place->>'line_id',place->>'allocation_location',sku,lot
 ), expected_packages AS (
  SELECT line.package_id,line.line_id,line.location,line.sku,line.lot,line.quantity FROM wms_package_lines line
  JOIN wms_serial_modes m ON m.tenant=line.tenant AND m.sku=line.sku AND m.controlled WHERE line.tenant=t AND line.warehouse_id=w AND line.sku=k_sku
  AND NOT EXISTS(SELECT 1 FROM wms_package_closures c WHERE c.tenant=line.tenant AND c.warehouse_id=line.warehouse_id AND c.package_id=line.package_id)
 ), actual_packages AS (
  SELECT place->>'package_id' AS package_id,place->>'line_id' AS line_id,place->>'allocation_location' AS location,sku,lot,sum(quantity)::bigint AS quantity
  FROM reference_classes WHERE place->>'warehouse_id'=w AND place->>'status'='staged' AND place->>'package_id' IS NOT NULL
  GROUP BY place->>'package_id',place->>'line_id',place->>'allocation_location',sku,lot
 )
 SELECT NOT EXISTS(SELECT 1 FROM expected_stock e FULL JOIN actual_stock a USING(sku,lot,location) WHERE COALESCE(e.quantity,0)<>COALESCE(a.quantity,0))
 AND NOT EXISTS(SELECT 1 FROM expected_staged e FULL JOIN actual_staged a USING(order_id,line_id,location,sku,lot) WHERE COALESCE(e.quantity,0)<>COALESCE(a.quantity,0))
 AND NOT EXISTS(SELECT 1 FROM expected_packages e FULL JOIN actual_packages a USING(package_id,line_id,location,sku,lot) WHERE COALESCE(e.quantity,0)<>COALESCE(a.quantity,0))
 AND NOT EXISTS(SELECT 1 FROM reference_sources WHERE NOT ok);
$$;

CREATE FUNCTION wms_serial_unit_place_valid(t TEXT,k_sku TEXT,k_serial TEXT) RETURNS BOOLEAN LANGUAGE SQL STABLE AS $$
 SELECT EXISTS(
  SELECT 1 FROM wms_serial_units u
  WHERE u.tenant=t AND u.sku=k_sku AND u.serial=k_serial
   AND wms_serial_place_references_valid(u.tenant,u.sku,u.lot,u.place)
 );
$$;

CREATE FUNCTION wms_serial_enqueue_sku_active_scope(t TEXT,w TEXT,k_sku TEXT) RETURNS VOID LANGUAGE SQL AS $$
 INSERT INTO wms_serial_pending_checks
  SELECT t,'sku_active_scope',jsonb_build_array(w,k_sku)::text WHERE w IS NOT NULL AND k_sku IS NOT NULL
 ON CONFLICT DO NOTHING;
$$;

CREATE OR REPLACE FUNCTION wms_serial_scope_commit() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE d JSONB; t TEXT; w TEXT; source_sku TEXT; derived TEXT;
BEGIN
 IF TG_OP='DELETE' THEN d=to_jsonb(OLD); ELSE d=to_jsonb(NEW); END IF;
 t=d->>'tenant'; w=COALESCE(d->>'warehouse_id',d->>'source_warehouse_id',d->>'destination_warehouse_id'); source_sku=d->>'sku';
 IF source_sku IS NOT NULL AND NOT EXISTS(SELECT 1 FROM wms_serial_modes WHERE tenant=t AND sku=source_sku AND controlled) THEN RETURN NULL; END IF;
 IF NOT EXISTS(SELECT 1 FROM wms_serial_modes WHERE tenant=t AND controlled) THEN RETURN NULL; END IF;
 IF source_sku IS NOT NULL THEN
  IF TG_TABLE_NAME IN('wms_stock','wms_allocations','wms_package_lines','wms_transfer_lines') THEN
   PERFORM wms_serial_enqueue_sku_active_scope(t,w,source_sku);
   IF TG_OP='UPDATE' AND to_jsonb(OLD)->>'sku' IS DISTINCT FROM source_sku THEN
    PERFORM wms_serial_enqueue_sku_active_scope(t,COALESCE(to_jsonb(OLD)->>'warehouse_id',w),to_jsonb(OLD)->>'sku');
   END IF;
  ELSE
   PERFORM wms_serial_enqueue_sku_scope(t,w,source_sku);
   IF TG_OP='UPDATE' AND to_jsonb(OLD)->>'sku' IS DISTINCT FROM source_sku THEN
    PERFORM wms_serial_enqueue_sku_scope(t,COALESCE(to_jsonb(OLD)->>'warehouse_id',w),to_jsonb(OLD)->>'sku');
   END IF;
  END IF;
 ELSIF TG_TABLE_NAME='wms_package_closures' THEN
  FOR derived IN SELECT DISTINCT line.sku FROM wms_package_lines line
   WHERE line.tenant=t AND line.warehouse_id=w AND line.package_id=d->>'package_id' LOOP
   PERFORM wms_serial_enqueue_sku_scope(t,w,derived);
  END LOOP;
 ELSIF TG_TABLE_NAME='wms_receipts' THEN
  FOR derived IN SELECT DISTINCT r.sku FROM wms_return_lines r
   WHERE r.tenant=t AND r.warehouse_id=w AND r.receipt_id=d->>'id' LOOP
   PERFORM wms_serial_enqueue_sku_scope(t,w,derived);
  END LOOP;
 ELSIF TG_TABLE_NAME='wms_transfer_loss_records' THEN
  SELECT line.sku INTO derived FROM wms_transfer_lines line
   WHERE line.tenant=t AND line.transfer_id=d->>'transfer_id' AND line.id=d->>'line_id';
  IF FOUND THEN PERFORM wms_serial_enqueue_sku_active_scope(t,w,derived);
  ELSE INSERT INTO wms_serial_pending_checks VALUES(t,'scope',w) ON CONFLICT DO NOTHING; END IF;
 ELSIF TG_TABLE_NAME<>'wms_events' THEN
  INSERT INTO wms_serial_pending_checks VALUES(t,'scope',w) ON CONFLICT DO NOTHING;
 END IF;
 INSERT INTO wms_serial_pending_checks VALUES(t,CASE WHEN source_sku IS NULL THEN 'modes' ELSE 'mode' END,
  CASE WHEN source_sku IS NULL THEN w ELSE jsonb_build_array(w,source_sku)::text END) ON CONFLICT DO NOTHING;
 IF TG_TABLE_NAME='wms_events' THEN
  INSERT INTO wms_serial_pending_checks VALUES(t,'event',d->>'id') ON CONFLICT DO NOTHING;
 END IF;
 RETURN NULL;
END $$;

CREATE OR REPLACE FUNCTION wms_serial_enqueue_unit() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE place JSONB; w TEXT;
BEGIN
 INSERT INTO wms_serial_pending_checks VALUES(NEW.tenant,'event',NEW.last_event_id) ON CONFLICT DO NOTHING;
 INSERT INTO wms_serial_pending_checks VALUES(NEW.tenant,'unit_place',jsonb_build_array(NEW.sku,NEW.serial)::text) ON CONFLICT DO NOTHING;
 FOREACH place IN ARRAY CASE WHEN TG_OP='UPDATE' THEN ARRAY[OLD.place,NEW.place] ELSE ARRAY[NEW.place] END LOOP
  FOREACH w IN ARRAY ARRAY[place->>'warehouse_id',place->>'source_warehouse_id',place->>'destination_warehouse_id'] LOOP
   PERFORM wms_serial_enqueue_sku_active_scope(NEW.tenant,w,NEW.sku);
  END LOOP;
 END LOOP;
 RETURN NULL;
END $$;

CREATE OR REPLACE FUNCTION wms_serial_validate_pending() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE source_warehouse TEXT; valid BOOLEAN;
BEGIN
 DELETE FROM wms_serial_pending_checks WHERE tenant=NEW.tenant AND kind=NEW.kind AND key=NEW.key;
 IF NEW.kind IN('mode','modes') THEN
  IF wms_serial_modes_original_for_scope(NEW.tenant,CASE WHEN NEW.kind='mode' THEN (NEW.key::jsonb)->>1 END) IS DISTINCT FROM true THEN
   RAISE EXCEPTION 'Original serial mode source disagrees' USING ERRCODE='23514';
  END IF;
 ELSIF NEW.kind='scope' THEN
  IF wms_serial_scope_current_valid(NEW.tenant,NEW.key) IS DISTINCT FROM true
   OR wms_serial_scope_transit_valid(NEW.tenant,NEW.key) IS DISTINCT FROM true THEN
   RAISE EXCEPTION 'Serialized stock, staging, package, transit or original loss ownership disagrees' USING ERRCODE='23514';
  END IF;
 ELSIF NEW.kind='sku_scope' THEN
  IF wms_serial_scope_current_valid_sku(NEW.tenant,(NEW.key::jsonb)->>0,(NEW.key::jsonb)->>1) IS DISTINCT FROM true
   OR wms_serial_scope_transit_valid_sku(NEW.tenant,(NEW.key::jsonb)->>0,(NEW.key::jsonb)->>1) IS DISTINCT FROM true THEN
   RAISE EXCEPTION 'Serialized stock, staging, package, transit or original loss ownership disagrees' USING ERRCODE='23514';
  END IF;
 ELSIF NEW.kind='sku_active_scope' THEN
  IF wms_serial_scope_active_valid_sku(NEW.tenant,(NEW.key::jsonb)->>0,(NEW.key::jsonb)->>1) IS DISTINCT FROM true
   OR wms_serial_scope_transit_valid_sku(NEW.tenant,(NEW.key::jsonb)->>0,(NEW.key::jsonb)->>1) IS DISTINCT FROM true THEN
   RAISE EXCEPTION 'Serialized stock, staging, package, transit or original loss ownership disagrees' USING ERRCODE='23514';
  END IF;
 ELSIF NEW.kind='unit_place' THEN
  IF wms_serial_unit_place_valid(NEW.tenant,(NEW.key::jsonb)->>0,(NEW.key::jsonb)->>1) IS DISTINCT FROM true THEN
   RAISE EXCEPTION 'Serialized unit place references disagree with original warehouse source' USING ERRCODE='23514';
  END IF;
 ELSE
  SELECT warehouse_id INTO source_warehouse FROM wms_events WHERE tenant=NEW.tenant AND id=NEW.key;
  IF NOT FOUND OR wms_serial_event_valid_read_source(NEW.tenant,source_warehouse,NEW.key) IS DISTINCT FROM true THEN
   RAISE EXCEPTION 'Original serial source event lacks complete exact inputs, effects or source relationships' USING ERRCODE='23514';
  END IF;
  WITH affected AS MATERIALIZED (
   SELECT sku,serial FROM wms_serial_steps WHERE tenant=NEW.tenant AND event_id=NEW.key
   UNION SELECT sku,serial FROM wms_serial_units WHERE tenant=NEW.tenant AND last_event_id=NEW.key
  ), current_units AS MATERIALIZED (
   SELECT u.* FROM affected k LEFT JOIN wms_serial_units u ON u.tenant=NEW.tenant AND u.sku=k.sku AND u.serial=k.serial
  ), latest_events AS MATERIALIZED (
   SELECT e.id,e.warehouse_id,
    CASE WHEN e.id=NEW.key THEN true ELSE wms_serial_event_valid_read_source(e.tenant,e.warehouse_id,e.id) END AS ok
   FROM wms_events e JOIN (SELECT DISTINCT last_event_id FROM current_units) k ON k.last_event_id=e.id
   WHERE e.tenant=NEW.tenant
  ) SELECT NOT EXISTS(
   SELECT 1 FROM current_units u LEFT JOIN latest_events e ON e.id=u.last_event_id
   WHERE u.tenant IS NULL OR e.ok IS DISTINCT FROM true
    OR NOT EXISTS(SELECT 1 FROM wms_serial_steps s WHERE s.tenant=u.tenant AND s.sku=u.sku AND s.serial=u.serial
     AND s.lot=u.lot AND s.revision=u.revision AND s.event_id=u.last_event_id AND s.after_place=u.place AND s.warehouse_id=e.warehouse_id)
    OR EXISTS(SELECT 1 FROM wms_serial_steps later WHERE later.tenant=u.tenant AND later.sku=u.sku AND later.serial=u.serial AND later.revision>u.revision)
  ) INTO valid;
  IF valid IS DISTINCT FROM true THEN
   RAISE EXCEPTION 'Original serial source, revision chain or current projection disagrees' USING ERRCODE='23514';
  END IF;
 END IF;
 RETURN NULL;
END $$;
