#!/usr/bin/env node
import { writeFile } from 'node:fs/promises';
import { homedir } from 'node:os';
import path from 'node:path';
import { randomUUID } from 'node:crypto';
import { pathToFileURL } from 'node:url';
import { Client, originUrl, parseJson, safeText, timeoutFromEnv, tokenFromEnv } from './lib/client.mjs';
import { Journal, boundSession, sendOriginal } from './lib/journal.mjs';
import { visibleCommands } from './lib/commands.mjs';
import { Terminal } from './lib/terminal.mjs';
import { inspectJson, inspectText, inspectRows, scanProgress } from './lib/views.mjs';
import { rowWork, reviewSelectedWork, selectionFor, remainingTransferLines, shipmentReview } from './lib/workflows.mjs';
import { observationSession } from './lib/scanning.mjs';
import { workQueues } from './lib/queues.mjs';
import { readTablePage } from './lib/pages.mjs';
import { readOrderReview, readFulfillmentReview } from './lib/reviews.mjs';
import { fulfillmentSummary, remainingOrderLines, orderProgress } from './lib/fulfillment.mjs';
import { workSummary, outcomeSummary } from './lib/summaries.mjs';
import { collectWork } from './lib/entry.mjs';
import { connectSession } from './lib/connection.mjs';
import { OperationsBoard, refreshInterval, laneShortcuts, laneFor } from './lib/board.mjs';
import { visualConsole } from './lib/visual.mjs';
import { PLANS, planTasks, withCount, fetchPlan, parseGs1Scan, formatGs1Scan, requestZplLabels } from './lib/planning.mjs';
import {
  listWorkTasks,
  claimNextTask,
  releaseTask,
  completeTask,
  submitCountObservation,
  listCountObservations,
  reviewCountObservation,
  listReturnDispositions,
  recordReturnDisposition,
} from './lib/work_queues.mjs';
import { labelRequest, labelLines, listLabels, recordLabel, voidLabel } from './lib/carrier.mjs';
import { readConsole } from './lib/console.mjs';

