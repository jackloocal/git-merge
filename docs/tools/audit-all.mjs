#!/usr/bin/env node
// 批量设计审计：对 design/ui 下所有主稿运行官方 audit-page.js（经 CDP，真实 Chrome）
// 用法: node docs/tools/audit-all.mjs [width] [height]
import { spawnSync } from 'node:child_process';
import { readdirSync, existsSync } from 'node:fs';

const W = process.argv[2] || '1440';
const H = process.argv[3] || '900';
const SKILL = 'C:/Users/beyond/.zcode/cli/plugins/cache/zcode-plugins-official/design/0.8.0/skills/design/scripts/audit-page.js';
const CHROME = ['C:/Program Files/Google/Chrome/Application/chrome.exe',
  'C:/Program Files (x86)/Microsoft/Edge/Application/msedge.exe'].find(p => existsSync(p));

const requested = process.argv.slice(4);
const pages = readdirSync('design/ui').filter(f => /^(?:\d\d[a-z]?-.+|index)\.html$/i.test(f) &&
  (!requested.length || requested.some(id => f.startsWith(id + '-') || f === id))).sort();
if (!CHROME || !existsSync(SKILL) || !pages.length) throw new Error('未找到浏览器、审计脚本或指定页面');
const r = spawnSync(process.execPath, [
  'design/ui/_tools/audit-cdp.mjs', CHROME, SKILL, W, H, ...pages.map(p => `design/ui/${p}`),
], { encoding: 'utf8', timeout: 120000 });
const out = r.stdout || '';
process.stdout.write(out);
if (r.stderr) process.stderr.write(r.stderr);
const reported = new Map([...out.matchAll(/^=== (.*?) ===  mustFix: (\d+)  advisory: (\d+)$/gm)].map(m => [m[1], +m[2]]));
const errors = pages.filter(p => !reported.has(p)).length;
const bad = pages.filter(p => reported.get(p) > 0).length;
console.log(`viewport ${W}x${H} | pages ${pages.length} | must-fix>0: ${bad} | errors: ${errors}`);
process.exitCode = r.error || ![0,1].includes(r.status) || errors ? 2 : bad ? 1 : 0;
