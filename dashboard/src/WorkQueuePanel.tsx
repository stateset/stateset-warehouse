import { useState, type FormEvent } from "react";
import type { Command, Location, Product, WarehouseState } from "./types";
import "./Workflows.css";

type Request = (
  path: string,
  body?: unknown,
  method?: "GET" | "POST" | "PUT",
) => Promise<any>;
type Submit = (
  command: Command,
  version: number,
  captured?: Record<string, number>,
) => Promise<boolean>;

const base = (state: WarehouseState) =>
  `/v1/warehouses/${encodeURIComponent(state.warehouse.id)}`;

function Feedback({ error, notice }: { error: string; notice: string }) {
  return (
    <>
      {error && (
        <p role="alert" className="workflow-error">
          {error}
        </p>
      )}
      {notice && <p role="status">{notice}</p>}
    </>
  );
}

function parseOptionalInt(raw: string): number | null {
  const trimmed = raw.trim();
  if (!trimmed) return null;
  const parsed = Number(trimmed);
  return Number.isSafeInteger(parsed) ? parsed : null;
}

// ------------------------------------------------------------ work queues

type WorkBatch = {
  id: string;
  kind: string;
  label: string;
  zone: string | null;
  pack_station: string | null;
  priority: number;
  status: string;
  created_by: string;
  created_at: string;
  counts: {
    total: number;
    open: number;
    claimed: number;
    completed: number;
    cancelled: number;
  };
};

type WorkTask = {
  id: string;
  batch_id: string | null;
  kind: string;
  sequence: number;
  priority: number;
  zone: string | null;
  pack_station: string | null;
  sku: string | null;
  lot: string | null;
  from_location: string | null;
  to_location: string | null;
  quantity: number | null;
  payload: Record<string, unknown>;
  status: string;
  assigned_to: string | null;
  lease_until: string | null;
  lease_expired: boolean;
};

