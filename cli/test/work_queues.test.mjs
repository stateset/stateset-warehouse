import test from 'node:test';
import assert from 'node:assert/strict';
import {
  listWorkBatches,
  listWorkTasks,
  claimNextTask,
  releaseTask,
  completeTask,
  submitCountObservation,
  listCountObservations,
  reviewCountObservation,
  listReturnDispositions,
  recordReturnDisposition,
} from '../lib/work_queues.mjs';
import { commands, commandForm, visibleCommands } from '../lib/commands.mjs';

function mockClient(handler) {
  const calls = [];
  return {
    calls,
    warehousePath: (w, suffix = '') => `/v1/warehouses/${encodeURIComponent(w)}${suffix}`,
    async call(method, path, body) {
      calls.push({ method, path, body });
      return handler(method, path, body);
    },
  };
}

test('work queue client helpers call the exact claim, release, and complete endpoints', async () => {
  const client = mockClient((method, path) => {
    if (path.endsWith('/work-batches')) return { ok: true, status: 200, data: { batches: [{ id: 'b-1', label: 'Wave 1' }] } };
    if (path.includes('/wave-tasks?')) return { ok: true, status: 200, data: { tasks: [{ id: 't-1', kind: 'putaway', status: 'open' }] } };
    if (path.endsWith('/claim-next')) return { ok: true, status: 200, data: { claimed: true, task: { id: 't-1', status: 'claimed' } } };
    if (path.endsWith('/release')) return { ok: true, status: 200, data: { id: 't-1', status: 'open' } };
    if (path.endsWith('/complete')) return { ok: true, status: 200, data: { id: 't-1', status: 'completed' } };
    return { ok: false, status: 404, data: { error: 'Not found' } };
  });

  const batches = await listWorkBatches(client, 'wh-1');
  assert.equal(batches.length, 1);
  const tasks = await listWorkTasks(client, 'wh-1', { kind: 'putaway', status: 'open' });
  assert.equal(tasks.length, 1);
  assert.match(client.calls[1].path, /kind=putaway&status=open/);

  const claimed = await claimNextTask(client, 'wh-1', { kind: 'putaway', zone: 'A', leaseSeconds: 600 });
  assert.equal(claimed.claimed, true);
  assert.deepEqual(client.calls[2].body, { kind: 'putaway', zone: 'A', batch_id: null, lease_seconds: 600 });

  await releaseTask(client, 'wh-1', 't-1');
  assert.equal(client.calls[3].path, '/v1/warehouses/wh-1/wave-tasks/t-1/release');

  await completeTask(client, 'wh-1', 't-1', 'req-123');
  assert.deepEqual(client.calls[4].body, { request_id: 'req-123' });
});

test('blind count observation submission and admin approval validate inputs and routes', async () => {
  const client = mockClient((method, path) => {
    if (method === 'POST' && path.endsWith('/counts/observations')) {
      return { ok: true, status: 200, data: { id: 'obs-1', status: 'pending_approval', variance_detected: true } };
    }
    if (method === 'GET' && path.includes('/counts/observations')) {
      return { ok: true, status: 200, data: { observations: [{ id: 'obs-1', status: 'pending_approval' }] } };
    }
    if (path.endsWith('/obs-1/approve')) {
      return { ok: true, status: 200, data: { observation: { id: 'obs-1', status: 'approved' } } };
    }
    return { ok: false, status: 400, data: { error: 'bad' } };
  });

  await assert.rejects(() => submitCountObservation(client, 'wh-1', { sku: 'A', lot: 'L', location: 'B', counted: -1 }), /0 to 1,000,000/);
  const obs = await submitCountObservation(client, 'wh-1', {
    sku: 'SKU-1',
    lot: 'DEFAULT',
    location: 'A-01',
    counted: 7,
    reason: 'Blind floor count',
    workTaskId: 't-9',
  });
  assert.equal(obs.status, 'pending_approval');
  assert.equal(client.calls[0].body.work_task_id, 't-9');

  const list = await listCountObservations(client, 'wh-1', { status: 'pending_approval' });
  assert.equal(list.length, 1);

  await assert.rejects(() => reviewCountObservation(client, 'wh-1', 'obs-1', 'bogus', 'reason'), /approve or reject/);
  const approved = await reviewCountObservation(client, 'wh-1', 'obs-1', 'approve', 'Recount verified');
  assert.equal(approved.observation.status, 'approved');
});

test('return QC disposition helpers validate allowed dispositions and quantities', async () => {
  const client = mockClient((method, path) => {
    if (method === 'GET' && path.endsWith('/dispositions')) {
      return { ok: true, status: 200, data: { lines: [{ line_id: 'l-1', remaining_for_qc: 2 }], dispositions: [] } };
    }
    if (method === 'POST' && path.endsWith('/dispositions')) {
      return { ok: true, status: 200, data: { id: 'd-1', disposition: 'quarantine', quantity: 2 } };
    }
    return { ok: false, status: 404, data: { error: 'missing' } };
  });

  const qc = await listReturnDispositions(client, 'wh-1', 'rec-1');
  assert.equal(qc.lines[0].remaining_for_qc, 2);

  await assert.rejects(() => recordReturnDisposition(client, 'wh-1', 'rec-1', { line_id: 'l-1', disposition: 'destroy', quantity: 1, notes: 'x' }), /restock, quarantine, refurbish, or scrap/);
  const rec = await recordReturnDisposition(client, 'wh-1', 'rec-1', { line_id: 'l-1', disposition: 'quarantine', quantity: 2, notes: 'Damaged seal' });
  assert.equal(rec.disposition, 'quarantine');
});

test('update_product and update_location forms are admin-only and parse optional integer attributes', async () => {
  assert.ok(visibleCommands('admin').some(c => c.type === 'update_product'));
  assert.ok(visibleCommands('admin').some(c => c.type === 'update_location'));
  assert.ok(!visibleCommands('operator').some(c => c.type === 'update_product'));
  assert.ok(!visibleCommands('operator').some(c => c.type === 'update_location'));

  const prodSpec = commands.find(c => c.type === 'update_product');
  const answers = ['SKU-1', 'Widget Pro', 'Hardware', '15', '500', '100', '80', '50', '30', 'no'];
  const cmd = await commandForm(prodSpec, async () => answers.shift());
  assert.deepEqual(cmd, {
    type: 'update_product',
    sku: 'SKU-1',
    name: 'Widget Pro',
    category: 'Hardware',
    reorder_point: 15,
    weight_grams: 500,
    length_mm: 100,
    width_mm: 80,
    height_mm: 50,
    min_shelf_life_days: 30,
    inactive: false,
  });

  const locSpec = commands.find(c => c.type === 'update_location');
  const locAnswers = ['A-01', 'Fast', '-5', '', '25000', 'no'];
  const locCmd = await commandForm(locSpec, async () => locAnswers.shift());
  assert.deepEqual(locCmd, {
    type: 'update_location',
    code: 'A-01',
    zone: 'Fast',
    pick_sequence: -5,
    max_weight_grams: null,
    max_volume_cm3: 25000,
    inactive: false,
  });
});
