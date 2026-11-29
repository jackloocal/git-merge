#!/usr/bin/env node
// 高保真设计稿 → PNG（1440×900, DPR 1），供交付与人工目视复核
// 用法:
//   node docs/tools/export-png.mjs                 # 导出全部主稿到 design/ui/exports/
//   node docs/tools/export-png.mjs --only 08,09     # 只导出指定页
//   node docs/tools/export-png.mjs --outdir X       # 自定义输出目录
// 说明: 使用本机 Chrome/Edge 无头模式（不安装依赖、不访问网络）。文件 URL 以 file:// 加载，
//       页面为自包含 HTML（内联样式/脚本），因此无需本地服务器。
import { spawnSync } from 'node:child_process';
import { existsSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, renameSync, rmSync, writeFileSync } from 'node:fs';
import { createHash } from 'node:crypto';
import { tmpdir } from 'node:os';
import { pathToFileURL } from 'node:url';
import { join, resolve } from 'node:path';

const ROOT = resolve(process.cwd());
const UI = join(ROOT, 'design', 'ui');
const args = process.argv.slice(2);
const only = args.includes('--only') ? (args[args.indexOf('--only') + 1] || '').split(',').filter(Boolean) : null;
const outdir = args.includes('--outdir') ? resolve(args[args.indexOf('--outdir') + 1]) : join(UI, 'exports');

const CANDIDATES = [
  'C:/Program Files/Google/Chrome/Application/chrome.exe',
  'C:/Program Files (x86)/Google/Chrome/Application/chrome.exe',
  'C:/Program Files (x86)/Microsoft/Edge/Application/msedge.exe',
  'C:/Program Files/Microsoft/Edge/Application/msedge.exe',
];
const chrome = CANDIDATES.find(p => existsSync(p));
if (!chrome) {
  console.error('未找到 Chrome/Edge，无法导出 PNG。请安装浏览器或改用其他截图方式。');
  process.exit(2);
}
if (!existsSync(outdir)) mkdirSync(outdir, { recursive: true });

// 页面 → 输出文件名（保持既有命名，便于文档引用）
const NAME_MAP = {
  '01': '01-onboarding', '02': '02-main', '03': '03-projects', '04': '04-project-detail',
  '05': '05-branches', '06': '06-single-merge', '07': '07-quick-merge', '08': '08-batch-merge',
  '09': '09-batch-delete', '10': '10-history-progress', '11': '11-settings',
  '12': '12-state-recovery', '13': '13-state-path-invalid', '14': '14-state-relocate',
  '15': '15-state-db-init', '16': '16-state-db-error', '17': '17-state-git-missing',
  '18': '18-state-merge-conflict', '19': '19-state-partial-batch',
};
// 状态变体 → 文件名（与 README 建议一致）
const VARIANT_MAP = {
  '03a': '03a-projects-empty', '05a': '05a-branches-empty',
  '06a': '06a-single-merge-offline', '06b': '06b-single-merge-unknown',
  '06L': '06L-single-merge-light', '07a': '07a-quick-merge-gate-unavailable',
  '08a': '08a-batch-merge-partial-push', '09a': '09a-batch-delete-unknown',
  '10a': '10a-history-empty', '11a': '11a-settings-scan-worktree',
  '12a': '12a-state-recovery-readonly', '17a': '17a-state-git-unavailable-recovery',
};

const files = readdirSync(UI).filter(f => /^\d\d[0-9a-zA-Z]*-.+\.html$/.test(f)).sort();
const jobs = [];
for (const f of files) {
  const m = f.match(/^(\d\d[a-zA-Z]?)-/);
  if (!m) continue;
  const no = m[1];
  if (only && !only.includes(no.slice(0, 2))) continue;
  const base = VARIANT_MAP[no] || NAME_MAP[no.slice(0, 2)];
  if (!base) continue;
  jobs.push({ html: f, png: `${base}.png` });
}

if (!jobs.length) { console.error('没有匹配的页面'); process.exit(2); }

const digest = b => createHash('sha256').update(b).digest('hex');
const staged = mkdtempSync(join(outdir, '.png-staging-'));
const profile = mkdtempSync(join(tmpdir(), 'gfm-png-'));
const filesOut = [];
try {
  const launchArgs = ['--headless=new', '--disable-gpu', '--hide-scrollbars', '--disable-extensions', '--no-first-run',
    `--user-data-dir=${profile}`, '--force-device-scale-factor=1', '--window-size=1440,900',
    '--default-background-color=00000000', '--virtual-time-budget=3000'];
  for (const job of jobs) {
    const htmlPath = join(UI, job.html);
    const htmlSha256 = digest(readFileSync(htmlPath));
    const path = join(staged, job.png);
    const targetUrl = pathToFileURL(htmlPath).href;
    const r = spawnSync(chrome, [...launchArgs, `--screenshot=${path}`, targetUrl], { encoding: 'utf8', timeout: 60000 });
    if (r.status !== 0 || !existsSync(path)) {
      console.warn(`重试单页导出: ${job.html}`);
      const retryProfile = mkdtempSync(join(tmpdir(), 'gfm-png-retry-'));
      try {
        const retry = spawnSync(chrome, [...launchArgs.filter(x => !x.startsWith('--user-data-dir=')),
          `--user-data-dir=${retryProfile}`, `--screenshot=${path}`, targetUrl], { encoding: 'utf8', timeout: 60000 });
        if (retry.status !== 0 || !existsSync(path)) {
          console.error(`FAIL ${job.html}: ${retry.error?.message || retry.stderr?.trim().slice(-300) || `exit ${retry.status}`}`);
          continue;
        }
      } finally { rmSync(retryProfile, { recursive: true, force: true, maxRetries: 3 }); }
    }
    if (r.error || r.status !== 0 || !existsSync(path)) {
      console.error(`FAIL ${job.html}: ${r.error?.message || r.stderr?.trim().slice(-300) || `exit ${r.status}`}`);
      continue;
    }
    const b = readFileSync(path);
    if (b.length < 24 || b.subarray(0, 8).toString('hex') !== '89504e470d0a1a0a' ||
        b.readUInt32BE(16) !== 1440 || b.readUInt32BE(20) !== 900 || digest(readFileSync(htmlPath)) !== htmlSha256) {
      console.error(`FAIL ${job.html}: PNG 无效、尺寸不符或渲染期间源文件改动`);
      continue;
    }
    filesOut.push({ ...job, htmlSha256, pngSha256: digest(b) });
    console.log(`OK   ${job.html} → ${job.png} (1440x900)`);
  }
  if (filesOut.length !== jobs.length) process.exitCode = 1;
  else {
    for (const job of filesOut) renameSync(join(staged, job.png), join(outdir, job.png));
    // Full exports establish the complete mapping; a partial export never implies corpus freshness.
    if (!only) {
      const manifest = join(staged, 'manifest.json');
      writeFileSync(manifest, JSON.stringify({ width: 1440, height: 900, dpr: 1, files: filesOut }, null, 2) + '\n');
      renameSync(manifest, join(outdir, 'manifest.json'));
    } else console.log('部分导出不更新全量清单，请在交付前执行全量重导。');
  }
} finally {
  rmSync(staged, { recursive: true, force: true, maxRetries: 3 });
  try { rmSync(profile, { recursive: true, force: true, maxRetries: 3 }); } catch (e) { console.warn(e.message); }
}
console.log(`\n生成 ${filesOut.length}/${jobs.length} → ${outdir}${process.exitCode ? '（未发布）' : ''}`);