export function WorkQueuePanel({
  state,
  actor,
  admin,
  disabled,
  request,
  onSubmit,
}: {
  state: WarehouseState;
  actor: string;
  admin: boolean;
  disabled: boolean;
  request: Request;
  onSubmit: Submit;
}) {
  const [kindFilter, setKindFilter] = useState("");
  const [zoneFilter, setZoneFilter] = useState("");
  const [batchKind, setBatchKind] = useState<
    "putaway" | "batch_pick" | "replenishment" | "cycle_count"
  >("putaway");
  const [batchLabel, setBatchLabel] = useState("");
  const [packStation, setPackStation] = useState("");
  const [priority, setPriority] = useState("10");
  const [batches, setBatches] = useState<WorkBatch[]>([]);
  const [tasks, setTasks] = useState<WorkTask[]>([]);
  const [loaded, setLoaded] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const [notice, setNotice] = useState("");

  const zones = [...new Set(state.locations.map((l) => l.zone))].sort();

  const loadQueue = async () => {
    const params = new URLSearchParams();
    if (kindFilter) params.set("kind", kindFilter);
    if (zoneFilter) params.set("zone", zoneFilter);
    const qs = params.toString() ? `?${params.toString()}` : "";
    const [bRes, tRes] = await Promise.all([
      request(`${base(state)}/work-batches`),
      request(`${base(state)}/wave-tasks${qs}`),
    ]);
    setBatches(Array.isArray(bRes.batches) ? bRes.batches : []);
    setTasks(Array.isArray(tRes.tasks) ? tRes.tasks : []);
    setLoaded(true);
  };

  const refreshQueue = async (event?: FormEvent) => {
    event?.preventDefault();
    if (disabled || busy) return;
    setBusy(true);
    setError("");
    try {
      await loadQueue();
    } catch (failure) {
      setError((failure as Error).message);
    } finally {
      setBusy(false);
    }
  };

  const createBatchFromPlan = async (event: FormEvent) => {
    event.preventDefault();
    if (disabled || busy) return;
    setBusy(true);
    setError("");
    setNotice("");
    try {
      let planTasks: Record<string, unknown>[] = [];
      if (batchKind === "putaway") {
        const plan = await request(`${base(state)}/putaway/plan`, {
          zone: zoneFilter || null,
          allow_mixed: true,
        });
        planTasks = (plan.tasks ?? []).map((t: any) => ({
          kind: "putaway",
          zone: t.zone ?? null,
          sku: t.command?.sku ?? null,
          lot: t.command?.lot ?? null,
          from_location: t.command?.from ?? null,
          to_location: t.command?.to ?? null,
          quantity: t.command?.quantity ?? null,
          payload: {
            command: t.command,
            resource_versions: t.resource_versions ?? null,
            reason: t.reason,
          },
        }));
      } else if (batchKind === "batch_pick") {
        const plan = await request(`${base(state)}/picking/batch-plan`, {
          order_ids: [],
          max_orders: 10,
          zone: zoneFilter || null,
        });
        for (const stop of plan.stops ?? []) {
          for (const p of stop.picks ?? []) {
            planTasks.push({
              kind: "batch_pick",
              zone: stop.zone ?? null,
              pack_station: packStation.trim() || null,
              sku: stop.sku,
              lot: stop.lot,
              from_location: stop.location,
              to_location: "STAGE-01",
              quantity: p.quantity,
              payload: {
                command: p.command,
                resource_versions: p.resource_versions ?? null,
                tote: p.tote,
                order_id: p.order_id,
              },
            });
          }
        }
      } else if (batchKind === "replenishment") {
        const plan = await request(`${base(state)}/replenishment/due`);
        planTasks = (plan.tasks ?? []).map((t: any) => ({
          kind: "replenishment",
          zone: t.zone ?? null,
          sku: t.sku ?? t.command?.sku ?? null,
          lot: t.lot ?? t.command?.lot ?? null,
          from_location: t.from ?? t.command?.from ?? null,
          to_location: t.to ?? t.command?.to ?? null,
          quantity: t.quantity ?? t.command?.quantity ?? null,
          payload: {
            command: t.command,
            resource_versions: t.resource_versions ?? null,
          },
        }));
      } else {
        const plan = await request(`${base(state)}/counts/plan`, {
          zone: zoneFilter || null,
        });
        planTasks = (plan.tasks ?? []).map((t: any) => ({
          kind: "cycle_count",
          zone: zoneFilter || null,
          sku: t.sku,
          lot: t.lot,
          from_location: t.location,
          payload: {
            command: t.command,
            class: t.class,
            serial_labels_required: t.serial_labels_required,
          },
        }));
      }
      if (!planTasks.length) {
        setNotice(`No eligible ${batchKind.replace("_", " ")} tasks found right now.`);
        return;
      }
      const label =
        batchLabel.trim() ||
        `${batchKind.replace("_", " ")} ${new Date().toISOString().slice(0, 16)}`;
      const created = await request(`${base(state)}/work-batches`, {
        kind: batchKind,
        label,
        zone: zoneFilter || null,
        pack_station: packStation.trim() || null,
        priority: Number(priority) || 10,
        tasks: planTasks,
      });
      setBatchLabel("");
      setNotice(
        `Created work batch "${created.label}" with ${created.task_count} task(s).`,
      );
      await loadQueue();
    } catch (failure) {
      setError((failure as Error).message);
    } finally {
      setBusy(false);
    }
  };

  const claimNext = async () => {
    if (disabled || busy) return;
    setBusy(true);
    setError("");
    setNotice("");
    try {
      const res = await request(`${base(state)}/wave-tasks/claim-next`, {
        kind: kindFilter || null,
        zone: zoneFilter || null,
        lease_seconds: 900,
      });
      if (!res.claimed) {
        setNotice("No open or expired work tasks match your current filters.");
      } else {
        setNotice(
          `Claimed ${res.task.kind} task ${res.task.sku ?? ""} ${res.task.from_location ?? ""} → ${res.task.to_location ?? ""}`.trim(),
        );
      }
      await loadQueue();
    } catch (failure) {
      setError((failure as Error).message);
    } finally {
      setBusy(false);
    }
  };

  const release = async (task: WorkTask) => {
    if (disabled || busy) return;
    setBusy(true);
    setError("");
    setNotice("");
    try {
      await request(`${base(state)}/wave-tasks/${encodeURIComponent(task.id)}/release`, {});
      setNotice(`Released task ${task.id.slice(0, 8)}.`);
      await loadQueue();
    } catch (failure) {
      setError((failure as Error).message);
    } finally {
      setBusy(false);
    }
  };

  const executeAndComplete = async (task: WorkTask) => {
    if (disabled || busy) return;
    setBusy(true);
    setError("");
    setNotice("");
    try {
      const cmd = task.payload?.command as Command | undefined;
      const rv = task.payload?.resource_versions as
        | Record<string, number>
        | undefined;
      if (cmd && typeof cmd.type === "string" && task.kind !== "cycle_count") {
        const committed = await onSubmit(cmd, state.version, rv ?? undefined);
        if (!committed) return;
      }
      await request(
        `${base(state)}/wave-tasks/${encodeURIComponent(task.id)}/complete`,
        {},
      );
      setNotice(`Completed ${task.kind} task ${task.sku ?? task.id.slice(0, 8)}.`);
      await loadQueue();
    } catch (failure) {
      setError((failure as Error).message);
    } finally {
      setBusy(false);
    }
  };

  const cancel = async (task: WorkTask) => {
    if (disabled || busy) return;
    setBusy(true);
    setError("");
    setNotice("");
    try {
      await request(
        `${base(state)}/wave-tasks/${encodeURIComponent(task.id)}/cancel`,
        { reason: "Cancelled from warehouse floor queue" },
      );
      setNotice(`Cancelled task ${task.id.slice(0, 8)}.`);
      await loadQueue();
    } catch (failure) {
      setError((failure as Error).message);
    } finally {
      setBusy(false);
    }
  };

  return (
    <details className="workflow-panel">
      <summary>Floor work queue</summary>
      <p>
        Release putaway, batch pick, replenishment, or cycle count waves into a
        shared queue. Multiple operators claim tasks atomically with expiring
        leases so no two workers collide.
      </p>
      <form onSubmit={refreshQueue} className="workflow-form">
        <label>
          Task kind
          <select
            aria-label="Work queue task kind"
            value={kindFilter}
            onChange={(e) => setKindFilter(e.target.value)}
          >
            <option value="">All kinds</option>
            <option value="putaway">Putaway</option>
            <option value="batch_pick">Batch pick</option>
            <option value="replenishment">Replenishment</option>
            <option value="cycle_count">Cycle count</option>
            <option value="wave">Wave</option>
          </select>
        </label>
        <label>
          Zone
          <select
            aria-label="Work queue zone"
            value={zoneFilter}
            onChange={(e) => setZoneFilter(e.target.value)}
          >
            <option value="">All zones</option>
            {zones.map((z) => (
              <option key={z} value={z}>
                {z}
              </option>
            ))}
          </select>
        </label>
        <button className="btn" type="submit" disabled={disabled || busy}>
          Load work queue
        </button>
        <button
          className="btn primary"
          type="button"
          disabled={disabled || busy}
          onClick={() => void claimNext()}
        >
          Claim next task
        </button>
      </form>
      <form onSubmit={createBatchFromPlan} className="workflow-form">
        <label>
          Release wave from live plan
          <select
            aria-label="Release batch kind"
            value={batchKind}
            onChange={(e) =>
              setBatchKind(
                e.target.value as
                  | "putaway"
                  | "batch_pick"
                  | "replenishment"
                  | "cycle_count",
              )
            }
          >
            <option value="putaway">Putaway plan</option>
            <option value="batch_pick">Batch pick plan</option>
            <option value="replenishment">Replenishment plan</option>
            <option value="cycle_count">Cycle count plan</option>
          </select>
        </label>
        <label>
          Wave label
          <input
            aria-label="Wave label"
            placeholder="Morning wave"
            value={batchLabel}
            onChange={(e) => setBatchLabel(e.target.value)}
          />
        </label>
        <label>
          Pack station (optional)
          <input
            aria-label="Pack station"
            placeholder="PACK-01"
            value={packStation}
            onChange={(e) => setPackStation(e.target.value)}
          />
        </label>
        <label>
          Priority (0–100)
          <input
            aria-label="Wave priority"
            type="number"
            min={0}
            max={100}
            value={priority}
            onChange={(e) => setPriority(e.target.value)}
          />
        </label>
        <button className="btn" type="submit" disabled={disabled || busy}>
          Create work batch
        </button>
      </form>
      <Feedback error={error} notice={notice} />
      {loaded && (
        <div className="workflow-plan">
          {batches.length > 0 && (
            <p>
              <strong>Batches:</strong>{" "}
              {batches
                .slice(0, 6)
                .map(
                  (b) =>
                    `${b.label} (${b.status}: ${b.counts.completed}/${b.counts.total} done${b.pack_station ? ` · ${b.pack_station}` : ""})`,
                )
                .join(" · ")}
            </p>
          )}
          {!tasks.length && <p>No work tasks match the current filter.</p>}
          {tasks
            .filter((t) => t.status === "open" || t.status === "claimed")
            .map((task) => {
              const mine = task.assigned_to === actor;
              return (
                <div className="workflow-task" key={task.id}>
                  <span>
                    <strong>
                      [{task.kind}] {task.sku ?? "Task"}
                      {task.lot ? ` · ${task.lot}` : ""}
                    </strong>
                    <br />
                    {task.from_location ?? "—"}
                    {task.to_location ? ` → ${task.to_location}` : ""}
                    {task.quantity ? ` · ${task.quantity} each` : ""}
                    {task.pack_station ? ` · station ${task.pack_station}` : ""}
                    {" · "}P{task.priority} · {task.status}
                    {task.assigned_to ? ` (${task.assigned_to})` : ""}
                    {task.lease_expired ? " · lease expired" : ""}
                  </span>
                  <div className="row-actions">
                    {(mine || admin || task.status === "open") && (
                      <button
                        type="button"
                        className="btn"
                        disabled={disabled || busy}
                        onClick={() => void executeAndComplete(task)}
                      >
                        {task.kind === "cycle_count"
                          ? "Mark complete"
                          : "Execute & complete"}
                      </button>
                    )}
                    {task.status === "claimed" && (mine || admin) && (
                      <button
                        type="button"
                        className="mini-btn"
                        disabled={disabled || busy}
                        onClick={() => void release(task)}
                      >
                        Release
                      </button>
                    )}
                    {admin && (
                      <button
                        type="button"
                        className="mini-btn"
                        disabled={disabled || busy}
                        onClick={() => void cancel(task)}
                      >
                        Cancel
                      </button>
                    )}
                  </div>
                </div>
              );
            })}
        </div>
      )}
    </details>
  );
}

