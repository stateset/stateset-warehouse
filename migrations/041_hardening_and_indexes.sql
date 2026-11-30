-- Harden lot re-allocation eligibility guards and add missing operational indexes.
-- 1. When AllocateAvailable re-allocates a previously released allocation tuple,
--    quantity = quantity - released + q and released = 0, so NEW.quantity may not
--    exceed OLD.quantity even though net active quantity (quantity - released) grew.
--    Check net active quantity increases in both the forward trigger and event target
--    enumerator so re-allocation always enforces lot eligibility and records decisions.
CREATE OR REPLACE FUNCTION wms_lot_forward_guard() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE line RECORD;
BEGIN
 IF TG_TABLE_NAME='wms_allocations' THEN
  IF TG_OP='INSERT' THEN
   IF NEW.quantity-NEW.released>0 THEN PERFORM wms_lot_require(NEW.tenant,NEW.warehouse_id,NEW.sku,NEW.lot,'allocation'); END IF;
   IF NEW.picked>0 THEN PERFORM wms_lot_require(NEW.tenant,NEW.warehouse_id,NEW.sku,NEW.lot,'pick'); END IF;
   IF NEW.shipped>0 THEN PERFORM wms_lot_require(NEW.tenant,NEW.warehouse_id,NEW.sku,NEW.lot,'handoff'); END IF;
  ELSE
   IF (NEW.quantity-NEW.released)>(OLD.quantity-OLD.released) THEN PERFORM wms_lot_require(NEW.tenant,NEW.warehouse_id,NEW.sku,NEW.lot,'allocation'); END IF;
   IF NEW.picked>OLD.picked THEN PERFORM wms_lot_require(NEW.tenant,NEW.warehouse_id,NEW.sku,NEW.lot,'pick'); END IF;
   IF NEW.shipped>OLD.shipped THEN PERFORM wms_lot_require(NEW.tenant,NEW.warehouse_id,NEW.sku,NEW.lot,'handoff'); END IF;
  END IF;
 ELSIF TG_TABLE_NAME='wms_orders' THEN
  IF NEW.status='packed' AND (TG_OP='INSERT' OR OLD.status IS DISTINCT FROM NEW.status) THEN
  FOR line IN SELECT DISTINCT sku,lot FROM wms_allocations WHERE tenant=NEW.tenant AND warehouse_id=NEW.warehouse_id AND order_id=NEW.id LOOP
   PERFORM wms_lot_require(NEW.tenant,NEW.warehouse_id,line.sku,line.lot,'pack'); END LOOP;
  END IF;
 ELSIF TG_TABLE_NAME='wms_package_lines' THEN
  PERFORM wms_lot_require(NEW.tenant,NEW.warehouse_id,NEW.sku,NEW.lot,'pack');
 ELSIF TG_TABLE_NAME='wms_package_closures' THEN
  IF NEW.kind='handed_off' THEN
  FOR line IN SELECT DISTINCT sku,lot FROM wms_package_lines WHERE tenant=NEW.tenant AND warehouse_id=NEW.warehouse_id AND package_id=NEW.package_id LOOP
   PERFORM wms_lot_require(NEW.tenant,NEW.warehouse_id,line.sku,line.lot,'handoff'); END LOOP;
  END IF;
 ELSIF TG_TABLE_NAME='wms_movements' THEN
  IF NEW.kind='transfer_dispatch' THEN
  PERFORM wms_lot_require(NEW.tenant,NEW.warehouse_id,NEW.sku,NEW.lot,'transfer_dispatch');
  END IF;
 END IF;
 RETURN NEW;
END $$;

CREATE OR REPLACE FUNCTION wms_lot_targets(e JSONB) RETURNS TABLE(kind TEXT,sku TEXT,lot TEXT) LANGUAGE plpgsql IMMUTABLE AS $$
DECLARE command TEXT; field TEXT; decision TEXT;
BEGIN
 command=e#>>'{command,type}';
 IF command IN('allocate','allocate_available') THEN
  RETURN QUERY SELECT DISTINCT 'allocation'::text,a->>'sku',a->>'lot'
   FROM jsonb_array_elements(e#>'{order,allocations}') a
   LEFT JOIN LATERAL (SELECT old FROM jsonb_array_elements(COALESCE(e#>'{previous_order,allocations}','[]'::jsonb)) old
    WHERE old->'line_id'=a->'line_id' AND old->'location'=a->'location' AND old->'lot'=a->'lot') p ON true
   WHERE ((a->>'quantity')::bigint-COALESCE((a->>'released')::bigint,0))>(COALESCE((p.old->>'quantity')::bigint,0)-COALESCE((p.old->>'released')::bigint,0));
 ELSIF command IN('pick','ship') THEN
  field=CASE command WHEN 'pick' THEN 'picked' ELSE 'shipped' END;
  decision=CASE command WHEN 'pick' THEN 'pick' ELSE 'handoff' END;
  RETURN QUERY SELECT DISTINCT decision,a->>'sku',a->>'lot'
   FROM jsonb_array_elements(e#>'{order,allocations}') a
   LEFT JOIN LATERAL (SELECT old FROM jsonb_array_elements(COALESCE(e#>'{previous_order,allocations}','[]'::jsonb)) old
    WHERE old->'line_id'=a->'line_id' AND old->'location'=a->'location' AND old->'lot'=a->'lot') p ON true
   WHERE (a->>field)::bigint>COALESCE((p.old->>field)::bigint,0);
 ELSIF command='pack' THEN
  RETURN QUERY SELECT DISTINCT 'pack'::text,a->>'sku',a->>'lot' FROM jsonb_array_elements(e#>'{order,allocations}') a;
 ELSIF command IN('pack_shipment','handoff_shipment') THEN
  decision=CASE command WHEN 'pack_shipment' THEN 'pack' ELSE 'handoff' END;
  RETURN QUERY SELECT DISTINCT decision,a->>'sku',a->>'lot' FROM jsonb_array_elements(e#>'{shipment,lines}') a;
 ELSIF command='dispatch_transfer' THEN
  RETURN QUERY SELECT DISTINCT 'transfer_dispatch'::text,a->>'sku',a->>'lot' FROM jsonb_array_elements(e#>'{command,lines}') a;
 END IF;
END $$;

-- 2. Missing operational indexes for outbox listings, carrier labels, cycle count
--    planning, active outbox health scrapes, and active warehouse serial lookups.
CREATE INDEX wms_events_warehouse_created
 ON wms_events(tenant,warehouse_id,created_at DESC,id);

CREATE INDEX wms_carrier_labels_package
 ON wms_carrier_labels(tenant,warehouse_id,package_id,seq);

CREATE INDEX wms_events_count_stock
 ON wms_events(tenant,warehouse_id,(payload#>>'{command,sku}'),(payload#>>'{command,lot}'),(payload#>>'{command,location}'))
 WHERE payload#>>'{command,type}'='count_stock';

CREATE INDEX wms_movements_pick_velocity
 ON wms_movements(tenant,warehouse_id,sku)
 WHERE kind IN('pick','unpick');

CREATE INDEX wms_outbox_active_status
 ON wms_outbox(tenant,destination,status,due_at)
 WHERE status IN('pending','delivering');

CREATE INDEX wms_serial_units_active_wh
 ON wms_serial_units(tenant,sku,(place->>'warehouse_id'))
 WHERE place->>'status' IN('on_hand','staged');
