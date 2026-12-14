#!/usr/bin/env node
/**
 * Frozen end-to-end performance benchmark harness for Drafthouse.
 *
 * Measures realistic workloads against a running release `ingress` + Postgres + ScyllaDB:
 *   1. collab_small  - 5 editors x 20 Yjs updates on a ~1 KB doc (contrasting easy workload)
 *   2. collab_large  - 5 editors x 20 Yjs updates on a ~200 KB doc (target realistic doc)
 *   3. http_api      - 40 concurrent workers, 1000 mixed API requests (500+ docs in DB)
 *   4. ws_connect    - 40 concurrent workers, 200 ticket + WS upgrade + initial sync cycles
 *
 * Every suite verifies real outputs, counts errors and work done, warms up once,
 * runs RUNS (default 5) measured iterations, and reports median and min..max range.
 */

import { createRequire } from 'node:module';
import { execFileSync } from 'node:child_process';
import { performance } from 'node:perf_hooks';
import { writeFileSync } from 'node:fs';

const require = createRequire(new URL('../frontend/package.json', import.meta.url));
const Y = require('yjs');

const API_URL = process.env.API_URL || 'http://127.0.0.1:18080';
const WS_URL = API_URL.replace(/^http/, 'ws');
const PG_CONTAINER = process.env.PG_CONTAINER || 'drafthouse-bench-pg';
const RUNS = Number(process.env.RUNS || 5);
const ONLY = process.env.ONLY ? new Set(process.env.ONLY.split(',')) : null;
const OUT_JSON = process.env.OUT_JSON || '';

const EMAIL = 'bench@drafthouse.test';
const PASSWORD = 'bench-password-1234';
const SHARED_OWNER_EMAIL = 'bench-owner2@drafthouse.test';

// --- Minimal lib0 varint / wire helpers matching nanoservices/collab/core/src/sync_protocol.rs ---
function writeVarUint(arr, n) {
  let v = n >>> 0;
  while (v > 0x7f) {
    arr.push((v & 0x7f) | 0x80);
    v >>>= 7;
  }
  arr.push(v);
}

function readVarUint(buf, state) {
  let num = 0;
  let mult = 1;
  while (true) {
    const b = buf[state.pos++];
    num += (b & 0x7f) * mult;
    if (b < 0x80) return num;
    mult *= 128;
  }
}

function encodeSyncFrame(step, payload) {
  const header = [0, step];
  writeVarUint(header, payload.length);
  const out = new Uint8Array(header.length + payload.length);
  out.set(header, 0);
  out.set(payload, header.length);
  return out;
}

function decodeSyncFrame(buf) {
  if (buf.length < 3) return null;
  const msgType = buf[0];
  if (msgType !== 0) return { msgType };
  const step = buf[1];
  const state = { pos: 2 };
  const len = readVarUint(buf, state);
  const payload = buf.subarray(state.pos, state.pos + len);
  return { msgType, step, payload };
}

// --- Stats helpers ---
function percentile(sorted, p) {
  if (sorted.length === 0) return 0;
  const idx = Math.min(sorted.length - 1, Math.floor((p / 100) * sorted.length));
  return sorted[idx];
}

function median(values) {
  const s = [...values].sort((a, b) => a - b);
  const mid = Math.floor(s.length / 2);
  return s.length % 2 === 0 ? (s[mid - 1] + s[mid]) / 2 : s[mid];
}

function summarizeRuns(name, runs, primaryKey, unit) {
  const primaries = runs.map((r) => r[primaryKey]);
  const p50s = runs.map((r) => r.p50Ms);
  const p95s = runs.map((r) => r.p95Ms);
  const totalWork = runs.reduce((a, r) => a + r.workDone, 0);
  const totalErrors = runs.reduce((a, r) => a + r.errors, 0);
  const sortedP = [...primaries].sort((a, b) => a - b);
  return {
    name,
    runs: runs.length,
    unit,
    median: Number(median(primaries).toFixed(2)),
    min: Number(sortedP[0].toFixed(2)),
    max: Number(sortedP[sortedP.length - 1].toFixed(2)),
    p50Ms: Number(median(p50s).toFixed(2)),
    p95Ms: Number(median(p95s).toFixed(2)),
    totalWork,
    totalErrors,
    raw: runs,
  };
}

// --- HTTP helpers ---
async function apiJson(path, { method = 'GET', token, body } = {}) {
  const headers = { 'Content-Type': 'application/json' };
  if (token) headers.Authorization = `Bearer ${token}`;
  const t0 = performance.now();
  const res = await fetch(`${API_URL}${path}`, {
    method,
    headers,
    body: body !== undefined ? JSON.stringify(body) : undefined,
  });
  const text = await res.text();
  const ms = performance.now() - t0;
  let json = null;
  if (text) {
    try {
      json = JSON.parse(text);
    } catch {
      json = null;
    }
  }
  return { status: res.status, json, text, ms };
}

