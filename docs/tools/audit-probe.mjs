// Focused unclipped-geometry probe for the official audit-page textCollision samples.
// Usage: node docs/tools/audit-probe.mjs <chrome> <audit-page.js> <width> <height> <html...>
import { spawn } from 'node:child_process';
import { mkdtempSync, readFileSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { pathToFileURL } from 'node:url';
const [, , chromeExe, auditPath, widthText, heightText, ...files] = process.argv;
const width=Number(widthText),height=Number(heightText);
if(!Number.isInteger(width)||!Number.isInteger(height)||width<320||height<320||!files.length)throw Error('invalid viewport/files');
const profile=mkdtempSync(join(tmpdir(),'gfm-probe-'));
const chrome=spawn(chromeExe,['--headless=new','--disable-gpu','--no-first-run','--remote-debugging-port=0',`--user-data-dir=${profile}`,'about:blank'],{stdio:'ignore'});
let port;
const sleep=ms=>new Promise(r=>setTimeout(r,ms));
try{
  for(let i=0;i<80;i++){
    try{port=Number(readFileSync(join(profile,'DevToolsActivePort'),'utf8').split(/\r?\n/)[0]);if(port){const r=await fetch(`http://127.0.0.1:${port}/json/version`);if(r.ok)break;}}catch{}
    if(chrome.exitCode!==null)throw Error(`browser exited ${chrome.exitCode}`);
    await sleep(150);
  }
  if(!port)throw Error('debug endpoint unavailable');
  const source=readFileSync(auditPath,'utf8');
  for(const file of files){
    const url=pathToFileURL(file).href;
    const target=await(await fetch(`http://127.0.0.1:${port}/json/new?${encodeURIComponent(url)}`,{method:'PUT'})).json();
    try{
      await new Promise((resolve,reject)=>{
        const ws=new WebSocket(target.webSocketDebuggerUrl);let id=0;const pending=new Map();
        const send=(method,params={})=>new Promise((res,rej)=>{const n=++id;pending.set(n,{res,rej});ws.send(JSON.stringify({id:n,method,params}));});
        ws.onmessage=event=>{const m=JSON.parse(event.data);if(m.id&&pending.has(m.id)){const p=pending.get(m.id);pending.delete(m.id);m.error?p.rej(Error(m.error.message)):p.res(m.result);}};
        ws.onerror=()=>reject(Error('websocket failed'));
        ws.onopen=async()=>{try{
          await send('Page.enable');await send('Emulation.setScrollbarsHidden',{hidden:true});await send('Emulation.setDeviceMetricsOverride',{width,height,deviceScaleFactor:1,mobile:false});
          await send('Page.navigate',{url});await sleep(1200);
          const first=await send('Runtime.evaluate',{expression:source,awaitPromise:true,returnByValue:true,timeout:60000});
          const audit=first?.result?.value;if(!audit)throw Error('audit returned no value');
          const samples=Object.entries(audit.mustFix?.textCollision?.samples??{}).map(([key,value])=>({key,value}));
          const inspect=`(()=>{const clip=(el)=>{let L=0,T=0,R=innerWidth,B=innerHeight;for(let p=el.parentElement;p;p=p.parentElement){const s=getComputedStyle(p),r=p.getBoundingClientRect();if(/hidden|clip|scroll|auto/.test(s.overflowX)){L=Math.max(L,r.left);R=Math.min(R,r.right);}if(/hidden|clip|scroll|auto/.test(s.overflowY)){T=Math.max(T,r.top);B=Math.min(B,r.bottom);}}return{left:L,top:T,right:R,bottom:B};};const box=(x)=>{try{const el=document.querySelector(x.split(' x ')[0].match(/^([^ ]+)/)?.[1]);if(!el)return null;const r=el.getBoundingClientRect(),c=clip(el);return{rect:{left:r.left,top:r.top,right:r.right,bottom:r.bottom},clip:c,visible:r.bottom>c.top&&r.top<c.bottom&&r.right>c.left&&r.left<c.right,text:(el.innerText||'').slice(0,80)}}catch{return null}};return JSON.stringify({page:location.pathname,viewport:[innerWidth,innerHeight],scrollWidth:document.documentElement.scrollWidth,collisions:${JSON.stringify(samples)}.map(s=>({sample:s.value,first:box(s.value)}))})})()`;
          const probe=await send('Runtime.evaluate',{expression:inspect,returnByValue:true,timeout:60000});console.log(JSON.stringify({file,audit:{mustFix:Object.fromEntries(Object.entries(audit.mustFix??{}).map(([k,v])=>[k,v.count])),advisory:Object.keys(audit.advisory??{}).length},probe:JSON.parse(probe.result.value)}));
          ws.close();resolve();
        }catch(e){try{ws.close();}catch{}reject(e);}};
      });
    }finally{await fetch(`http://127.0.0.1:${port}/json/close/${target.id}`).catch(()=>{});}
  }
}finally{chrome.kill();await sleep(200);try{rmSync(profile,{recursive:true,force:true,maxRetries:3});}catch{}}
