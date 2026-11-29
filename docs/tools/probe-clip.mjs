// 几何误报判定：内容区内被裁掉的元素（滚出可视区）不应算可见重叠。
// 用法: node docs/tools/probe-clip.mjs <w> <h> <html...>
import { spawn } from 'node:child_process';
import { pathToFileURL } from 'node:url';

const [, , wArg, hArg, ...files] = process.argv;
const W = +wArg, H = +hArg, PORT = 9341;
const CHROME = 'C:/Program Files/Google/Chrome/Application/chrome.exe';
const chrome = spawn(CHROME, ['--headless=new', '--disable-gpu', `--remote-debugging-port=${PORT}`,
  '--user-data-dir=' + process.env.TEMP + '\\gfm-clip', '--no-first-run', 'about:blank'], { stdio: 'ignore' });
const sleep = ms => new Promise(r => setTimeout(r, ms));
for (let i = 0; i < 60; i++) { try { const r = await fetch(`http://127.0.0.1:${PORT}/json/version`); if (r.ok) break; } catch { } await sleep(300); }

for (const f of files) {
  const url = pathToFileURL(f).href;
  const t = await (await fetch(`http://127.0.0.1:${PORT}/json/new?${encodeURIComponent(url)}`, { method: 'PUT' })).json();
  await new Promise((resolve) => {
    const ws = new WebSocket(t.webSocketDebuggerUrl);
    let id = 0; const pend = new Map();
    const send = (m, p = {}) => new Promise(res => { const mid = ++id; pend.set(mid, res); ws.send(JSON.stringify({ id: mid, method: m, params: p })); });
    ws.onmessage = e => { const d = JSON.parse(e.data); if (d.id && pend.has(d.id)) { const fn = pend.get(d.id); pend.delete(d.id); fn(d.result); } };
    ws.onopen = async () => {
      try {
        await send('Emulation.setDeviceMetricsOverride', { width: W, height: H, deviceScaleFactor: 1, mobile: false });
        await send('Page.navigate', { url });
        await sleep(1300);
        const expr = `(() => {
          // 常规页用 .content/.statusbar；弹窗页（如 19）用 .dlg .body/.dlg footer
          const c = document.querySelector('.content') || document.querySelector('.dlg .body');
          const sb = document.querySelector('.statusbar') || document.querySelector('.dlg footer');
          if (!c || !sb) return JSON.stringify({page: location.pathname.split('/').pop(), error: 'missing .content/.statusbar'});
          const cr = c.getBoundingClientRect(), sr = sb.getBoundingClientRect();
          const cs = getComputedStyle(c);
          // 找出所有文本叶子节点
          const leaves = [...c.querySelectorAll('*')].filter(el => el.children.length === 0 && (el.textContent||'').trim().length > 1);
          const overlapSb = leaves.filter(el => {
            const r = el.getBoundingClientRect();
            return r.height > 0 && r.bottom > sr.top + 0.5;
          });
          // 其中真正可见于内容区裁剪框内的
          const visibleOverlap = overlapSb.filter(el => {
            const r = el.getBoundingClientRect();
            return r.top < cr.bottom && r.bottom > cr.top;
          });
          return JSON.stringify({
            page: location.pathname.split('/').pop(),
            contentBottom: Math.round(cr.bottom),
            statusbarTop: Math.round(sr.top),
            overflowY: cs.overflowY,
            scrollHeight: c.scrollHeight, clientHeight: c.clientHeight,
            scrollable: c.scrollHeight > c.clientHeight + 1,
            leavesBeyondStatusbar: overlapSb.length,
            visibleOverlap: visibleOverlap.length,
            sample: visibleOverlap.slice(0,3).map(el => (el.textContent||'').trim().slice(0,24))
          });
        })()`;
        const ev = await send('Runtime.evaluate', { expression: expr, returnByValue: true });
        console.log(ev?.result?.value ?? JSON.stringify(ev));
      } catch (e) { console.log('ERR', e.message); }
      finally { try { ws.close(); } catch { } resolve(); }
    };
    ws.onerror = () => resolve();
  });
  await fetch(`http://127.0.0.1:${PORT}/json/close/${t.id}`).catch(() => { });
}
chrome.kill(); await sleep(200); process.exit(0);
