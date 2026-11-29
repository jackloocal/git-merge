// Classify official audit textCollision samples by painted geometry.
// For each reported pair, clip both elements' glyph line boxes by every clipping
// ancestor (overflow hidden/clip AND auto/scroll scrollports) and intersect them.
// A pair with zero painted intersection is a measurement artifact, not a visible collision.
// Usage: node docs/tools/classify-collisions.mjs <chrome> <audit-page.js> <w> <h> <html...>
import { spawn } from 'node:child_process';
import { mkdtempSync, readFileSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { pathToFileURL } from 'node:url';

const [, , chromeExe, auditPath, widthText, heightText, ...files] = process.argv;
const width = Number(widthText), height = Number(heightText);
if (!chromeExe || !auditPath || !Number.isInteger(width) || !Number.isInteger(height) || !files.length) {
  console.error('usage: node docs/tools/classify-collisions.mjs <chrome> <audit-page.js> <w> <h> <html...>');
  process.exit(2);
}
const profile = mkdtempSync(join(tmpdir(), 'gfm-classify-'));
const chrome = spawn(chromeExe, ['--headless=new', '--disable-gpu', '--no-first-run', '--remote-debugging-port=0',
  `--user-data-dir=${profile}`, 'about:blank'], { stdio: 'ignore' });
const sleep = ms => new Promise(r => setTimeout(r, ms));
let port = 0;
try {
  for (let i = 0; i < 80; i++) {
    try {
      port = Number(readFileSync(join(profile, 'DevToolsActivePort'), 'utf8').split(/\r?\n/)[0]);
      if (port) { const r = await fetch(`http://127.0.0.1:${port}/json/version`); if (r.ok) break; }
    } catch {}
    if (chrome.exitCode !== null) throw Error(`browser exited ${chrome.exitCode}`);
    await sleep(150);
  }
  if (!port) throw Error('debug endpoint unavailable');
  const auditSource = readFileSync(auditPath, 'utf8');
  let totalVisible = 0, totalClipped = 0, errors = 0;
  for (const file of files) {
    const url = pathToFileURL(file).href;
    const target = await (await fetch(`http://127.0.0.1:${port}/json/new?${encodeURIComponent(url)}`, { method: 'PUT' })).json();
    try {
      const out = await new Promise((resolve, reject) => {
        const ws = new WebSocket(target.webSocketDebuggerUrl);
        let id = 0; const pending = new Map();
        const send = (method, params = {}) => new Promise((res, rej) => {
          const n = ++id; pending.set(n, { res, rej }); ws.send(JSON.stringify({ id: n, method, params }));
        });
        ws.onmessage = e => {
          const m = JSON.parse(e.data);
          if (m.id && pending.has(m.id)) { const p = pending.get(m.id); pending.delete(m.id); m.error ? p.rej(Error(m.error.message)) : p.res(m.result); }
        };
        ws.onerror = () => reject(Error('websocket failed'));
        ws.onopen = async () => {
          try {
            await send('Page.enable');
            await send('Emulation.setScrollbarsHidden', { hidden: true });
            await send('Emulation.setDeviceMetricsOverride', { width, height, deviceScaleFactor: 1, mobile: false });
            await send('Page.navigate', { url });
            await sleep(1200);
            const first = await send('Runtime.evaluate', { expression: auditSource, awaitPromise: true, returnByValue: true, timeout: 60000 });
            const audit = first?.result?.value;
            if (!audit) throw Error('audit returned no value');
            const samples = Object.values(audit.mustFix?.textCollision?.samples ?? {});
            // Selector, text prefix and page position from the label: `<sel> "<text>" @x,y x <sel> "<text>" @x,y`.
            const parsed = samples.map(s => {
              const m = String(s).match(/^(\S+) "(.*)" @(-?\d+),(-?\d+) x (\S+) "(.*)" @(-?\d+),(-?\d+)$/);
              return m ? { aSel: m[1], aText: m[2], ax: +m[3], ay: +m[4], bSel: m[5], bText: m[6], bx: +m[7], by: +m[8] } : null;
            }).filter(Boolean);
            const expr = `(() => {
              const norm = (s) => (s || '').trim().replace(/\\s+/g, ' ');
              // Nearest match by page position, then require the label's text prefix to match.
              const pick = (sel, x, y, text) => {
                const candidates = [...document.querySelectorAll(sel)].map(el => {
                  const r = el.getBoundingClientRect();
                  return { el, d: Math.abs(r.left - x) + Math.abs(r.top + scrollY - y) };
                }).sort((a, b) => a.d - b.d).slice(0, 5);
                for (const c of candidates) if (norm(c.el.textContent).startsWith(text)) return c.el;
                return null;
              };
              const painted = (el) => {
                // Union of visible glyph line boxes, clipped by every clipping ancestor.
                let clip = { left: -Infinity, right: Infinity, top: -Infinity, bottom: Infinity };
                for (let e = el; e && e !== document.documentElement; e = e.parentElement) {
                  const s = getComputedStyle(e);
                  if (e !== el && /auto|scroll|hidden|clip/.test(s.overflowX + s.overflowY)) {
                    const r = e.getBoundingClientRect();
                    clip = { left: Math.max(clip.left, r.left), right: Math.min(clip.right, r.right), top: Math.max(clip.top, r.top), bottom: Math.min(clip.bottom, r.bottom) };
                  }
                }
                const walker = document.createTreeWalker(el, NodeFilter.SHOW_TEXT);
                const rects = [];
                for (let n; (n = walker.nextNode()); ) {
                  if (!n.data.trim()) continue;
                  const range = document.createRange(); range.selectNodeContents(n);
                  for (const r of range.getClientRects()) {
                    const b = { left: Math.max(r.left, clip.left), right: Math.min(r.right, clip.right), top: Math.max(r.top, clip.top), bottom: Math.min(r.bottom, clip.bottom) };
                    if (b.right - b.left > 0.5 && b.bottom - b.top > 0.5) rects.push(b);
                  }
                }
                return rects;
              };
              const inter = (a, b) => Math.max(0, Math.min(a.right, b.right) - Math.max(a.left, b.left)) * Math.max(0, Math.min(a.bottom, b.bottom) - Math.max(a.top, b.top));
              const out = [];
              for (const p of ${JSON.stringify(parsed)}) {
                const A = pick(p.aSel, p.ax, p.ay, p.aText), B = pick(p.bSel, p.bx, p.by, p.bText);
                if (!A || !B) { out.push({ ...p, state: 'unresolved' }); continue; }
                const ra = painted(A), rb = painted(B);
                let hit = 0;
                for (const x of ra) for (const y of rb) hit += inter(x, y);
                out.push({ ...p, state: hit > 1 ? 'painted-overlap' : 'clipped-away', aRects: ra.length, bRects: rb.length, hitPx2: Math.round(hit) });
              }
              return JSON.stringify(out);
            })()`;
            const probe = await send('Runtime.evaluate', { expression: expr, returnByValue: true, timeout: 60000 });
            resolve(JSON.parse(probe.result.value));
          } catch (e) { try { ws.close(); } catch {} reject(e); }
        };
      });
      const counts = out.reduce((m, x) => { m[x.state] = (m[x.state] || 0) + 1; return m; }, {});
      totalVisible += counts['painted-overlap'] || 0;
      totalClipped += counts['clipped-away'] || 0;
      if (counts.unresolved) errors += counts.unresolved;
      console.log(`${file.split(/[\\\\/]/).pop()}: ${JSON.stringify(counts)}`);
      for (const x of out.filter(y => y.state === 'painted-overlap')) console.log(`  VISIBLE ${x.hitPx2}px² ${x.aSel} @${x.ax},${x.ay} x ${x.bSel} @${x.bx},${x.by}`);
      for (const x of out.filter(y => y.state === 'unresolved')) console.log(`  UNRESOLVED ${x.aSel} @${x.ax},${x.ay} x ${x.bSel} @${x.bx},${x.by}`);
    } catch (e) { errors++; console.log(`${file}: ERROR ${e.message}`); }
    finally { await fetch(`http://127.0.0.1:${port}/json/close/${target.id}`).catch(() => {}); }
  }
  console.log(`\nDONE painted-overlap=${totalVisible} clipped-away=${totalClipped} unresolved/errors=${errors}`);
  process.exitCode = totalVisible || errors ? 1 : 0;
} finally {
  chrome.kill(); await sleep(200);
  try { rmSync(profile, { recursive: true, force: true, maxRetries: 3 }); } catch {}
}