function psql(sql) {
  return execFileSync(
    'docker',
    ['exec', '-i', PG_CONTAINER, 'psql', '-U', 'drafthouse', '-d', 'drafthouse', '-tAc', sql],
    { encoding: 'utf8' },
  ).trim();
}

async function ensureVerifiedUser(email, password) {
  let login = await apiJson('/auth/login', { method: 'POST', body: { email, password } });
  if (login.status === 200 && login.json?.access_token) {
    return login.json.access_token;
  }
  await apiJson('/auth/register', { method: 'POST', body: { email, password } });
  psql(`UPDATE users SET email_verified_at = now(), welcome_doc_created = true WHERE email = '${email}';`);
  login = await apiJson('/auth/login', { method: 'POST', body: { email, password } });
  if (login.status !== 200 || !login.json?.access_token) {
    throw new Error(`Failed to login seeded user ${email}: ${login.status} ${login.text}`);
  }
  return login.json.access_token;
}

async function seedDataset() {
  const token = await ensureVerifiedUser(EMAIL, PASSWORD);
  await ensureVerifiedUser(SHARED_OWNER_EMAIL, PASSWORD);

  const userId = psql(`SELECT id FROM users WHERE email = '${EMAIL}';`);
  const owner2Id = psql(`SELECT id FROM users WHERE email = '${SHARED_OWNER_EMAIL}';`);

  const existingOwned = Number(psql(`SELECT COUNT(*) FROM documents WHERE owner_id = '${userId}';`));
  if (existingOwned < 500) {
    const toInsert = 500 - existingOwned;
    psql(`
      INSERT INTO documents (owner_id, title, content, updated_at)
      SELECT '${userId}', 'Bench Doc ' || g, '# Bench Document ' || g || E'\n\nBody text.', now() - (g || ' seconds')::interval
      FROM generate_series(1, ${toInsert}) AS g;
    `);
  }

  const existingShared = Number(psql(`SELECT COUNT(*) FROM document_members WHERE user_id = '${userId}';`));
  if (existingShared < 50) {
    psql(`
      WITH new_docs AS (
        INSERT INTO documents (owner_id, title, content, updated_at)
        SELECT '${owner2Id}', 'Shared Bench Doc ' || g, '# Shared ' || g, now() - (g || ' seconds')::interval
        FROM generate_series(1, ${50 - existingShared}) AS g
        RETURNING id
      )
      INSERT INTO document_members (doc_id, user_id, role)
      SELECT id, '${userId}', 'editor'::member_role FROM new_docs
      ON CONFLICT DO NOTHING;
    `);
  }

  const hotDocId = psql(`SELECT id FROM documents WHERE owner_id = '${userId}' ORDER BY updated_at DESC LIMIT 1;`);
  return { token, userId, hotDocId };
}

// --- WebSocket client helper ---
async function openCollabClient(token, docId) {
  const ticketRes = await apiJson(`/documents/${docId}/ws-ticket`, { method: 'POST', token });
  if (ticketRes.status !== 201 || !ticketRes.json?.ticket) {
    throw new Error(`ws-ticket failed: ${ticketRes.status} ${ticketRes.text}`);
  }
  const url = `${WS_URL}/collab/${docId}?ticket=${encodeURIComponent(ticketRes.json.ticket)}`;
  const ydoc = new Y.Doc();
  const ytext = ydoc.getText('content');
  const listeners = new Set();

  const t0 = performance.now();
  const ws = new WebSocket(url);
  ws.binaryType = 'arraybuffer';

  let synced = false;
  let resolveSync;
  const syncPromise = new Promise((resolve, reject) => {
    resolveSync = resolve;
    const timer = setTimeout(() => reject(new Error('WS initial sync timeout')), 15000);
    ws.addEventListener('error', (e) => {
      clearTimeout(timer);
      reject(new Error(`WS error: ${e.message || 'unknown'}`));
    });
    ws.addEventListener('close', (e) => {
      if (!synced) {
        clearTimeout(timer);
        reject(new Error(`WS closed before sync: code=${e.code} reason=${e.reason}`));
      }
    });
    ws.addEventListener('message', (event) => {
      const buf = new Uint8Array(event.data);
      const frame = decodeSyncFrame(buf);
      if (!frame || frame.msgType !== 0) return;
      if (frame.step === 0) {
        // Server sent SyncStep1 -> respond with our SyncStep1 (empty state vector) to get SyncStep2
        const sv = Y.encodeStateVector(ydoc);
        ws.send(encodeSyncFrame(0, sv));
      } else if (frame.step === 1) {
        Y.applyUpdate(ydoc, frame.payload, 'remote');
        if (!synced) {
          synced = true;
          clearTimeout(timer);
          resolveSync(performance.now() - t0);
        }
      } else if (frame.step === 2) {
        Y.applyUpdate(ydoc, frame.payload, 'remote');
        for (const fn of listeners) fn(frame.payload);
      }
    });
  });

  const connectMs = await syncPromise;
  return {
    ws,
    ydoc,
    ytext,
    connectMs,
    onUpdate(fn) {
      listeners.add(fn);
      return () => listeners.delete(fn);
    },
    sendUpdate(updateBytes) {
      ws.send(encodeSyncFrame(2, updateBytes));
    },
    close() {
      return new Promise((resolve) => {
        if (ws.readyState === WebSocket.CLOSED) return resolve();
        ws.addEventListener('close', () => resolve(), { once: true });
        ws.close();
      });
    },
  };
}