// -------------------------------------------------- blind count approvals

type CountObservation = {
  id: string;
  sku: string;
  lot: string;
  location: string;
  counted: number;
  expected_on_hand?: number;
  variance?: number;
  variance_detected: boolean;
  reason: string;
  observed_by: string;
  observed_at: string;
  status: string;
  reviewed_by: string | null;
  review_reason: string | null;
};

export function CountReviewsPanel({
  state,
  admin,
  disabled,
  request,
  onRefresh,
}: {
  state: WarehouseState;
  admin: boolean;
  disabled: boolean;
  request: Request;
  onRefresh?: () => Promise<unknown>;
}) {
  const [sku, setSku] = useState(state.products[0]?.sku ?? "");
  const [lot, setLot] = useState("DEFAULT");
  const [location, setLocation] = useState(
    state.locations.find((l) => l.kind !== "staging")?.code ?? "",
  );
  const [counted, setCounted] = useState("");
  const [reason, setReason] = useState("Blind cycle count");
  const [statusFilter, setStatusFilter] = useState("pending_approval");
  const [reviewReason, setReviewReason] = useState("Verified on floor");
  const [observations, setObservations] = useState<CountObservation[]>([]);
  const [loaded, setLoaded] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const [notice, setNotice] = useState("");

  const loadObservations = async (filterOverride?: string) => {
    const activeFilter = filterOverride ?? statusFilter;
    const qs = activeFilter
      ? `?status=${encodeURIComponent(activeFilter)}`
      : "";
    const res = await request(`${base(state)}/counts/observations${qs}`);
    setObservations(Array.isArray(res.observations) ? res.observations : []);
    setLoaded(true);
  };

  const submitObservation = async (event: FormEvent) => {
    event.preventDefault();
    const qty = Number(counted);
    if (
      disabled ||
      busy ||
      !sku ||
      !location ||
      counted === "" ||
      !Number.isSafeInteger(qty) ||
      qty < 0
    ) {
      return;
    }
    setBusy(true);
    setError("");
    setNotice("");
    try {
      const obs: CountObservation = await request(
        `${base(state)}/counts/observations`,
        {
          sku,
          lot: lot.trim() || "DEFAULT",
          location,
          counted: qty,
          reason: reason.trim() || "Blind cycle count",
        },
      );
      setCounted("");
      setNotice(
        obs.status === "verified_match"
          ? `Blind count verified exact match at ${obs.location} (${obs.sku} · ${obs.lot}).`
          : `Blind count recorded for supervisor variance review (${obs.location} · ${obs.sku}).`,
      );
      await loadObservations();
    } catch (failure) {
      setError((failure as Error).message);
    } finally {
      setBusy(false);
    }
  };

  const decide = async (obs: CountObservation, action: "approve" | "reject") => {
    if (!admin || disabled || busy) return;
    setBusy(true);
    setError("");
    setNotice("");
    try {
      await request(
        `${base(state)}/counts/observations/${encodeURIComponent(obs.id)}/${action}`,
        { reason: reviewReason.trim() || `Supervisor ${action}` },
      );
      setNotice(
        action === "approve"
          ? `Approved variance and posted stock count for ${obs.sku} at ${obs.location}.`
          : `Rejected variance observation for ${obs.sku} at ${obs.location}.`,
      );
      await loadObservations();
      if (action === "approve" && onRefresh) {
        await onRefresh();
      }
    } catch (failure) {
      setError((failure as Error).message);
    } finally {
      setBusy(false);
    }
  };

  return (
    <details className="workflow-panel">
      <summary>Blind count observations & approvals</summary>
      <p>
        Operators submit blind physical counts without seeing system quantities.
        Exact matches verify automatically; variances queue for administrator
        approval before posting a canonical stock count.
      </p>
      <form onSubmit={submitObservation} className="workflow-form">
        <label>
          SKU
          <select
            aria-label="Blind count SKU"
            value={sku}
            onChange={(e) => setSku(e.target.value)}
          >
            <option value="">Select SKU</option>
            {state.products
              .filter((p) => !p.serial_controlled)
              .map((p) => (
                <option key={p.sku} value={p.sku}>
                  {p.sku} — {p.name}
                </option>
              ))}
          </select>
        </label>
        <label>
          Lot
          <input
            aria-label="Blind count lot"
            value={lot}
            onChange={(e) => setLot(e.target.value)}
          />
        </label>
        <label>
          Location
          <select
            aria-label="Blind count location"
            value={location}
            onChange={(e) => setLocation(e.target.value)}
          >
            <option value="">Select location</option>
            {state.locations
              .filter((l) => l.kind !== "staging")
              .map((l) => (
                <option key={l.code} value={l.code}>
                  {l.code} ({l.zone})
                </option>
              ))}
          </select>
        </label>
        <label>
          Counted qty
          <input
            aria-label="Blind count quantity"
            type="number"
            min={0}
            max={1_000_000}
            step={1}
            value={counted}
            onChange={(e) => setCounted(e.target.value)}
          />
        </label>
        <label>
          Reason
          <input
            aria-label="Blind count reason"
            value={reason}
            onChange={(e) => setReason(e.target.value)}
          />
        </label>
        <button
          className="btn primary"
          type="submit"
          disabled={disabled || busy || !sku || !location || counted === ""}
        >
          Submit blind count
        </button>
      </form>
      <div className="workflow-form">
        <label>
          Queue filter
          <select
            aria-label="Observation status filter"
            value={statusFilter}
            onChange={(e) => setStatusFilter(e.target.value)}
          >
            <option value="pending_approval">Pending approval</option>
            <option value="verified_match">Verified matches</option>
            <option value="approved">Approved</option>
            <option value="rejected">Rejected</option>
            <option value="">All observations</option>
          </select>
        </label>
        {admin && (
          <label>
            Review note
            <input
              aria-label="Count review reason"
              value={reviewReason}
              onChange={(e) => setReviewReason(e.target.value)}
            />
          </label>
        )}
        <button
          type="button"
          className="btn"
          disabled={disabled || busy}
          onClick={() => {
            setBusy(true);
            setError("");
            void loadObservations()
              .catch((f) => setError((f as Error).message))
              .finally(() => setBusy(false));
          }}
        >
          Load observations
        </button>
      </div>
      <Feedback error={error} notice={notice} />
      {loaded && (
        <div className="workflow-plan">
          {!observations.length && <p>No count observations match this filter.</p>}
          {observations.map((obs) => (
            <div className="workflow-task" key={obs.id}>
              <span>
                <strong>
                  {obs.location} · {obs.sku} · {obs.lot}
                </strong>
                <br />
                Counted {obs.counted}
                {typeof obs.variance === "number" &&
                  ` · variance ${obs.variance >= 0 ? "+" : ""}${obs.variance}`}
                {" · "}
                {obs.status.replace("_", " ")} · by {obs.observed_by}
                {obs.review_reason ? ` · note: ${obs.review_reason}` : ""}
              </span>
              {admin && obs.status === "pending_approval" && (
                <div className="row-actions">
                  <button
                    type="button"
                    className="btn"
                    disabled={disabled || busy}
                    onClick={() => void decide(obs, "approve")}
                  >
                    Approve & post
                  </button>
                  <button
                    type="button"
                    className="mini-btn"
                    disabled={disabled || busy}
                    onClick={() => void decide(obs, "reject")}
                  >
                    Reject
                  </button>
                </div>
              )}
            </div>
          ))}
        </div>
      )}
    </details>
  );
}

