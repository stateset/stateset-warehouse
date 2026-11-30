// Server-planned work for the terminal: putaway, batch picks, cycle counts
// and due replenishment. Plans reserve and move nothing. Each chosen task is
// the plan's exact canonical command, recorded through the same reviewed,
// journaled save as hand-entered work.
import { safeText } from './client.mjs';

export const PLANS = Object.freeze({
  putaway: { label: 'Directed putaway', method: 'POST', suffix: '/putaway/plan', body: {} },
  batch: { label: 'Batch picking', method: 'POST', suffix: '/picking/batch-plan', body: {} },
  counts: { label: 'Cycle counts due', method: 'POST', suffix: '/counts/plan', body: {} },
  replenishment: { label: 'Replenishment due', method: 'GET', suffix: '/replenishment/due' },
});

const text = value => safeText(String(value ?? ''));

/** Flatten a verified plan into menu tasks: `{ label, command, needsCount }`. */
export function planTasks(kind, plan, warehouse) {
  if (!plan || plan.warehouse_id !== warehouse || !Number.isSafeInteger(plan.version)) throw new Error('Plan could not be verified for this facility');
  if (kind === 'putaway' || kind === 'replenishment') {
    if (!Array.isArray(plan.tasks)) throw new Error('Plan has no task list');
    return plan.tasks.map(task => {
      const c = task.command;
      const why = task.reason ? ` | ${text(task.reason).replaceAll('_', ' ')}` : '';
      return {
        label: `${text(c.sku)} ${text(c.lot)} | ${text(c.from)} -> ${text(c.to)} | ${text(c.quantity)} each${why}`,
        command: c,
        needsCount: false,
        resource_versions: task.resource_versions ?? null,
      };
    });
  }
  if (kind === 'batch') {
    if (!Array.isArray(plan.stops)) throw new Error('Plan has no stops');
    return plan.stops.flatMap(stop => (stop.picks ?? []).map(pick => ({
      label: `Stop ${text(stop.sequence)} ${text(stop.location)} | ${text(stop.sku)} ${text(stop.lot)} | tote ${text(pick.tote)} | ${text(pick.quantity)} each`,
      command: pick.command,
      needsCount: false,
      resource_versions: pick.resource_versions ?? null,
    })));
  }
  if (kind === 'counts') {
    if (!Array.isArray(plan.tasks)) throw new Error('Plan has no task list');
    return plan.tasks.map(task => ({
      label: `${text(task.location)} | ${text(task.sku)} ${text(task.lot)} | class ${text(task.class)} | ${task.last_counted_at ? `${text(task.overdue_days)} days overdue` : 'never counted'}`,
      command: task.command,
      needsCount: true,
      resource_versions: null,
    }));
  }
  throw new Error('Unknown plan');
}

/** A blind count's command with the counter's observed quantity filled in. */
export function withCount(command, raw) {
  const value = String(raw ?? '').trim();
  if (!/^(0|[1-9][0-9]{0,6})$/.test(value) || Number(value) > 1_000_000) throw new Error('Enter the counted whole units (0-1,000,000)');
  return { ...command, counted: Number(value) };
}

export async function fetchPlan(client, warehouse, kind) {
  const spec = PLANS[kind];
  if (!spec) throw new Error('Unknown plan');
  const response = await client.call(spec.method, client.warehousePath(warehouse, spec.suffix), spec.body);
  if (!response.ok) throw new Error(`HTTP ${response.status}: ${text(response.data?.error ?? 'Plan unavailable')}`);
  return response.data;
}

export async function parseGs1Scan(client, warehouse, data) {
  if (typeof data !== 'string' || !data) throw new Error('Scan data is required');
  const response = await client.call('POST', client.warehousePath(warehouse, '/scans/parse'), { data });
  if (!response.ok) throw new Error(`HTTP ${response.status}: ${text(response.data?.error ?? 'GS1 scan rejected')}`);
  return response.data;
}

export function formatGs1Scan(parsed) {
  if (!parsed || typeof parsed !== 'object') throw new Error('GS1 parse response could not be verified');
  const lines = [`Mapped SKU: ${parsed.sku ? text(parsed.sku) : 'none (unmapped GTIN)'}`];
  if (parsed.gtin) lines.push(`GTIN-14: ${text(parsed.gtin)}`);
  if (parsed.lot) lines.push(`Lot: ${text(parsed.lot)}`);
  if (parsed.expiry_date) lines.push(`Expiry date: ${text(parsed.expiry_date)}`);
  if (parsed.best_before_date) lines.push(`Best before: ${text(parsed.best_before_date)}`);
  if (parsed.serial) lines.push(`Serial: ${text(parsed.serial)}`);
  for (const el of parsed.elements ?? []) {
    lines.push(`(${text(el.ai)}) ${text(el.name)}: ${text(el.value)}${el.date ? ` [${text(el.date)}]` : ''}`);
  }
  return lines.join('\n');
}

export async function requestZplLabels(client, warehouse, labels) {
  if (!Array.isArray(labels) || !labels.length || labels.length > 200) throw new Error('Supply 1–200 labels');
  const response = await client.call('POST', client.warehousePath(warehouse, '/labels'), { labels });
  if (!response.ok) throw new Error(`HTTP ${response.status}: ${text(response.data?.error ?? 'Label generation failed')}`);
  if (typeof response.data?.zpl !== 'string') throw new Error('Label response did not contain ZPL');
  return response.data;
}
