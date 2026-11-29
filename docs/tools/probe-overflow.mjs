// 判定 textCollision 是否为"被裁剪元素"造成的几何误报：
// 对 .content 内元素，比较其矩形与 .content 的可视裁剪框；若完全在裁剪框外，则不可见。
import { spawn } from 'node:child_process';
import { pathToFileURL } from 'node:url';

const [, , chromeExe, widthArg, heightArg, ...files] = process.argv;
const W = +widthArg, H = +heightArg, PORT = 9339;
const chrome = spawn(chromeExe, ['--headless=new', '--disable-gpu', `--remote-debugging-port=${PORT}`,
  '--user-data-dir=' + process.env.TEMP + '\\gfm-probe', '--no-first-run', 'about:blank'], { stdio: 'ignore' });
const sleep = ms => new Promise(r => setTimeout(r, ms));
for (let i = 0; i < 60; i++) { try { const r = await fetch(`http://127.0.0.1:${PORT}/json/version`); if (r.ok) break; } catch {} await sleep(300); }

for (const f of files) {
  const url = pathToFileURL(f).href;
  const t = await (await fetch(`http://127.0.0.1:${PORT}/json/new?${encodeURIComponent(url)}`, { method: 'PUT' })).json();
  await new Promise((resolve, reject) => {
    const ws = new WebSocket(t.webSocketDebuggerUrl);
    let id = 0; const pend = new Map();
    const send = (m, p = {}) => new Promise(res => { const mid = ++id; pend.set(mid, res); ws.send(JSON.stringify({ id: mid, method: m, params: p })); });
    ws.onmessage = e => { const d = JSON.parse(e.data); if (d.id && pend.has(d.id)) { const fn = pend.get(d.id); pend.delete(d.id); fn(d.result); } };
    ws.onopen = async () => {
      try {
        await send('Emulation.setDeviceMetricsOverride', { width: W, height: H, deviceScaleFactor: 1, mobile: false });
        await send('Page.navigate', { url });
        await sleep(1200);
        const expr = `(() => {
          const c = document.querySelector('.content');
          if (!c) return JSON.stringify({ error: 'no .content' });
          const cs = getComputedStyle(c);
          const cr = c.getBoundingClientRect();
          const scrollable = /auto|scroll/.test(cs.overflowY);
          // 采样 content 内所有文本元素的底边是否越过 content 可视底边
          const items = [...c.querySelectorAll('*')].filter(el => {
            const txt = (el.textContent||'').trim();
            return txt && el.children.length === 0 && txt.length > 1;
          });
          let clipped = 0, visibleOverflow = 0;
          for (const el of items) {
            const r = el.getBoundingClientRect();
            if (r.height === 0) continue;
            if (r.bottom > cr.bottom + 0.5) clipped++;      // 越过内容区底边
            if (r.top >= cr.top && r.bottom <= cr.bottom) visibleOverflow += 0; // 正常
          }
          const sb = document.querySelector('.statusbar');
          const sbr = sb ? sb.getBoundingClientRect() : null;
          return JSON.stringify({
            viewport: [innerWidth, innerHeight],
            contentRect: { top: Math.round(cr.top), bottom: Math.round(cr.bottom) },
            contentOverflowY: cs.overflowY,
            scrollable,
            scrollHeight: c.scrollHeight, clientHeight: c.clientHeight,
            statusbarTop: sbr ? Math.round(sbr.top) : null,
            textNodesBeyondContentBottom: clipped,
            textNodesBeyondStatusbarTop: sbr ? items.filter(el => el.getBoundingClientRect().bottom > sbr.top + 0.5).length : null
          });
        })()`;
        const ev = await send('Runtime.evaluate', { expression: expr, returnByValue: true });
        console.log(f.split(/[\\/]/).pop(), ev?.result?.value ?? ev);
      } catch (e) { console.log(f, 'ERR', e.message); }
      finally { try { ws.close(); } catch {} resolve(); }
    };
    ws.onerror = () => reject(new Error('ws'));
  });
  await fetch(`http://127.0.0.1:${PORT}/json/close/${t.id}`).catch(() => {});
}
chrome.kill(); await sleep(200); process.exit(0);
