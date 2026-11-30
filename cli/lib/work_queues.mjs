// Persisted floor work queues, two-stage blind cycle count observations,
// and formal return QC dispositions for the terminal client.
import { safeText } from './client.mjs';

const text = value => safeText(String(value ?? ''));

function queryString(params) {
  const sp = new URLSearchParams();
  for (const [key, value] of Object.entries(params ?? {})) {
    if (value !== undefined && value !== null && value !== '') sp.set(key, String(value));
  }
  const s = sp.toString();
  return s ? `?${s}` : '';
}

export async function listWorkBatches(client, warehouse) {
  const response = await client.call('GET', client.warehousePath(warehouse, '/work-batches'));
  if (!response.ok) throw new Error(`HTTP ${response.status}: ${text(response.data?.error ?? 'Could not list work batches')}`);
  return response.data?.batches ?? [];
}

export async function listWorkTasks(client, warehouse, filters = {}) {
  const qs = queryString({
    batch_id: filters.batchId,
    kind: filters.kind,
    status: filters.status,
    zone: filters.zone,
    assigned_to: filters.assignedTo,
    limit: filters.limit,
  });
  const response = await client.call('GET', client.warehousePath(warehouse, `/wave-tasks${qs}`));
  if (!response.ok) throw new Error(`HTTP ${response.status}: ${text(response.data?.error ?? 'Could not list work tasks')}`);
  return response.data?.tasks ?? [];
}

export async function claimNextTask(client, warehouse, options = {}) {
  const body = {
    kind: options.kind || null,
    zone: options.zone || null,
    batch_id: options.batchId || null,
    lease_seconds: options.leaseSeconds ?? 900,
  };
  const response = await client.call('POST', client.warehousePath(warehouse, '/wave-tasks/claim-next'), body);
  if (!response.ok) throw new Error(`HTTP ${response.status}: ${text(response.data?.error ?? 'Could not claim work task')}`);
  return response.data;
}

export async function releaseTask(client, warehouse, taskId) {
  if (!taskId) throw new Error('Task ID is required');
  const response = await client.call('POST', client.warehousePath(warehouse, `/wave-tasks/${encodeURIComponent(taskId)}/release`), {});
  if (!response.ok) throw new Error(`HTTP ${response.status}: ${text(response.data?.error ?? 'Could not release work task')}`);
  return response.data;
}

export async function completeTask(client, warehouse, taskId, requestId = null) {
  if (!taskId) throw new Error('Task ID is required');
  const body = requestId ? { request_id: requestId } : {};
  const response = await client.call('POST', client.warehousePath(warehouse, `/wave-tasks/${encodeURIComponent(taskId)}/complete`), body);
  if (!response.ok) throw new Error(`HTTP ${response.status}: ${text(response.data?.error ?? 'Could not complete work task')}`);
  return response.data;
}

export async function submitCountObservation(client, warehouse, observation) {
  const counted = Number(observation?.counted);
  if (!observation?.sku || !observation?.lot || !observation?.location) {
    throw new Error('SKU, lot, and location are required for a blind count observation');
  }
  if (!Number.isSafeInteger(counted) || counted < 0 || counted > 1_000_000) {
    throw new Error('Counted quantity must be an integer from 0 to 1,000,000');
  }
  const body = {
    sku: String(observation.sku).trim(),
    lot: String(observation.lot).trim(),
    location: String(observation.location).trim(),
    counted,
    reason: String(observation.reason || 'Blind cycle count').trim(),
    ...(observation.workTaskId ? { work_task_id: observation.workTaskId } : {}),
  };
  const response = await client.call('POST', client.warehousePath(warehouse, '/counts/observations'), body);
  if (!response.ok) throw new Error(`HTTP ${response.status}: ${text(response.data?.error ?? 'Could not submit blind count')}`);
  return response.data;
}

export async function listCountObservations(client, warehouse, filters = {}) {
  const qs = queryString({
    status: filters.status,
    sku: filters.sku,
    location: filters.location,
    limit: filters.limit,
  });
  const response = await client.call('GET', client.warehousePath(warehouse, `/counts/observations${qs}`));
  if (!response.ok) throw new Error(`HTTP ${response.status}: ${text(response.data?.error ?? 'Could not list count observations')}`);
  return response.data?.observations ?? [];
}

export async function reviewCountObservation(client, warehouse, id, action, reason) {
  if (!['approve', 'reject'].includes(action)) throw new Error('Review action must be approve or reject');
  if (!id || !String(reason ?? '').trim()) throw new Error('Observation ID and review reason are required');
  const response = await client.call(
    'POST',
    client.warehousePath(warehouse, `/counts/observations/${encodeURIComponent(id)}/${action}`),
    { reason: String(reason).trim() },
  );
  if (!response.ok) throw new Error(`HTTP ${response.status}: ${text(response.data?.error ?? `Could not ${action} count observation`)}`);
  return response.data;
}

export async function listReturnDispositions(client, warehouse, receiptId) {
  if (!receiptId) throw new Error('Return receipt ID is required');
  const response = await client.call('GET', client.warehousePath(warehouse, `/receipts/${encodeURIComponent(receiptId)}/dispositions`));
  if (!response.ok) throw new Error(`HTTP ${response.status}: ${text(response.data?.error ?? 'Could not load return QC dispositions')}`);
  return response.data;
}

export async function recordReturnDisposition(client, warehouse, receiptId, input) {
  const qty = Number(input?.quantity);
  if (!receiptId || !input?.line_id) throw new Error('Return receipt ID and line ID are required');
  if (!['restock', 'quarantine', 'refurbish', 'scrap'].includes(input?.disposition)) {
    throw new Error('Disposition must be restock, quarantine, refurbish, or scrap');
  }
  if (!Number.isSafeInteger(qty) || qty < 1 || qty > 1_000_000) {
    throw new Error('Quantity must be an integer from 1 to 1,000,000');
  }
  const response = await client.call(
    'POST',
    client.warehousePath(warehouse, `/receipts/${encodeURIComponent(receiptId)}/dispositions`),
    {
      line_id: String(input.line_id).trim(),
      disposition: input.disposition,
      quantity: qty,
      notes: String(input.notes || `QC ${input.disposition}`).trim(),
      ...(input.command_request_id ? { command_request_id: input.command_request_id } : {}),
    },
  );
  if (!response.ok) throw new Error(`HTTP ${response.status}: ${text(response.data?.error ?? 'Could not record return disposition')}`);
  return response.data;
}
