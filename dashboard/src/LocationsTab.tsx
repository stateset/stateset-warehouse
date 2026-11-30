import { Badge } from "./WarehouseUi";
import { BinCapacityPanel } from "./PlanningPanels";
import { LocationEditorPanel } from "./WorkQueuePanel";
import { fmt } from "./format";
import type { RequestJson, SubmitCommand, Tab } from "./uiTypes";
import { ArrowRight, Warehouse } from "lucide-react";
import type { Stock, WarehouseState } from "./types";

/** Locations tab: bins by zone and kind, plus reviewed bin capacity & limits. */
export default function LocationsTab({
  admin = false,
  disabled = false,
  matches,
  navigate,
  onSubmit,
  request,
  s,
  setSearch,
}: {
  admin?: boolean;
  disabled?: boolean;
  matches: (...values: (string | undefined | null)[]) => boolean;
  navigate: (next: Tab) => void;
  onSubmit?: SubmitCommand;
  request?: RequestJson;
  s: WarehouseState;
  setSearch: (value: string) => void;
}) {
  const stocksByLocation = new Map<string, Stock[]>();
  for (const b of s.stocks) {
    const list = stocksByLocation.get(b.location);
    if (list) list.push(b);
    else stocksByLocation.set(b.location, [b]);
  }
  return (
    <>
      <div className="locations-grid">
        {s.locations
          .filter((l) => matches(l.code, l.zone, l.kind))
          .map((l) => {
            const stock = stocksByLocation.get(l.code) ?? [];
            return (
              <section key={l.code} className="location-card">
                <div>
                  <span className={`location-icon ${l.kind}`}>
                    <Warehouse size={23} />
                  </span>
                  <Badge tone={l.kind === "storage" ? "green" : "blue"}>
                    {l.kind}
                  </Badge>
                </div>
                <h2>
                  {l.code}
                  {l.inactive ? " (inactive)" : ""}
                </h2>
                <p>
                  {l.zone}
                  {l.pick_sequence != null ? ` · seq ${l.pick_sequence}` : ""}
                  {l.max_weight_grams ? ` · max ${fmt(l.max_weight_grams)}g` : ""}
                  {l.max_volume_cm3 ? ` · max ${fmt(l.max_volume_cm3)}cm³` : ""}
                </p>
                <dl>
                  <div>
                    <dt>Physical units</dt>
                    <dd>{fmt(stock.reduce((n, b) => n + b.on_hand, 0))}</dd>
                  </div>
                  <div>
                    <dt>SKUs in stock</dt>
                    <dd>
                      {
                        new Set(
                          stock.filter((b) => b.on_hand > 0).map((b) => b.sku),
                        ).size
                      }
                    </dd>
                  </div>
                  <div>
                    <dt>Reserved</dt>
                    <dd>{fmt(stock.reduce((n, b) => n + b.reserved, 0))}</dd>
                  </div>
                </dl>
                <button
                  className="text-btn"
                  onClick={() => {
                    navigate("inventory");
                    setSearch(l.code);
                  }}
                >
                  View stock <ArrowRight size={14} />
                </button>
              </section>
            );
          })}
      </div>
      {admin && onSubmit && (
        <LocationEditorPanel
          key={`location-editor-${s.warehouse.id}`}
          state={s}
          disabled={disabled}
          onSubmit={onSubmit}
        />
      )}
      {request && (
        <BinCapacityPanel
          key={`capacity-${s.warehouse.id}`}
          state={s}
          admin={admin}
          disabled={disabled}
          request={request}
        />
      )}
    </>
  );
}