// --- Suite 1 & 2: Collaborative editing benchmark ---
async function runCollabSuite(token, initialSizeBytes, editorsCount, editsPerEditor) {
  const create = await apiJson('/documents', {
    method: 'POST',
    token,
    body: { title: `collab-bench-${initialSizeBytes}` },
  });
  if (create.status !== 201 || !create.json?.id) {
    throw new Error(`create collab doc failed: ${create.status}`);
  }
  const docId = create.json.id;

  // Seed initial markdown content via SQL so room restores realistic size on first connect
  const para = 'The quick brown fox jumps over the lazy dog in Drafthouse markdown.\n';
  const repeats = Math.max(1, Math.ceil(initialSizeBytes / para.length));
  const initialContent = para.repeat(repeats).slice(0, initialSizeBytes);
  psql(`UPDATE documents SET content = repeat('a', ${initialContent.length}) WHERE id = '${docId}';`);

  const clients = [];
  for (let i = 0; i < editorsCount; i++) {
    clients.push(await openCollabClient(token, docId));
  }

  let errors = 0;
  for (const c of clients) {
    if (c.ytext.length !== initialContent.length) {
      errors++;
    }
  }

  // Observer is client 0; all editors send edits concurrently and wait for broadcast echo
  const latencies = [];
  const totalEdits = editorsCount * editsPerEditor;
  const tStart = performance.now();

  await Promise.all(
    clients.map(async (client, editorIdx) => {
      for (let i = 0; i < editsPerEditor; i++) {
        const marker = `|e${editorIdx}i${i}|`;
        const editStart = performance.now();

        let updateBytes = null;
        const capture = (u, origin) => {
          if (origin === 'local') updateBytes = u;
        };
        client.ydoc.on('update', capture);
        client.ydoc.transact(() => {
          client.ytext.insert(client.ytext.length, marker);
        }, 'local');
        client.ydoc.off('update', capture);

        // Wait until peer (next client in ring) observes the marker in its Y.Text
        const peer = clients[(editorIdx + 1) % clients.length];
        await new Promise((resolve, reject) => {
          const timer = setTimeout(() => {
            unsub();
            errors++;
            resolve();
          }, 15000);
          const unsub = peer.onUpdate(() => {
            if (peer.ytext.toString().includes(marker)) {
              clearTimeout(timer);
              unsub();
              latencies.push(performance.now() - editStart);
              resolve();
            }
          });
          client.sendUpdate(updateBytes);
        });
      }
    }),
  );

  const elapsedSec = (performance.now() - tStart) / 1000;

  // Verify convergence (outside timed region): wait briefly for final in-flight broadcasts
  let expectedAdded = 0;
  for (let e = 0; e < editorsCount; e++) {
    for (let i = 0; i < editsPerEditor; i++) {
      expectedAdded += `|e${e}i${i}|`.length;
    }
  }
  const expectedLen = initialContent.length + expectedAdded;
  const deadline = performance.now() + 2000;
  while (performance.now() < deadline && clients.some((c) => c.ytext.length !== expectedLen)) {
    await new Promise((r) => setTimeout(r, 10));
  }
  for (const c of clients) {
    if (c.ytext.length !== expectedLen) errors++;
  }

  await Promise.all(clients.map((c) => c.close()));

  // Clean up test doc so DB stays constant size across runs
  await apiJson(`/documents/${docId}`, { method: 'DELETE', token });

  latencies.sort((a, b) => a - b);
  return {
    opsPerSec: Number((latencies.length / elapsedSec).toFixed(2)),
    p50Ms: Number(percentile(latencies, 50).toFixed(2)),
    p95Ms: Number(percentile(latencies, 95).toFixed(2)),
    workDone: latencies.length,
    errors,
  };
}

