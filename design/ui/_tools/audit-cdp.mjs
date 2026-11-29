// CDP-based design audit runner (no Playwright needed).
// Usage: node audit-cdp.mjs <chrome.exe> <audit-page.js> <width> <height> <file1.html> [file2.html ...]
import { spawn } from 'node:child_process';
import { mkdtempSync, readFileSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { pathToFileURL } from 'node:url';

const [,, chromeExe, auditJsPath, widthArg, heightArg, ...files] = process.argv;
const W = parseInt(widthArg, 10), H = parseInt(heightArg, 10);
if (!Number.isInteger(W) || !Number.isInteger(H) || W < 1 || H < 1 || !files.length) throw Error('Invalid viewport or no pages');
let PORT;
const auditSrc = readFileSync(auditJsPath, 'utf8');
const profile = mkdtempSync(join(tmpdir(), 'gfm-audit-'));
const chrome = spawn(chromeExe, [
  '--headless=new', '--disable-gpu', '--remote-debugging-port=0',
  `--user-data-dir=${profile}`, '--no-first-run', '--disable-extensions', 'about:blank'
], { stdio: 'ignore' });
let launchError;
chrome.on('error', e => { launchError = e; });

const sleep = ms => new Promise(r => setTimeout(r, ms));

async function waitDevtools() {
  for (let i = 0; i < 60; i++) {
    try {
      PORT = Number(readFileSync(join(profile, 'DevToolsActivePort'), 'utf8').split(/\r?\n/)[0]);
      if (!Number.isInteger(PORT) || PORT < 1) throw Error('Invalid debug port');
      const r = await fetch(`http://127.0.0.1:${PORT}/json/version`, { signal: AbortSignal.timeout(1500) });
      if (r.ok) return;
    } catch {}
    if (launchError || chrome.exitCode !== null) throw launchError ?? Error(`Browser exited ${chrome.exitCode}`);
    await sleep(300);
  }
  throw new Error('DevTools endpoint not reachable');
}

async function cdp(wsUrl, msg) {
  return new Promise((resolve, reject) => {
    const ws = new WebSocket(wsUrl);
    let id = 0;
    const pending = new Map();
    const send = (method, params = {}) => new Promise((res, rej) => {
      const mid = ++id;
      pending.set(mid, res);
      ws.send(JSON.stringify({ id: mid, method, params }));
    });
    ws.onopen = async () => {
      try {
        await send('Page.enable');
        await send('Emulation.setScrollbarsHidden', { hidden: true });
        await send('Emulation.setDeviceMetricsOverride', { width: W, height: H, deviceScaleFactor: 1, mobile: false });
        await send('Page.navigate', { url: msg.url });
        await sleep(1200);
        const ev = await send('Runtime.evaluate', {
          expression: auditSrc,
          awaitPromise: true,
          returnByValue: true,
          timeout: 60000,
        });
        resolve(ev);
      } catch (e) { reject(e); }
      finally { try { ws.close(); } catch {} }
    };
    ws.onmessage = e => {
      const data = JSON.parse(e.data);
      if (data.id && pending.has(data.id)) {
        const res = pending.get(data.id);
        pending.delete(data.id);
        res(data.result ?? data);
      }
    };
    ws.onerror = () => reject(new Error('ws error'));
  });
}

const report = {};
try {
await waitDevtools();
for (const f of files) {
  const url = pathToFileURL(f).href;
  const name = f.split(/[\\/]/).pop();
  try {
    const r = await fetch(`http://127.0.0.1:${PORT}/json/new?${encodeURIComponent(url)}`, { method: 'PUT' });
    const t = await r.json();
    const out = await cdp(t.webSocketDebuggerUrl, { url });
    const v = out?.result?.value ?? out?.value ?? out;
    const validBucket = bucket => bucket && typeof bucket === 'object' && !Array.isArray(bucket) &&
      Object.values(bucket).every(item => Number.isSafeInteger(item?.count) && item.count >= 0);
    if (!out?.exceptionDetails && v?.url === url && v?.viewport === `${W}x${H}` &&
        validBucket(v.mustFix) && validBucket(v.advisory)) {
      const mf = v.mustFix;
      const adv = v.advisory;
      const keys = typeof mf === 'object' && !Array.isArray(mf) ? Object.keys(mf) : [];
      const total = keys.reduce((s, k) => s + (mf[k]?.count ?? 0), 0);
      report[name] = { mustFixTotal: total, mustFix: mf, advisoryTotal: typeof adv === 'object' ? Object.keys(adv).reduce((s, k) => s + (adv[k]?.count ?? 0), 0) : 'n/a' };
      console.log(`\n=== ${name} ===  mustFix: ${total}  advisory: ${report[name].advisoryTotal}`);
      for (const k of keys) {
        console.log(`  MUSTFIX[${k}] count=${mf[k].count} :: ` + (mf[k].samples ?? []).slice(0, 4).join(' | ').slice(0, 360));
      }
    } else {
      report[name] = { error: 'unexpected result shape' };
      console.log(`\n=== ${name} ===  UNEXPECTED: ` + JSON.stringify(out).slice(0, 300));
    }
    await fetch(`http://127.0.0.1:${PORT}/json/close/${t.id}`).catch(()=>{});
  } catch (e) {
    report[name] = { error: String(e) };
    console.log(`\n=== ${name} ===  ERROR ${e}`);
  }
}
} finally {
  chrome.kill();
  await sleep(300);
  try { rmSync(profile, { recursive: true, force: true, maxRetries: 3 }); } catch (e) { console.warn(e.message); }
}
const errors = Object.values(report).filter(row => row.error).length;
console.log(`\nDONE pages=${Object.keys(report).length} errors=${errors}`);
process.exitCode = errors ? 2 : Object.values(report).some(row => row.mustFixTotal > 0) ? 1 : 0;