// --------------------------------------------------- product master editor

export function ProductEditorPanel({
  state,
  disabled,
  onSubmit,
}: {
  state: WarehouseState;
  disabled: boolean;
  onSubmit: Submit;
}) {
  const [selectedSku, setSelectedSku] = useState(state.products[0]?.sku ?? "");
  const current: Product | undefined = state.products.find(
    (p) => p.sku === selectedSku,
  );
  const [name, setName] = useState(current?.name ?? "");
  const [category, setCategory] = useState(current?.category ?? "");
  const [reorderPoint, setReorderPoint] = useState(
    String(current?.reorder_point ?? 0),
  );
  const [weightGrams, setWeightGrams] = useState(
    current?.weight_grams != null ? String(current.weight_grams) : "",
  );
  const [lengthMm, setLengthMm] = useState(
    current?.length_mm != null ? String(current.length_mm) : "",
  );
  const [widthMm, setWidthMm] = useState(
    current?.width_mm != null ? String(current.width_mm) : "",
  );
  const [heightMm, setHeightMm] = useState(
    current?.height_mm != null ? String(current.height_mm) : "",
  );
  const [minShelfLife, setMinShelfLife] = useState(
    current?.min_shelf_life_days != null
      ? String(current.min_shelf_life_days)
      : "",
  );
  const [inactive, setInactive] = useState(Boolean(current?.inactive));
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const [notice, setNotice] = useState("");

  const selectSku = (sku: string) => {
    setSelectedSku(sku);
    const p = state.products.find((item) => item.sku === sku);
    setName(p?.name ?? "");
    setCategory(p?.category ?? "");
    setReorderPoint(String(p?.reorder_point ?? 0));
    setWeightGrams(p?.weight_grams != null ? String(p.weight_grams) : "");
    setLengthMm(p?.length_mm != null ? String(p.length_mm) : "");
    setWidthMm(p?.width_mm != null ? String(p.width_mm) : "");
    setHeightMm(p?.height_mm != null ? String(p.height_mm) : "");
    setMinShelfLife(
      p?.min_shelf_life_days != null ? String(p.min_shelf_life_days) : "",
    );
    setInactive(Boolean(p?.inactive));
    setError("");
    setNotice("");
  };

  const save = async (event: FormEvent) => {
    event.preventDefault();
    if (!selectedSku || disabled || busy) return;
    setBusy(true);
    setError("");
    setNotice("");
    try {
      const ok = await onSubmit(
        {
          type: "update_product",
          sku: selectedSku,
          name: name.trim(),
          category: category.trim(),
          reorder_point: Number(reorderPoint),
          weight_grams: parseOptionalInt(weightGrams),
          length_mm: parseOptionalInt(lengthMm),
          width_mm: parseOptionalInt(widthMm),
          height_mm: parseOptionalInt(heightMm),
          min_shelf_life_days: parseOptionalInt(minShelfLife),
          inactive,
        },
        state.version,
      );
      if (ok) setNotice(`Updated product master for ${selectedSku}.`);
    } catch (failure) {
      setError((failure as Error).message);
    } finally {
      setBusy(false);
    }
  };

  return (
    <details className="workflow-panel">
      <summary>Edit product master & dimensions</summary>
      <p>
        Update SKU metadata, unit weight/dimensions (enforced during putaway and
        replenishment), minimum remaining shelf-life days for FEFO allocation,
        or deactivate an unused SKU.
      </p>
      <form onSubmit={save} className="workflow-form">
        <label>
          SKU
          <select
            aria-label="Edit product SKU"
            value={selectedSku}
            onChange={(e) => selectSku(e.target.value)}
          >
            <option value="">Select SKU</option>
            {state.products.map((p) => (
              <option key={p.sku} value={p.sku}>
                {p.sku} — {p.name}
                {p.inactive ? " (inactive)" : ""}
              </option>
            ))}
          </select>
        </label>
        <label>
          Name
          <input
            aria-label="Edit product name"
            value={name}
            onChange={(e) => setName(e.target.value)}
          />
        </label>
        <label>
          Category
          <input
            aria-label="Edit product category"
            value={category}
            onChange={(e) => setCategory(e.target.value)}
          />
        </label>
        <label>
          Reorder point
          <input
            aria-label="Edit product reorder point"
            type="number"
            min={0}
            value={reorderPoint}
            onChange={(e) => setReorderPoint(e.target.value)}
          />
        </label>
        <label>
          Unit weight (g)
          <input
            aria-label="Unit weight grams"
            type="number"
            min={1}
            placeholder="Optional"
            value={weightGrams}
            onChange={(e) => setWeightGrams(e.target.value)}
          />
        </label>
        <label>
          Length (mm)
          <input
            aria-label="Length mm"
            type="number"
            min={1}
            placeholder="Optional"
            value={lengthMm}
            onChange={(e) => setLengthMm(e.target.value)}
          />
        </label>
        <label>
          Width (mm)
          <input
            aria-label="Width mm"
            type="number"
            min={1}
            placeholder="Optional"
            value={widthMm}
            onChange={(e) => setWidthMm(e.target.value)}
          />
        </label>
        <label>
          Height (mm)
          <input
            aria-label="Height mm"
            type="number"
            min={1}
            placeholder="Optional"
            value={heightMm}
            onChange={(e) => setHeightMm(e.target.value)}
          />
        </label>
        <label>
          Min shelf-life (days)
          <input
            aria-label="Minimum shelf-life days"
            type="number"
            min={0}
            placeholder="Optional"
            value={minShelfLife}
            onChange={(e) => setMinShelfLife(e.target.value)}
          />
        </label>
        <label className="workflow-checkbox">
          <input
            type="checkbox"
            checked={inactive}
            onChange={(e) => setInactive(e.target.checked)}
          />{" "}
          Deactivate SKU (requires zero stock & no open orders/receipts)
        </label>
        <button
          className="btn primary"
          type="submit"
          disabled={disabled || busy || !selectedSku}
        >
          Save product
        </button>
      </form>
      <Feedback error={error} notice={notice} />
    </details>
  );
}

