import { readFile } from 'node:fs/promises';

export function parseJson(text) {
  return JSON.parse(text, (_key, value, context) => {
    if (typeof value === 'number' && (!Number.isSafeInteger(value) || !/^-?\d+$/.test(context?.source ?? String(value)))) {
      throw new Error('API numbers must be exact safe integers; encode decimal interop quantities as strings');
    }
    return value;
  });
}
export function safeText(value) {
  return String(value).replace(/[\x00-\x1f\x7f-\x9f\u202a-\u202e\u2066-\u2069]/g, c => `\\u${c.charCodeAt(0).toString(16).padStart(4, '0')}`);
}
export function originUrl(raw) {
  const url = new URL(raw);
  const loopback = ['localhost', '127.0.0.1', '[::1]'].includes(url.hostname);
  if ((url.protocol !== 'https:' && !(url.protocol === 'http:' && loopback)) || url.username || url.password || url.search || url.hash || url.pathname !== '/') {
    throw new Error('WMS_URL must be an HTTPS origin (HTTP allowed only on loopback), without credentials, path, query or fragment');
  }
  return url.origin;
}
export async function tokenFromEnv(env = process.env) {
  if (env.WMS_TOKEN && env.WMS_TOKEN_FILE) throw new Error('Choose WMS_TOKEN or WMS_TOKEN_FILE');
  const token = env.WMS_TOKEN_FILE ? (await readFile(env.WMS_TOKEN_FILE, 'utf8')).trim() : env.WMS_TOKEN;
  if (!token || /\s/.test(token)) throw new Error('Set WMS_TOKEN or WMS_TOKEN_FILE to an operator bearer credential');
  return token;
}
export function timeoutFromEnv(raw, fallback = 30000) {
  if (raw === undefined || String(raw).trim() === '') return fallback;
  const value = Number(raw);
  if (!Number.isSafeInteger(value) || value < 1000 || value > 300000) {
    throw new Error('WMS_TUI_TIMEOUT_MS must be an integer between 1000 and 300000');
  }
  return value;
}
export class Client {
  #token;
  #reloadToken;
  constructor(origin, token, { fetchImpl = fetch, timeoutMs = 30000, reloadToken = null } = {}) {
    this.origin = originUrl(origin); this.#token = token; this.#reloadToken = reloadToken; this.fetch = fetchImpl; this.timeoutMs = timeoutMs;
  }
  async #send(method, path, body) {
    return this.fetch(new URL(path, this.origin), {
      method, redirect: 'error', signal: AbortSignal.timeout(this.timeoutMs),
      headers: { authorization: `Bearer ${this.#token}`, accept: 'application/json', ...(body === undefined ? {} : { 'content-type': 'application/json' }) },
      ...(body === undefined ? {} : { body: typeof body === 'string' ? body : JSON.stringify(body) }),
    });
  }
  async call(method, path, body) {
    if (!path.startsWith('/v1/') || path.startsWith('//') || new URL(path, this.origin).origin !== this.origin) throw new Error('Invalid WMS API path');
    let response = await this.#send(method, path, body);
    if (response.status === 401 && method === 'GET' && this.#reloadToken) {
      const refreshed = await this.#reloadToken().catch(() => null);
      if (refreshed && refreshed !== this.#token) {
        await response.body?.cancel?.().catch(() => {});
        this.#token = refreshed;
        response = await this.#send(method, path, body);
      }
    }
    // Bound response memory even when a server or proxy misbehaves.
    const reader = response.body?.getReader(); const chunks = []; let bytes = 0;
    if (reader) {
      try {
        for (;;) {
          const { done, value } = await reader.read(); if (done) break;
          bytes += value.length; if (bytes > 16 * 1024 * 1024) throw new Error('WMS response exceeds 16 MiB'); chunks.push(value);
        }
      } finally { await reader.cancel().catch(() => {}); }
    }
    const raw = Buffer.concat(chunks).toString('utf8');
    let data;
    if (response.ok) {
      data = parseJson(raw);
    } else {
      try { data = parseJson(raw); } catch { data = { error: safeText(raw.trim().slice(0, 240) || `HTTP ${response.status} error`) }; }
    }
    return { status: response.status, ok: response.ok, data };
  }
  async read(path) {
    const response = await this.call('GET', path);
    if (!response.ok) throw new Error(`HTTP ${response.status}: ${safeText(response.data.error ?? response.data.message ?? 'WMS read failed')}`);
    return response.data;
  }
  async image(path) {
    const url = new URL(path, this.origin);
    if (!path.startsWith('/v1/') || path.startsWith('//') || url.origin !== this.origin || !url.pathname.startsWith('/v1/') || url.hash) throw new Error('Invalid WMS image path');
    const response = await this.fetch(url, { method: 'GET', redirect: 'error', signal: AbortSignal.timeout(this.timeoutMs),
      headers: { authorization: `Bearer ${this.#token}`, accept: 'image/png' } });
    const reader = response.body?.getReader(); const chunks = []; let bytes = 0;
    try {
      if (!response.ok || response.headers.get('content-type')?.split(';')[0].trim() !== 'image/png') throw new Error(`Product image unavailable (HTTP ${response.status}); refresh the preview`);
      if (!reader) throw new Error('Product image response is empty');
      for (;;) {
        const { done, value } = await reader.read(); if (done) break;
        bytes += value.length; if (bytes > 4 * 1024 * 1024) throw new Error('Product image exceeds 4 MiB'); chunks.push(value);
      }
      return Buffer.concat(chunks);
    } finally { await reader?.cancel().catch(() => {}); }
  }
  async session() {
    const session = await this.read('/v1/session');
    const identity = session.identity;
    if (!identity || !['tenant', 'actor', 'role'].every(k => typeof identity[k] === 'string' && identity[k])) throw new Error('WMS did not return a complete authenticated identity');
    return session;
  }
  // The complete proof from the synchronous endpoint when it fits its request
  // deadline; past it (HTTP 503), the same proof as a polled background run.
  async reconciliation(warehouse, { pollMs = 1000, waitMs = 660000, sleep = ms => new Promise(resolve => setTimeout(resolve, ms)) } = {}) {
    const base = this.warehousePath(warehouse, '/reconciliation');
    const direct = await this.call('GET', base);
    if (direct.ok) return direct.data;
    if (direct.status !== 503) throw new Error(`HTTP ${direct.status}: ${safeText(direct.data.error ?? 'WMS read failed')}`);
    const started = await this.call('POST', `${base}/runs`);
    if (started.status !== 202) throw new Error(`HTTP ${started.status}: ${safeText(started.data.error ?? 'Reconciliation run was not accepted')}`);
    const path = `${base}/runs/${encodeURIComponent(started.data.id)}`;
    for (const end = Date.now() + waitMs; Date.now() < end; await sleep(pollMs)) {
      const run = await this.read(path);
      if (run.status === 'succeeded') return run.result;
      if (run.status === 'failed') throw new Error(`Reconciliation run failed: ${safeText(run.error)}`);
    }
    throw new Error(`Reconciliation run ${safeText(started.data.id)} did not finish; poll it again later`);
  }
  warehousePath(warehouse, suffix = '') {
    if (typeof warehouse !== 'string' || !warehouse || ['.', '..'].includes(warehouse) || /[\x00-\x1f\x7f-\x9f]/.test(warehouse) || Buffer.byteLength(warehouse) > 240) throw new Error('Invalid original warehouse ID');
    return `/v1/warehouses/${encodeURIComponent(warehouse)}${suffix}`;
  }
}