// --- Suite 3: Concurrent HTTP API mix ---
async function runHttpSuite(token, hotDocId, concurrency, totalRequests) {
  const latencies = [];
  let errors = 0;
  let nextIdx = 0;
  const tStart = performance.now();

  async function worker() {
    while (true) {
      const idx = nextIdx++;
      if (idx >= totalRequests) break;
      const mod = idx % 20;
      let res;
      let ok = false;
      try {
        if (mod < 6) {
          // 30% GET /documents?limit=20
          res = await apiJson('/documents?limit=20', { token });
          ok = res.status === 200 && Array.isArray(res.json?.data) && res.json.data.length === 20;
        } else if (mod < 10) {
          // 20% GET /documents/{id}
          res = await apiJson(`/documents/${hotDocId}`, { token });
          ok = res.status === 200 && res.json?.id === hotDocId;
        } else if (mod < 14) {
          // 20% GET /documents/{id}/content
          res = await apiJson(`/documents/${hotDocId}/content`, { token });
          ok = res.status === 200 && typeof res.json?.content === 'string';
        } else if (mod < 17) {
          // 15% PATCH /documents/{id}
          res = await apiJson(`/documents/${hotDocId}`, {
            method: 'PATCH',
            token,
            body: { title: `Bench Hot ${idx}` },
          });
          ok = res.status === 200 && res.json?.id === hotDocId;
        } else {
          // 15% POST /documents/{id}/ws-ticket
          res = await apiJson(`/documents/${hotDocId}/ws-ticket`, { method: 'POST', token });
          ok = res.status === 201 && typeof res.json?.ticket === 'string';
        }
        latencies.push(res.ms);
        if (!ok) errors++;
      } catch {
        errors++;
      }
    }
  }

  await Promise.all(Array.from({ length: concurrency }, () => worker()));
  const elapsedSec = (performance.now() - tStart) / 1000;
  latencies.sort((a, b) => a - b);

  return {
    reqPerSec: Number((latencies.length / elapsedSec).toFixed(2)),
    p50Ms: Number(percentile(latencies, 50).toFixed(2)),
    p95Ms: Number(percentile(latencies, 95).toFixed(2)),
    workDone: latencies.length,
    errors,
  };
}

// --- Suite 4: Concurrent WS admission + initial sync ---
async function runWsConnectSuite(token, hotDocId, concurrency, totalConnects) {
  const latencies = [];
  let errors = 0;
  let nextIdx = 0;
  const tStart = performance.now();

  async function worker() {
    while (true) {
      const idx = nextIdx++;
      if (idx >= totalConnects) break;
      try {
        const t0 = performance.now();
        const client = await openCollabClient(token, hotDocId);
        latencies.push(performance.now() - t0);
        await client.close();
      } catch {
        errors++;
      }
    }
  }

  await Promise.all(Array.from({ length: concurrency }, () => worker()));
  const elapsedSec = (performance.now() - tStart) / 1000;
  latencies.sort((a, b) => a - b);

  return {
    connectsPerSec: Number((latencies.length / elapsedSec).toFixed(2)),
    p50Ms: Number(percentile(latencies, 50).toFixed(2)),
    p95Ms: Number(percentile(latencies, 95).toFixed(2)),
    workDone: latencies.length,
    errors,
  };
}

async function measureSuite(name, fn, primaryKey, unit) {
  if (ONLY && !ONLY.has(name)) return null;
  // 1 warmup run (not reported)
  await fn();
  const runs = [];
  for (let i = 0; i < RUNS; i++) {
    runs.push(await fn());
  }
  const summary = summarizeRuns(name, runs, primaryKey, unit);
  console.log(
    `${name.padEnd(14)} | median=${String(summary.median).padStart(8)} ${unit.padEnd(11)} ` +
      `(range ${summary.min}..${summary.max}) | p50=${summary.p50Ms}ms p95=${summary.p95Ms}ms ` +
      `| work=${summary.totalWork} errors=${summary.totalErrors}`,
  );
  return summary;
}

async function main() {
  const { token, hotDocId } = await seedDataset();
  const results = {};

  results.collab_small = await measureSuite(
    'collab_small',
    () => runCollabSuite(token, 1024, 5, 20),
    'opsPerSec',
    'ops/s',
  );
  results.collab_large = await measureSuite(
    'collab_large',
    () => runCollabSuite(token, 200 * 1024, 5, 20),
    'opsPerSec',
    'ops/s',
  );
  results.http_api = await measureSuite(
    'http_api',
    () => runHttpSuite(token, hotDocId, 40, 1000),
    'reqPerSec',
    'req/s',
  );
  results.ws_connect = await measureSuite(
    'ws_connect',
    () => runWsConnectSuite(token, hotDocId, 40, 200),
    'connectsPerSec',
    'conn/s',
  );

  if (OUT_JSON) {
    writeFileSync(OUT_JSON, JSON.stringify({ timestamp: new Date().toISOString(), results }, null, 2));
  }
}

main().catch((err) => {
  console.error(err);
  process.exit(1);
});