// -------------------------------------------------- location master editor

export function LocationEditorPanel({
  state,
  disabled,
  onSubmit,
}: {
  state: WarehouseState;
  disabled: boolean;
  onSubmit: Submit;
}) {
  const [code, setCode] = useState(state.locations[0]?.code ?? "");
  const current: Location | undefined = state.locations.find(
    (l) => l.code === code,
  );
  const [zone, setZone] = useState(current?.zone ?? "");
  const [pickSequence, setPickSequence] = useState(
    current?.pick_sequence != null ? String(current.pick_sequence) : "",
  );
  const [maxWeight, setMaxWeight] = useState(
    current?.max_weight_grams != null ? String(current.max_weight_grams) : "",
  );
  const [maxVolume, setMaxVolume] = useState(
    current?.max_volume_cm3 != null ? String(current.max_volume_cm3) : "",
  );
  const [inactive, setInactive] = useState(Boolean(current?.inactive));
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const [notice, setNotice] = useState("");

  const selectCode = (next: string) => {
    setCode(next);
    const l = state.locations.find((item) => item.code === next);
    setZone(l?.zone ?? "");
    setPickSequence(l?.pick_sequence != null ? String(l.pick_sequence) : "");
    setMaxWeight(l?.max_weight_grams != null ? String(l.max_weight_grams) : "");
    setMaxVolume(l?.max_volume_cm3 != null ? String(l.max_volume_cm3) : "");
    setInactive(Boolean(l?.inactive));
    setError("");
    setNotice("");
  };

  const save = async (event: FormEvent) => {
    event.preventDefault();
    if (!code || disabled || busy) return;
    setBusy(true);
    setError("");
    setNotice("");
    try {
      const ok = await onSubmit(
        {
          type: "update_location",
          code,
          zone: zone.trim(),
          pick_sequence: parseOptionalInt(pickSequence),
          max_weight_grams: parseOptionalInt(maxWeight),
          max_volume_cm3: parseOptionalInt(maxVolume),
          inactive: code === "STAGE-01" ? false : inactive,
        },
        state.version,
      );
      if (ok) setNotice(`Updated location ${code}.`);
    } catch (failure) {
      setError((failure as Error).message);
    } finally {
      setBusy(false);
    }
  };

  return (
    <details className="workflow-panel">
      <summary>Edit location pick sequence & physical limits</summary>
      <p>
        Configure serpentine pick-path sequence, maximum bin weight (grams),
        maximum volume (cm³), zone assignment, or deactivate empty bins.
      </p>
      <form onSubmit={save} className="workflow-form">
        <label>
          Location
          <select
            aria-label="Edit location code"
            value={code}
            onChange={(e) => selectCode(e.target.value)}
          >
            <option value="">Select location</option>
            {state.locations.map((l) => (
              <option key={l.code} value={l.code}>
                {l.code} ({l.zone} · {l.kind}
                {l.inactive ? " · inactive" : ""})
              </option>
            ))}
          </select>
        </label>
        <label>
          Zone
          <input
            aria-label="Edit location zone"
            value={zone}
            onChange={(e) => setZone(e.target.value)}
          />
        </label>
        <label>
          Pick sequence
          <input
            aria-label="Pick sequence"
            type="number"
            placeholder="Natural order"
            value={pickSequence}
            onChange={(e) => setPickSequence(e.target.value)}
          />
        </label>
        <label>
          Max weight (g)
          <input
            aria-label="Max weight grams"
            type="number"
            min={1}
            placeholder="No limit"
            value={maxWeight}
            onChange={(e) => setMaxWeight(e.target.value)}
          />
        </label>
        <label>
          Max volume (cm³)
          <input
            aria-label="Max volume cm3"
            type="number"
            min={1}
            placeholder="No limit"
            value={maxVolume}
            onChange={(e) => setMaxVolume(e.target.value)}
          />
        </label>
        {code !== "STAGE-01" && (
          <label className="workflow-checkbox">
            <input
              type="checkbox"
              checked={inactive}
              onChange={(e) => setInactive(e.target.checked)}
            />{" "}
            Deactivate bin (requires zero stock)
          </label>
        )}
        <button
          className="btn primary"
          type="submit"
          disabled={disabled || busy || !code}
        >
          Save location
        </button>
      </form>
      <Feedback error={error} notice={notice} />
    </details>
  );
}