export function argumentsFor(argv) {
  const result = {};
  for (let i = 0; i < argv.length; i++) {
    const name = argv[i];
    if (name === '--help' || name === '-h') { result.help = true; continue; }
    if (!['--url', '--warehouse', '--state-dir', '--once'].includes(name) || !argv[i + 1] || argv[i + 1].startsWith('--')) throw new Error(`Unknown or incomplete option: ${safeText(name)}`);
    if (result[name.slice(2)] !== undefined) throw new Error(`Repeated option: ${name}`);
    result[name.slice(2)] = argv[++i];
  }
  return result;
}
const help = `StateSet WMS operations center for Ghostty — Node.js >=22.12
Usage: stateset-warehouse-tui [--url ORIGIN] [--warehouse ID] [--state-dir DIRECTORY]
       stateset-warehouse-tui --once session|warehouses|inventory|orders|receipts|reconciliation|recovery|console

Set WMS_URL (default http://127.0.0.1:8088) and WMS_TOKEN or WMS_TOKEN_FILE.
Use an individual operator credential. Credentials are never saved in recovery files.
Recovery defaults to $XDG_STATE_HOME/stateset-warehouse or ~/.local/state/stateset-warehouse.
Commands record whole each units and actually observed serial labels.
Uncertain work keeps its exact original request until resolved. The repository's
cli/README.md describes recovery and terminal workflows. q exits menus; Ctrl-C exits safely.
Home: i inventory, o orders, w work, c recovery, r refresh (then Enter).
      m visual operations: flow, stock bins, configured plan, product/label previews.
WMS_TUI_GRAPHICS=auto|off|kitty selects terminal graphics; text remains available.
      t work queues. Tables: F3/f filters; F4/s sorting.
Compact panes: v shows full context. Reviews: j shows original JSON.
Home auto-refreshes every 15s; z pauses/resumes. WMS_TUI_REFRESH_SECONDS
sets 5..300 seconds, or 0 to start paused. Typing and task views pause reads.
Home lanes: a allocate, k pick, f pack, g ship, d inbound, b putaway,
e issues, u priority, l partial/package work. Shortcuts open fresh queue views.
Quantity fields: pack scans an actual reviewed packaging code and count.
Menus: /text searches, / clears, ? shows help. Tables: row number opens full
details; a opens highlighted row actions, n/p page, j shows page JSON,
r refreshes; Enter returns when no row is selected. Esc returns or cancels.`;
function scopeFor(client, session, warehouse) { return { origin: client.origin, tenant: session.identity.tenant, actor: session.identity.actor, warehouse }; }
async function selectWarehouse(client, ui, exclude) {
  const nextPage = Symbol('next facility page');
  let after = '';
  for (;;) {
    const page = await client.read(`/v1/warehouses?limit=100${after ? `&after=${encodeURIComponent(after)}` : ''}`);
    const items = page.warehouses.filter(({ warehouse }) => warehouse.id !== exclude).map(({ warehouse: row }) => [`${row.code} — ${row.name} (${row.id})`, row.id]);
    if (page.next_after) items.push(['Next page', nextPage]);
    const choice = await ui.menu('Select facility', items);
    if (choice === nextPage) { after = page.next_after; continue; }
    return choice;
  }
}
export { collectSerials } from './lib/scanning.mjs';
async function plannedWork(client, journal, scope, ui) {
  const kind = await ui.menu('Planned work (suggestions only; each task is reviewed and confirmed)', Object.entries(PLANS).map(([key, plan]) => [plan.label, key]));
  if (!kind) return;
  const session = await boundSession(client, scope);
  const plan = await fetchPlan(client, scope.warehouse, kind);
  const tasks = planTasks(kind, plan, scope.warehouse);
  if (!tasks.length) { ui.print(`\n${PLANS[kind].label}: nothing to do right now.`); await ui.pause(); return; }
  const task = await ui.menu(`${PLANS[kind].label} | plan v${plan.version} | ${tasks.length} tasks`, tasks.map(t => [t.label, t]));
  if (!task) return;
  if (task.needsCount && session.identity.role !== 'admin') {
    const raw = await ui.ask('Counted whole units (blind observation): ');
    if (raw === null) return;
    const countedCmd = withCount(task.command, raw);
    const obs = await submitCountObservation(client, scope.warehouse, {
      sku: countedCmd.sku,
      lot: countedCmd.lot,
      location: countedCmd.location,
      counted: countedCmd.counted,
      reason: countedCmd.reason ?? 'Scheduled blind cycle count',
    });
    ui.print(
      obs.status === 'verified_match'
        ? `\nVerified exact match at ${safeText(obs.location)} (${safeText(obs.sku)} · ${safeText(obs.lot)}).`
        : `\nVariance observation ${safeText(obs.id)} queued for administrator review.`,
    );
    await ui.pause();
    return;
  }
  let command = task.command;
  if (task.needsCount) command = withCount(command, await ui.ask('Counted whole units (blind count): '));
  await perform(client, journal, scope, ui, command, undefined, {
    expectedVersion: plan.version,
    resourceVersions: task.resource_versions ?? undefined,
  });
}
async function floorWorkQueue(client, journal, scope, ui) {
  const session = await boundSession(client, scope);
  const choice = await ui.menu('Floor work queue', [
    ['Claim next open task (atomic SKIP LOCKED)', 'claim'],
    ['View open & claimed tasks', 'list'],
  ]);
  if (!choice) return;
  let task = null;
  if (choice === 'claim') {
    const kind = await ui.ask('Filter task kind (putaway/batch_pick/replenishment/cycle_count or blank): ');
    const zone = await ui.ask('Filter zone (optional): ');
    const res = await claimNextTask(client, scope.warehouse, { kind: kind?.trim() || null, zone: zone?.trim() || null });
    if (!res.claimed || !res.task) {
      ui.print('\nNo claimable work tasks match those filters.');
      await ui.pause();
      return;
    }
    task = res.task;
  } else {
    const tasks = await listWorkTasks(client, scope.warehouse, { limit: 100 });
    const active = tasks.filter(t => t.status === 'open' || t.status === 'claimed');
    if (!active.length) { ui.print('\nNo open or claimed work tasks.'); await ui.pause(); return; }
    task = await ui.menu(`Floor work queue | ${active.length} active tasks`, active.map(t => [
      `[${safeText(t.kind)}] P${t.priority} | ${safeText(t.sku ?? 'task')} ${safeText(t.from_location ?? '')}${t.to_location ? ` -> ${safeText(t.to_location)}` : ''} | ${safeText(t.status)}${t.assigned_to ? ` (${safeText(t.assigned_to)})` : ''}`,
      t,
    ]));
    if (!task) return;
  }
  const action = await ui.menu(`Work task ${safeText(task.id.slice(0, 8))} [${safeText(task.kind)}]`, [
    ['Execute / submit & complete task', 'execute'],
    ...(task.status === 'claimed' ? [['Release task back to queue', 'release']] : []),
    ['Inspect task JSON', 'inspect'],
  ]);
  if (!action) return;
  if (action === 'inspect') { await inspectJson(ui, `Work task ${task.id}`, task); return; }
  if (action === 'release') {
    await releaseTask(client, scope.warehouse, task.id);
    ui.print(`\nReleased task ${safeText(task.id)}.`);
    await ui.pause();
    return;
  }
  if (task.kind === 'cycle_count') {
    const raw = await ui.ask('Counted whole units (blind observation): ');
    if (raw === null) return;
    const obs = await submitCountObservation(client, scope.warehouse, {
      sku: task.sku,
      lot: task.lot ?? 'DEFAULT',
      location: task.from_location,
      counted: Number(raw),
      reason: 'Floor work queue cycle count',
      workTaskId: task.id,
    });
    ui.print(`\nRecorded blind count (${safeText(obs.status)}) and completed task ${safeText(task.id.slice(0, 8))}.`);
    await ui.pause();
    return;
  }
  const cmd = task.payload?.command;
  if (cmd && typeof cmd.type === 'string') {
    await perform(client, journal, scope, ui, cmd, undefined, {
      resourceVersions: task.payload?.resource_versions ?? undefined,
      onCommitted: async requestId => {
        await completeTask(client, scope.warehouse, task.id, requestId);
      },
    });
  } else if (session.identity.role === 'admin' || task.assigned_to === session.identity.actor) {
    await completeTask(client, scope.warehouse, task.id);
    ui.print(`\nMarked task ${safeText(task.id.slice(0, 8))} completed.`);
    await ui.pause();
  }
}
async function countReviews(client, scope, ui) {
  const session = await boundSession(client, scope);
  const mode = await ui.menu('Blind cycle count observations', [
    ['Submit a blind count observation', 'submit'],
    ['Review observations queue', 'list'],
  ]);
  if (!mode) return;
  if (mode === 'submit') {
    const sku = await ui.ask('SKU: ');
    const lot = await ui.ask('Lot (e.g. DEFAULT): ');
    const location = await ui.ask('Location: ');
    const counted = await ui.ask('Counted whole units: ');
    const reason = await ui.ask('Reason: ');
    if (!sku || !lot || !location || counted === null || !reason) return;
    const obs = await submitCountObservation(client, scope.warehouse, { sku, lot, location, counted: Number(counted), reason });
    ui.print(obs.status === 'verified_match' ? '\nVerified exact match.' : `\nObservation ${safeText(obs.id)} queued for administrator review.`);
    await ui.pause();
    return;
  }
  const observations = await listCountObservations(client, scope.warehouse, { status: 'pending_approval', limit: 100 });
  if (!observations.length) { ui.print('\nNo count variances pending approval.'); await ui.pause(); return; }
  const obs = await ui.menu(`Pending count variances (${observations.length})`, observations.map(o => [
    `${safeText(o.location)} | ${safeText(o.sku)} ${safeText(o.lot)} | counted ${o.counted}${typeof o.variance === 'number' ? ` (var ${o.variance >= 0 ? '+' : ''}${o.variance})` : ''} | by ${safeText(o.observed_by)}`,
    o,
  ]));
  if (!obs) return;
  if (session.identity.role !== 'admin') {
    await inspectJson(ui, `Count observation ${obs.id}`, obs);
    return;
  }
  const decision = await ui.menu(`Review ${safeText(obs.location)} ${safeText(obs.sku)}`, [
    ['Approve & post canonical stock count', 'approve'],
    ['Reject observation', 'reject'],
    ['Inspect JSON', 'inspect'],
  ]);
  if (!decision) return;
  if (decision === 'inspect') { await inspectJson(ui, `Count observation ${obs.id}`, obs); return; }
  const reason = await ui.ask(`${decision === 'approve' ? 'Approval' : 'Rejection'} reason: `);
  if (!reason) return;
  await reviewCountObservation(client, scope.warehouse, obs.id, decision, reason);
  ui.print(`\nCount observation ${decision === 'approve' ? 'approved and posted' : 'rejected'}.`);
  await ui.pause();
}
async function returnQc(client, scope, ui) {
  const receiptId = await ui.ask('Return receipt ID: ');
  if (!receiptId) return;
  const qc = await listReturnDispositions(client, scope.warehouse, receiptId.trim());
  const action = await ui.menu(`Return QC | ${safeText(receiptId.trim())}`, [
    ['Record QC disposition (restock/quarantine/refurbish/scrap)', 'record'],
    ['Inspect QC lines & history', 'inspect'],
  ]);
  if (!action) return;
  if (action === 'inspect') { await inspectJson(ui, `Return QC | ${receiptId.trim()}`, qc); return; }
  const line = await ui.menu('Select return line', (qc.lines ?? []).map(l => [
    `${safeText(l.sku)} ${safeText(l.lot)} | received ${l.received} | disposed ${l.disposed} | remaining ${l.remaining_for_qc}`,
    l,
  ]));
  if (!line) return;
  const disposition = await ui.menu('QC disposition', [
    ['Restock', 'restock'],
    ['Quarantine', 'quarantine'],
    ['Refurbish', 'refurbish'],
    ['Scrap', 'scrap'],
  ]);
  if (!disposition) return;
  const quantity = await ui.ask('Quantity: ');
  const notes = await ui.ask('QC notes: ');
  if (!quantity || !notes) return;
  await recordReturnDisposition(client, scope.warehouse, receiptId.trim(), {
    line_id: line.line_id,
    disposition,
    quantity: Number(quantity),
    notes,
  });
  ui.print(`\nRecorded ${disposition} disposition for ${quantity} unit(s).`);
  await ui.pause();
}
async function perform(client, journal, scope, ui, supplied, selection, planned = null) {
  if ((await journal.listForIdentity(scope)).some(record => !['committed', 'not_committed'].includes(record.stage))) throw new Error('Resolve your original pending work in Recovery before recording new work');
  const session = await boundSession(client, scope);
  let snapshot = await client.read(client.warehousePath(scope.warehouse));
  let command = supplied; let unit_inputs = [];
  if (!command) {
    const chosen = selection ? await reviewSelectedWork(client, snapshot, scope, selection, session.identity.role) : null;
    const spec = chosen?.spec ?? await ui.menu('Record warehouse work', visibleCommands(session.identity.role).map(c => [c.label, c]));
    if (!spec) return;
    ui.screen(spec.label);
    ui.line(`Facility: ${scope.warehouse} | reviewed v${snapshot.version}`);
    ui.line('Enter observed values. Esc cancels; Ctrl-C exits.', 'muted');
    for (const [name, value] of Object.entries(chosen?.identities ?? {})) ui.line(`Selected ${name}: ${value}`);
    ui.line('Quantity: enter each units, or pack to scan a packaging code.', 'muted');
    const collected = await collectWork(client, ui, scope, snapshot, spec, chosen, async () => {
      const warehouse = await selectWarehouse(client, ui, scope.warehouse);
      if (warehouse === null) { const error = new Error('Destination selection cancelled'); error.code = 'INPUT_CANCELLED'; throw error; }
      return warehouse;
    });
    command = collected.command; unit_inputs = collected.unit_inputs;
  }
  if (session.identity.role === 'oms' && command.type === 'create_order' && !command.source_order_id) throw new Error('OMS orders require an original source_order_id');
  if (command.type === 'create_warehouse') {
    scope = { ...scope, warehouse: `wh-${randomUUID()}` };
    snapshot = { version: 0 };
    ui.print(`New facility identity: ${scope.warehouse} | reviewed version 0`);
  }
  const observations = await observationSession(client, scope.warehouse, snapshot, command);
  const capture = () => observations.capture(prompt => ui.scan(prompt), { retry: true, progress: state => scanProgress(ui, state, scope, snapshot.version, command) });
  await capture();
  const requestId = randomUUID(); let request;
  const expectedVersion = planned?.resourceVersions && Number.isSafeInteger(planned?.expectedVersion) ? planned.expectedVersion : snapshot.version;
  for (;;) {
    const serial_inputs = observations.inputs;
    request = {
      request_id: requestId,
      expected_version: expectedVersion,
      ...(planned?.resourceVersions ? { resource_versions: planned.resourceVersions } : {}),
      command,
      ...(serial_inputs.length ? { serial_inputs } : {}),
      ...(unit_inputs.length ? { unit_inputs } : {}),
    };
    const review = await inspectText(ui, `Review actual work | ${scope.warehouse} | v${snapshot.version}`, workSummary(scope, request), { details: { scope, request }, prompt: '\nn next | p previous | Enter to confirm: ', allowUndo: observations.canUndo });
    if (review === 'undo') { observations.undo(); await capture(); continue; }
    if (!review) return;
    break;
  }
  ui.line(`Original request: ${request.request_id}`);
  if (await ui.ask('Record this observed work? Type yes: ') !== 'yes') return;
  const record = await journal.prepare(scope, request);
  const outcome = await sendOriginal(client, journal, record);
  if (outcome.stage === 'committed' && planned?.onCommitted) {
    await planned.onCommitted(request.request_id);
  }
  await inspectText(ui, `Recovery status: ${outcome.stage} | ${request.request_id}`, outcomeSummary(outcome), { details: outcome.events.at(-1).details, prompt: '\nn next | p previous | Enter to continue: ' });
  if (command.type === 'create_warehouse' && outcome.stage === 'committed') return scope.warehouse;
}
async function recover(client, journal, scope, ui, { localOnly = false } = {}) {
  const records = await journal.listForIdentity(scope);
  const record = await ui.menu('Original request recovery — all your facilities', records.map(r => [`${r.stage} | ${r.original.scope.warehouse} | ${r.request.command.type} | ${r.request.request_id}`, r]));
  if (!record) return;
  if (!await inspectJson(ui, 'Original request — preserved scope and complete body', { scope: record.original.scope, request: record.request, stage: record.stage })) return;
  if (['committed', 'not_committed'].includes(record.stage)) { await inspectJson(ui, `Original outcome: ${record.stage}`, record.events.at(-1).details); return; }
  if (localOnly) return;
  const action = await ui.menu('Recovery action', [['Look up original actor-owned command receipt', 'lookup'], ['Resend complete exact original request', 'retry']]);
  if (!action) return;
  if (action === 'lookup') {
    await boundSession(client, record.original.scope);
    const receipt = await client.read(client.warehousePath(record.original.scope.warehouse, `/commands/${encodeURIComponent(record.request.request_id)}`));
    if (receipt.found === true && receipt.result) {
      await journal.append(record, 'committed', { receipt }); ui.print('Original command receipt found and preserved.');
    } else ui.print('No receipt found. Outcome remains uncertain; preserve the original request.');
  } else if (await ui.ask('Resend the exact original request? Type yes: ') === 'yes') {
    const outcome = await sendOriginal(client, journal, record);
    await inspectJson(ui, `Original recovery status: ${outcome.stage}`, outcome.events.at(-1).details); return;
  }
  await ui.pause();
}
async function inspectOriginal(client, scope, ui, kind, id) {
  if (kind === 'orders') {
    await inspectJson(ui, `Original order | ${id}`, await readOrderReview(client, scope.warehouse, id));
  } else await inspectJson(ui, `Original receiving record | ${id}`, await client.read(client.warehousePath(scope.warehouse, `/${kind}/${encodeURIComponent(id)}`)));
}
async function selectedActions(client, journal, scope, ui, kind, row, version) {
  const session = await boundSession(client, scope);
  const work = rowWork(kind, row, session.identity.role, scope.warehouse);
  const action = await ui.menu('Selected record actions', [
    ['Review complete original record', 'review'],
    ...work.map(spec => [spec.label, spec]),
    ...(kind === 'exceptions' && row.order_id ? [['Review linked order and shipments', 'linked-order']] : []),
    ...(kind === 'orders' ? [['Shipment packages and handoffs', 'packages']] : []),
    ...(kind === 'orders' ? [['Review remaining fulfillment work', 'remaining']] : []),
    ...(kind === 'shipments' ? [['Carrier labels', 'carrier-labels']] : []),
    ...(kind === 'shipments' && !row.closure && ['operator', 'admin'].includes(session.identity.role) ? [['Record carrier label (from the carrier system)', 'carrier-record']] : []),
    ...(kind === 'shipments' && ['operator', 'admin'].includes(session.identity.role) ? [['Void active carrier label', 'carrier-void']] : []),
  ], { intro: [kind === 'lots' ? `${row.sku} | ${row.lot}` : kind === 'stocks' ? `${row.sku} | ${row.lot} | ${row.location}` : `${kind === 'exceptions' ? row.category : row.reference} | ${row.id}`, `Selected facility: ${scope.warehouse} | snapshot v${version}`] });
  if (!action) return;
  if (action === 'carrier-labels') {
    const labels = await listLabels(client, scope.warehouse, row.id);
    await inspectText(ui, `Carrier labels | package ${row.id}`, labelLines(labels).join('\n'), { details: labels });
    return;
  }
  if (action === 'carrier-void') {
    const labels = await listLabels(client, scope.warehouse, row.id);
    const active = labels.find(l => !l.voided);
    if (!active) { ui.print('\nNo active carrier label on this package.'); await ui.pause(); return; }
    ui.screen(`Void carrier label | ${active.carrier} ${active.tracking_number}`);
    const reason = await ui.ask('void reason: ');
    if (await ui.ask(`Void active label ${active.id} (${active.tracking_number})? Type yes: `) !== 'yes') return;
    const voided = await voidLabel(client, scope.warehouse, row.id, active.id, reason);
    ui.print(`Voided label ${voided.id}.`);
    await ui.pause();
    return;
  }
  if (action === 'carrier-record') {
    ui.screen(`Record carrier label | package ${row.reference ?? row.id}`);
    ui.line('Copy the label the carrier issued. Recording is not a handoff and moves no stock.', 'muted');
    const body = labelRequest({
      carrier: await ui.ask('carrier: '), service: await ui.ask('service: '), tracking: await ui.ask('tracking number: '),
      amount: await ui.ask('rate amount (optional, exact decimal): '), currency: await ui.ask('rate currency (e.g. USD; blank if no rate): '),
      url: await ui.ask('label link (https://...): '),
    });
    if (await ui.ask(`Record ${body.carrier} ${body.tracking_number} on package ${row.id}? Type yes: `) !== 'yes') return;
    const recorded = await recordLabel(client, scope.warehouse, row.id, body);
    ui.print(`Recorded active label ${recorded.id}. If the response was lost, list carrier labels before retrying.`);
    await ui.pause();
    return;
  }
  if (action === 'review') {
    if (['stocks', 'exceptions', 'transfers', 'lots', 'shipments'].includes(kind)) await inspectJson(ui, `Original selected ${kind === 'stocks' ? 'stock row' : kind === 'exceptions' ? 'exception' : kind === 'lots' ? 'lot' : kind === 'shipments' ? 'shipment package' : 'transfer'}`, row);
    else await inspectOriginal(client, scope, ui, kind, row.id);
    return;
  }
  if (action === 'linked-order') { await inspectOriginal(client, scope, ui, 'orders', row.order_id); return; }
  if (action === 'remaining') {
    const review = await readFulfillmentReview(client, scope, row.id, version);
    await inspectText(ui, 'Remaining fulfillment work', fulfillmentSummary(scope, review), { details: { scope, ...review } });
    return;
  }
  if (action === 'packages') {
    await inspectRows(ui, 'shipments', async () => {
      const page = await shipmentReview(client, scope, row.id);
      return { title: `Shipment packages | ${row.reference} | v${page.version}`, rows: page.packages, version: page.version, warehouseId: scope.warehouse };
    }, { onAction: (pack, version) => selectedActions(client, journal, scope, ui, 'shipments', pack, version) });
    return;
  }
  let lineId;
  if (['receive', 'pick', 'unpick', 'receive_transfer'].includes(action.type)) {
    const lines = action.type === 'receive_transfer' ? remainingTransferLines(row) : kind === 'orders' ? remainingOrderLines(row, action.type) : row.lines;
    const progress = kind === 'orders' ? orderProgress(row) : null;
    lineId = await ui.menu('Select original line', lines.map(line => [
      `${line.id} | ${line.sku}${line.lot ? ` | ${line.lot}` : ''} | ${action.type === 'receive_transfer' ? `in transit ${line.quantity - line.received - line.lost}` : progress && !progress.error ? `${action.type === 'pick' ? 'to pick' : 'picked / unshipped'} ${progress.lines.find(original => original.id === line.id)[action.type === 'pick' ? 'to_pick' : 'staged']}` : `ordered ${line.quantity}`} each`, line.id,
    ]));
    if (lineId === null) return;
  }
  let holdId;
  if (action.type === 'release_lot_hold') {
    holdId = await ui.menu('Select original hold', row.control.holds.map(hold => [`${hold.id} | ${hold.reason}`, hold.id]));
    if (holdId === null) return;
  }
  try { await perform(client, journal, scope, ui, undefined, selectionFor(scope, kind, row, version, action.type, lineId, holdId)); }
  catch (error) { if (error.code !== 'INPUT_CANCELLED') throw error; }
}
async function readView(client, scope, ui, kind, journal, settings = {}) {
  const base = client.warehousePath(scope.warehouse);
  if (['lots', 'transfers'].includes(kind)) {
    await inspectRows(ui, kind, cursor => readTablePage(client, scope.warehouse, kind, cursor), {
      serverPaged: true,
      onAction: (row, version) => selectedActions(client, journal, scope, ui, kind, row, version),
    }); return;
  }
  if (['stocks', 'products', 'locations', 'orders', 'receipts', 'exceptions', 'activity', 'movements'].includes(kind)) {
    await inspectRows(ui, kind, async () => {
      const snapshot = await client.read(base);
      const title = { stocks: 'Inventory', locations: 'Bins', receipts: 'Receiving / returns' }[kind] ?? kind;
      return { title: `${title} | ${scope.warehouse} | snapshot v${snapshot.version}`, rows: snapshot[kind], version: snapshot.version, locations: snapshot.locations, warehouseId: scope.warehouse };
    }, { filter: settings.filter, sort: settings.sort, onAction: ['stocks', 'orders', 'receipts', 'exceptions'].includes(kind)
      ? (row, version) => selectedActions(client, journal, scope, ui, kind, row, version) : undefined }); return;
  }
  if (kind === 'serials' || kind === 'serial-history') {
    const sku = await ui.ask('Exact SKU: '); const serial = await ui.ask('Exact serial (empty for page): ');
    if (!sku || serial === null) return;
    if (kind === 'serial-history' && !serial) throw new Error('Serial history requires the original literal serial');
    let after = '';
    for (;;) {
      const page = await client.read(`/v1/${kind}?warehouse_id=${encodeURIComponent(scope.warehouse)}&sku=${encodeURIComponent(sku)}${serial ? `&serial=${encodeURIComponent(serial)}` : ''}&limit=100${after ? `&after=${encodeURIComponent(after)}` : ''}`);
      if (!await inspectJson(ui, `${kind} | ${scope.warehouse}`, page)) return;
      if (!page.next_cursor || await ui.ask('Next page? (yes/no): ') !== 'yes') break;
      after = page.next_cursor;
    }
    return;
  } else if (kind === 'order-detail' || kind === 'receipt-detail') {
    const id = await ui.ask('Original record ID: '); if (!id) return;
    await inspectOriginal(client, scope, ui, kind === 'order-detail' ? 'orders' : 'receipts', id);
    return;
  } else if (kind === 'history') {
    const section = await ui.menu('Retained history', ['orders', 'receipts', 'movements', 'activity', 'exceptions'].map(s => [s, s])); if (!section) return;
    let before = '';
    for (;;) {
      const page = await client.read(`${base}/history/${section}?limit=100${before ? `&before=${before}` : ''}`);
      if (!await inspectJson(ui, `Retained ${section} | ${scope.warehouse}`, page)) return;
      if (!page.next_cursor || await ui.ask('Next page? (yes/no): ') !== 'yes') break;
      before = page.next_cursor;
    }
    return;
  } else {
    const data = kind === 'reconciliation' ? await client.reconciliation(scope.warehouse) : await client.read({ operations: '/v1/operations/health' }[kind]);
    await inspectJson(ui, `${kind} | ${scope.warehouse}`, data);
  }
}
async function interop(client, journal, scope, ui) {
  const choice = await ui.menu('iCommerce interoperability', [['Preview an upstream MoveInventory or CreateInventoryItem', 'preview'], ['Export actual iCommerce inventory with explicit location IDs', 'inventory']]);
  if (!choice) return;
  ui.print(choice === 'preview' ? 'Enter the strict preview JSON (kind, input and mappings/category). Decimal quantities must be strings.' : 'Enter mappings JSON: {"locations":{"7":"RECV-01",...},"lots":{}}');
  const raw = await ui.ask('JSON: '); if (!raw) return;
  parseJson(raw); // Reject unsafe numeric precision without rewriting wire fields.
  const response = await client.call('POST', client.warehousePath(scope.warehouse, `/icommerce/${choice}`), raw);
  if (!await inspectJson(ui, `iCommerce ${choice} | HTTP ${response.status}`, response.data)) return;
  if (!response.ok) return;
  if (choice === 'preview' && await ui.ask('Review this canonical command for actual execution? (yes/no): ') === 'yes') {
    // Refresh the execution review visibly; never translate an uncertain request.
    await perform(client, journal, scope, ui, response.data.command);
  }
}
async function scanGs1(client, scope, ui) {
  ui.screen(`Scan GS1 barcode | ${scope.warehouse}`);
  ui.line('Scan a GS1-128 / DataMatrix barcode or enter bracketed AIs like (01)...(10)...', 'muted');
  const raw = await ui.ask('GS1 scan: ', { allowGs1: true });
  if (!raw) return;
  const parsed = await parseGs1Scan(client, scope.warehouse, raw);
  await inspectText(ui, `Parsed GS1 scan | ${scope.warehouse}`, formatGs1Scan(parsed), { details: parsed });
}
async function printZplLabels(client, scope, ui) {
  const kind = await ui.menu('Print ZPL labels (4" x 2" / 4" x 6", 203 dpi)', [
    ['Storage / receiving bin label', 'location'],
    ['Product SKU label', 'product'],
    ['Packed shipment package label', 'package'],
    ['Active carrier label ZPL', 'carrier_label'],
    ['Serial unit label', 'serial'],
  ]);
  if (!kind) return;
  let item;
  if (kind === 'location') item = { kind, code: await ui.ask('Bin code: ') };
  else if (kind === 'product') item = { kind, sku: await ui.ask('SKU: ') };
  else if (kind === 'package') item = { kind, id: await ui.ask('Package ID: ') };
  else if (kind === 'carrier_label') item = { kind, package_id: await ui.ask('Package ID: ') };
  else item = { kind, sku: await ui.ask('SKU: '), serial: await ui.ask('Serial number: ') };
  const result = await requestZplLabels(client, scope.warehouse, [item]);
  await inspectText(ui, `Generated ZPL (${result.count} label)`, result.zpl, { details: result });
  const target = await ui.ask('Save ZPL to file path (leave blank to skip): ');
  if (target && target.trim()) {
    await writeFile(path.resolve(target.trim()), result.zpl, { encoding: 'utf8', mode: 0o600 });
    ui.print(`Saved ZPL to ${safeText(path.resolve(target.trim()))}`);
    await ui.pause();
  }
}
export async function main(argv = process.argv.slice(2), env = process.env) {
  const args = argumentsFor(argv); if (args.help) { console.log(help); return; }
  const [major, minor] = process.versions.node.split('.').map(Number);
  if (major < 22 || major === 22 && minor < 12) throw new Error('Node.js >=22.12 is required');
  const client = new Client(
    originUrl(args.url ?? env.WMS_URL ?? 'http://127.0.0.1:8088'),
    await tokenFromEnv(env),
    {
      timeoutMs: timeoutFromEnv(env.WMS_TUI_TIMEOUT_MS),
      reloadToken: env.WMS_TOKEN_FILE ? () => tokenFromEnv(env) : null,
    },
  );
  let session; let warehouse = args.warehouse ?? env.WMS_WAREHOUSE;
  const journal = new Journal(args['state-dir'] ?? env.WMS_TUI_STATE_DIR ?? path.join(env.XDG_STATE_HOME || path.join(homedir(), '.local/state'), 'stateset-warehouse'));
  if (args.once) {
    session = await client.session(); warehouse ??= session.default_warehouse_id;
    if (!warehouse) throw new Error('Select an explicit warehouse');
    const scope = scopeFor(client, session, warehouse); let data;
    if (args.once === 'session') data = session;
    else if (args.once === 'warehouses') data = await client.read('/v1/warehouses?limit=100');
    else if (args.once === 'recovery') data = (await journal.listForIdentity(scope)).map(r => ({ warehouse_id: r.original.scope.warehouse, request_id: r.request.request_id, command_type: r.request.command.type, stage: r.stage }));
    else if (args.once === 'reconciliation') data = await client.reconciliation(warehouse);
    else if (args.once === 'console') data = await readConsole(client, scope);
    else if (['inventory', 'orders', 'receipts'].includes(args.once)) { const snapshot = await client.read(client.warehousePath(warehouse)); data = { scope, version: snapshot.version, items: snapshot[args.once === 'inventory' ? 'stocks' : args.once] }; }
    else throw new Error('Unknown --once view; see --help');
    console.log(JSON.stringify(data, null, 2)); return;
  }
  if (!process.stdin.isTTY || !process.stdout.isTTY) throw new Error('Interactive mode requires a terminal; use --once for read-only automation');
  const refreshMs = refreshInterval(env.WMS_TUI_REFRESH_SECONDS); let boardPaused = refreshMs === 0;
  const ui = new Terminal(process.stdin, process.stdout, env);
  try {
    for (;;) {
      const previous = session;
      session = await connectSession(client, ui, {
        previous,
        ...(previous && warehouse ? { inspectRecovery: () => recover(client, journal, scopeFor(client, previous, warehouse), ui, { localOnly: true }) } : {}),
      });
      if (!session) break;
      warehouse ??= session.default_warehouse_id;
      if (!warehouse) throw new Error('Select an explicit warehouse');
      const scope = scopeFor(client, session, warehouse);
      const board = new OperationsBoard(client, journal, scope, session, { intervalMs: refreshMs }); board.paused = boardPaused;
      await board.refresh({ verifySession: false });
      const action = await ui.menu('WMS operations center', [
        ['Record observed warehouse work', 'work'], ['Inventory', 'stocks'], ['Products', 'products'], ['Bins', 'locations'], ['Orders', 'orders'], ['Receiving / returns', 'receipts'], ['Original order and shipment review', 'order-detail'], ['Original receiving record', 'receipt-detail'], ['Lots and holds', 'lots'], ['Facility transfers', 'transfers'], ['Serial custody', 'serials'], ['Serial history', 'serial-history'], ['Exceptions', 'exceptions'], ['Retained history', 'history'], ['Reconciliation', 'reconciliation'], ['Operations', 'operations'], ['Original request recovery', 'recovery'], ['iCommerce interop', 'interop'], ['Select facility', 'warehouse'], ['Work queues', 'queues'], ['Visual operations / labels', 'visual'], ['Planned work: putaway, batch picks, counts, replenishment', 'planned'], ['Scan GS1 barcode', 'gs1-scan'], ['Print ZPL labels', 'zpl-labels'], ['Floor work queue (claim & execute tasks)', 'work-queue'], ['Blind cycle count & variance approvals', 'count-reviews'], ['Return QC dispositions', 'return-qc'],
      ], {
        context: () => board.context({ columns: ui.columns }), tickMs: 5000, onTick: state => board.tick(state),
        localActions: { r: () => board.refresh(), z: () => { board.togglePause(); boardPaused = board.paused; } },
        compactHint: ['i stock · o orders · w work · t queues', 'r refresh · z auto on/off · v info · ? · q'],
        sections: { 1: 'WORK & INVENTORY', 9: 'TRACEABILITY & CONTROL', 16: 'OPERATIONS & RECOVERY' },
        shortcuts: { i: 'stocks', o: 'orders', w: 'work', c: 'recovery', t: 'queues', m: 'visual', ...Object.fromEntries(Object.keys(laneShortcuts).map(key => [key, `lane:${key}`])) },
        hint: ['i inventory · o orders · w work · t queues · c recovery', 'r refresh · z pause/resume · / search · v context · ? help · q exit'],
      });
      if (!action) break;
      session = board.session; const snapshot = board.queueSnapshot;
      try {
        if (action === 'recovery') { await recover(client, journal, scope, ui, { localOnly: Boolean(board.sessionError) }); continue; }
        if (board.sessionError) throw new Error('Live identity verification is held. Retry the connection before opening server work.');
        if (action === 'work') warehouse = await perform(client, journal, scope, ui) ?? warehouse;
        else if (action === 'planned') await plannedWork(client, journal, scope, ui);
        else if (action === 'gs1-scan') await scanGs1(client, scope, ui);
        else if (action === 'zpl-labels') await printZplLabels(client, scope, ui);
        else if (action === 'work-queue') await floorWorkQueue(client, journal, scope, ui);
        else if (action === 'count-reviews') await countReviews(client, scope, ui);
        else if (action === 'return-qc') await returnQc(client, scope, ui);
        else if (action === 'warehouse') warehouse = await selectWarehouse(client, ui) ?? warehouse;
        else if (action === 'interop') await interop(client, journal, scope, ui);
        else if (action === 'visual') await visualConsole(client, scope, ui);
        else if (action === 'queues') {
          const queue = await ui.menu('Work queues', workQueues(snapshot).map(queue => [`${queue.label} | ${queue.count ?? '?'} records`, queue]), {
            intro: [`Facility: ${warehouse}`, snapshot.error ? 'Counts unavailable. Choose a queue to retry its view.' : `Counts from snapshot v${snapshot.version}. Opens a fresh view.`],
          });
          if (queue) await readView(client, scope, ui, queue.kind, journal, queue);
        }
        else if (action.startsWith('lane:')) {
          const queue = laneFor(action.slice(5), snapshot);
          if (queue) await readView(client, scope, ui, queue.kind, journal, queue);
        }
        else await readView(client, scope, ui, action, journal);
      } catch (error) {
        if (error.code === 'INPUT_CANCELLED') continue;
        ui.print(`\nHeld: ${safeText(error.message)}\nExisting original requests remain in Recovery.`); await ui.pause();
      }
    }
  } finally { ui.close(); }
}
if (process.argv[1] && import.meta.url === pathToFileURL(path.resolve(process.argv[1])).href) {
  main().catch(error => { console.error(`Warehouse TUI: ${safeText(error.message)}`); process.exitCode = 1; });
}