// --------------------------------------------------- return QC dispositions

type ReturnQcLine = {
  line_id: string;
  sku: string;
  lot: string;
  authorized: number;
  received: number;
  disposed: number;
  remaining_for_qc: number;
};

type ReturnQcRecord = {
  id: string;
  line_id: string;
  disposition: string;
  quantity: number;
  notes: string;
  decided_by: string;
  decided_at: string;
};

export function ReturnQcPanel({
  state,
  disabled,
  request,
}: {
  state: WarehouseState;
  disabled: boolean;
  request: Request;
}) {
  const returns = state.receipts.filter((r) => Boolean(r.return_source));
  const [receiptId, setReceiptId] = useState(returns[0]?.id ?? "");
  const [lines, setLines] = useState<ReturnQcLine[]>([]);
  const [dispositions, setDispositions] = useState<ReturnQcRecord[]>([]);
  const [lineId, setLineId] = useState("");
  const [disposition, setDisposition] = useState("restock");
  const [quantity, setQuantity] = useState("1");
  const [notes, setNotes] = useState("QC inspection passed");
  const [loaded, setLoaded] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const [notice, setNotice] = useState("");

  const load = async (targetId?: string) => {
    const id = targetId ?? receiptId;
    if (!id) return;
    const res = await request(
      `${base(state)}/receipts/${encodeURIComponent(id)}/dispositions`,
    );
    const nextLines: ReturnQcLine[] = Array.isArray(res.lines) ? res.lines : [];
    setLines(nextLines);
    setDispositions(Array.isArray(res.dispositions) ? res.dispositions : []);
    if (nextLines.length && !nextLines.some((l) => l.line_id === lineId)) {
      setLineId(nextLines[0].line_id);
    }
    setLoaded(true);
  };

  const record = async (event: FormEvent) => {
    event.preventDefault();
    const qty = Number(quantity);
    if (
      disabled ||
      busy ||
      !receiptId ||
      !lineId ||
      !Number.isSafeInteger(qty) ||
      qty < 1
    ) {
      return;
    }
    setBusy(true);
    setError("");
    setNotice("");
    try {
      await request(
        `${base(state)}/receipts/${encodeURIComponent(receiptId)}/dispositions`,
        {
          line_id: lineId,
          disposition,
          quantity: qty,
          notes: notes.trim() || `QC ${disposition}`,
        },
      );
      setNotice(`Recorded ${disposition} disposition for ${qty} unit(s).`);
      await load(receiptId);
    } catch (failure) {
      setError((failure as Error).message);
    } finally {
      setBusy(false);
    }
  };

  return (
    <details className="workflow-panel">
      <summary>Return QC dispositions</summary>
      <p>
        Record formal quality-control dispositions (restock, quarantine,
        refurbish, or scrap) against physically received customer returns.
      </p>
      {!returns.length ? (
        <p>No customer return receipts are loaded in this facility.</p>
      ) : (
        <>
          <div className="workflow-form">
            <label>
              Return receipt
              <select
                aria-label="Return QC receipt"
                value={receiptId}
                onChange={(e) => {
                  setReceiptId(e.target.value);
                  setLoaded(false);
                }}
              >
                {returns.map((r) => (
                  <option key={r.id} value={r.id}>
                    {r.reference} ({r.status})
                  </option>
                ))}
              </select>
            </label>
            <button
              type="button"
              className="btn"
              disabled={disabled || busy || !receiptId}
              onClick={() => {
                setBusy(true);
                setError("");
                void load()
                  .catch((f) => setError((f as Error).message))
                  .finally(() => setBusy(false));
              }}
            >
              Load QC status
            </button>
          </div>
          {loaded && (
            <>
              <div className="workflow-plan">
                {lines.map((l) => (
                  <div className="workflow-task" key={l.line_id}>
                    <span>
                      <strong>
                        {l.sku} · {l.lot}
                      </strong>
                      <br />
                      Received {l.received} / {l.authorized} · Disposed{" "}
                      {l.disposed} · Remaining for QC: {l.remaining_for_qc}
                    </span>
                  </div>
                ))}
              </div>
              <form onSubmit={record} className="workflow-form">
                <label>
                  Return line
                  <select
                    aria-label="Return QC line"
                    value={lineId}
                    onChange={(e) => setLineId(e.target.value)}
                  >
                    {lines.map((l) => (
                      <option key={l.line_id} value={l.line_id}>
                        {l.sku} · {l.lot} ({l.remaining_for_qc} remaining)
                      </option>
                    ))}
                  </select>
                </label>
                <label>
                  Disposition
                  <select
                    aria-label="Return QC disposition"
                    value={disposition}
                    onChange={(e) => setDisposition(e.target.value)}
                  >
                    <option value="restock">Restock</option>
                    <option value="quarantine">Quarantine</option>
                    <option value="refurbish">Refurbish</option>
                    <option value="scrap">Scrap</option>
                  </select>
                </label>
                <label>
                  Quantity
                  <input
                    aria-label="Return QC quantity"
                    type="number"
                    min={1}
                    max={1_000_000}
                    value={quantity}
                    onChange={(e) => setQuantity(e.target.value)}
                  />
                </label>
                <label>
                  QC notes
                  <input
                    aria-label="Return QC notes"
                    value={notes}
                    onChange={(e) => setNotes(e.target.value)}
                  />
                </label>
                <button
                  className="btn primary"
                  type="submit"
                  disabled={disabled || busy || !lineId}
                >
                  Record disposition
                </button>
              </form>
              {dispositions.length > 0 && (
                <div className="workflow-plan">
                  {dispositions.map((d) => (
                    <div className="workflow-task" key={d.id}>
                      <span>
                        <strong>{d.disposition}</strong> · {d.quantity} unit(s) ·{" "}
                        {d.notes} (by {d.decided_by})
                      </span>
                    </div>
                  ))}
                </div>
              )}
            </>
          )}
        </>
      )}
      <Feedback error={error} notice={notice} />
    </details>
  );
}
