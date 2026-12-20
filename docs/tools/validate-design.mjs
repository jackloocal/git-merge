#!/usr/bin/env node
// Read-only delivery checks. Run with Node 22+ from the workspace root.
import { createHash } from 'node:crypto';
import { existsSync, readFileSync, readdirSync } from 'node:fs';
import { DatabaseSync } from 'node:sqlite';

const read = path => readFileSync(path, 'utf8');
const sha256 = bytes => createHash('sha256').update(bytes).digest('hex');
const problems = [], notes = [];
const check = (ok, area, message) => { if (!ok) problems.push({ area, message }); };
const note = (area, message) => notes.push({ area, message });
const docs = readdirSync('docs').filter(f => /^\d\d-.+\.md$/.test(f));
const ui = readdirSync('design/ui').filter(f => /^\d\d[a-z]?-.+\.html$/i.test(f));
const legacyUi = ui.filter(f => Number.parseInt(f.slice(0,2), 10) < 20);
const doc = n => read(`docs/${docs.find(f => f.startsWith(n + '-'))}`);
const idPattern = /\bTC-[A-Z]{1,2}-\d{2}\b/g;
const ids = text => [...text.matchAll(idPattern)].map(m => m[0]);
const sqlBlocks = text => [...text.matchAll(/^```sql\r?\n([\s\S]*?)^```/gm)].map(m => m[1]);
const setDiff = (a, b) => [...a].filter(x => !b.has(x));
const requireSame = (a, b, area, name) => {
  const missing = setDiff(a,b), extra = setDiff(b,a);
  check(!missing.length && !extra.length, area, `${name}：缺 ${missing.join(', ')}；多 ${extra.join(', ')}`);
};

for (let n=0;n<=14;n++) {
  const prefix = String(n).padStart(2,'0') + '-';
  check(docs.filter(f => f.startsWith(prefix)).length === 1, 'docs', `分册 ${prefix} 缺失或重复`);
}
for (const file of docs) for (const [,ref] of read(`docs/${file}`).matchAll(/`(\d\d[a-z]?-[^`/]+\.(?:md|html))`/gi)) {
  check(existsSync(`${ref.endsWith('.md') ? 'docs' : 'design/ui'}/${ref}`), 'links', `${file} 引用了不存在的 ${ref}`);
}

const tests = doc('10');
const definitions = [...tests.matchAll(/^\|\s*(TC-[A-Z]{1,2}-\d{2})\s*\|/gm)].map(m => m[1]);
const defined = new Set(definitions);
check(defined.size >= 106 && defined.size === definitions.length, 'tests', `用例定义不足或 ID 重复：${defined.size}/${definitions.length}`);
for (const n of ['10','12','13']) for (const id of new Set(ids(doc(n)))) {
  check(defined.has(id), 'tests', `分册 ${n} 引用了未定义的 ${id}`);
}
for (const n of ['12','13']) {
  const refs = new Set(ids(doc(n)));
  check(setDiff(defined, refs).length === 0, 'tests', `分册 ${n} 未引用：${setDiff(defined, refs).join(', ')}`);
}
note('tests', `${defined.size} 条唯一用例定义；核对《10》《12》《13》字面 ID，不证明用例已执行`);

const mermaid = doc('11');
const blocks = [...mermaid.matchAll(/^```mermaid\r?\n([\s\S]*?)^```/gm)].map(m => m[1]);
check(blocks.length === 18, 'mermaid', `图块数量应为 18，实为 ${blocks.length}`);
for (const [i, b] of blocks.entries()) check(/^\s*(flowchart|stateDiagram-v2|sequenceDiagram|graph)\b/.test(b), 'mermaid', `图块 ${i+1} 无类型声明`);
const stateTable = new Set();
for (const [,old, next] of doc('02').matchAll(/^\|\s*([A-Z][a-zA-Z]+)\s*\|\s*([A-Za-z]+(?:, [A-Za-z]+)*)\s*\|/gm)) {
  if (['Created','Checking','Fetching','Computing','ResultReady','EffectReady','IntentCommitted','Recording','Stopping','Cleaning','NeedsReview','Closed'].includes(old)) {
    for (const to of next.split(', ')) stateTable.add(`${old}:${to}`);
  }
}
const stateGraph = blocks.find(b => /^\s*stateDiagram-v2\b/.test(b) && /Created\s*-->\s*Checking/.test(b)) ?? '';
const graphEdges = new Set([...stateGraph.matchAll(/^\s*([A-Z][a-zA-Z]+)\s*-->\s*([A-Z][a-zA-Z]+)\b/gm)].map(m => `${m[1]}:${m[2]}`));
check(stateTable.size > 20, 'phase', '未找到《02》权威事务迁移表');
requireSame(stateTable,graphEdges,'phase','《02》与《11》事务迁移边');
note('mermaid', `${blocks.length} 图块、${graphEdges.size} 条事务边；此脚本不渲染 Mermaid`);

const db = new DatabaseSync(':memory:');
try {
  db.exec('PRAGMA foreign_keys=ON; PRAGMA trusted_schema=OFF;');
  const ddl = sqlBlocks(doc('04')).find(b => /CREATE TABLE meta\s*\(/.test(b));
  if (!ddl) throw Error('未找到权威 DDL');
  db.exec(ddl);
  const columns = table => new Set(db.prepare(`PRAGMA table_info(${table})`).all().map(r => r.name));
  const expected = {
    roots: ['path_key'], projects: ['path_key','repo_key','archived_at','primary_root_id'],
    root_projects: ['root_id','project_id'], identity_checks: ['boot_id','verdict'],
    repo_reconciliation: ['repo_key','boot_id','state'],
    batches: ['state','mode','gate_boot_id','commit_boot_id'], attempts: ['attempt_no','boot_id','launch_state'],
    remote_observations: ['attempt_id','observation'],
  };
  for (const [table, names] of Object.entries(expected)) for (const name of names) check(columns(table).has(name), 'sqlite', `${table}.${name} 缺失`);
  check(db.prepare('PRAGMA foreign_keys').get().foreign_keys === 1, 'sqlite', '外键未启用');
  check(db.prepare('PRAGMA foreign_key_check').all().length === 0, 'sqlite', '初始化后外键检查失败');
  const trigger = db.prepare("SELECT sql FROM sqlite_master WHERE type='trigger' AND name='trg_transactions_phase_legal'").get()?.sql ?? '';
  const ddlEdges = new Set();
  const clauses = [...trigger.matchAll(/OLD\.phase\s*=\s*'([A-Za-z]+)'([\s\S]*?)(?=OLD\.phase\s*=|\bBEGIN\b)/g)];
  for (const [,old,clause] of clauses) {
    for (const [,next] of clause.matchAll(/NEW\.phase\s+IN\s*\(([^)]+)\)/g)) {
      for (const to of next.matchAll(/'([A-Za-z]+)'/g)) ddlEdges.add(`${old}:${to[1]}`);
    }
    for (const [,to] of clause.matchAll(/NEW\.phase\s*=\s*'([A-Za-z]+)'/g)) ddlEdges.add(`${old}:${to}`);
  }
  requireSame(stateTable,ddlEdges,'phase','《02》与 SQLite 事务迁移边');
  const { runStorageChecks } = await import('./verify-storage.mjs');
  const assertionCount = runStorageChecks(db);
  const count = db.prepare("SELECT COUNT(*) AS n FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%'").get().n;
  note('sqlite', `SQLite ${db.prepare('SELECT sqlite_version() AS v').get().v}；${count} 张表，${assertionCount} 项内存行为断言`);
} catch (e) { check(false,'sqlite',e.stack || e.message); }
finally { db.close(); }

const gallery = read('design/ui/index.html');
check(legacyUi.filter(f => /^\d\d-/.test(f)).length === 19 && legacyUi.length === 31, 'ui', `历史原型应有 19 个基线、12 个变体，实际总计 ${legacyUi.length}`);
for (const f of [...ui,'index.html']) {
  const html = read(`design/ui/${f}`);
  check(html.includes('data-zcode-design'), 'ui', `${f} 缺设计标记`);
  check(!/<(?:script|link|img|iframe)[^>]+(?:src|href)\s*=\s*["'](?:https?:)?\/\//i.test(html), 'ui', `${f} 引用外部资源`);
  if (f !== 'index.html') check(gallery.includes(f) || gallery.includes(encodeURI(f)), 'ui', `画廊未链接 ${f}`);
  for (const pattern of [/\bRecoveryRequired\b/, /fetch\s+--prune/, /git\s+branch\s+-[dD]\b/, /--no-verify=false/]) {
    check(!pattern.test(html), 'ui', `${f} 保留旧状态或旧执行路径 ${pattern}`);
  }
}
try {
  const dir = 'design/ui/exports';
  const manifest = JSON.parse(read(`${dir}/manifest.json`));
  check(manifest.width === 1440 && manifest.height === 900 && manifest.dpr === 1, 'png', '清单规格不符');
  const htmls = new Set(manifest.files.map(f => f.html)), pngs = new Set(manifest.files.map(f => f.png));
  check(htmls.size === manifest.files.length && pngs.size === manifest.files.length, 'png', '清单存在重复映射');
  requireSame(new Set(legacyUi),htmls,'png','历史 HTML 清单');
  requireSame(new Set(readdirSync(dir).filter(f => f.endsWith('.png'))),pngs,'png','PNG 清单');
  for (const f of manifest.files) {
    if (!legacyUi.includes(f.html) || !/^[\w-]+\.png$/.test(f.png)) throw Error('无效映射');
    const bytes = readFileSync(`${dir}/${f.png}`);
    check(bytes.length >= 24 && bytes.subarray(0,8).toString('hex') === '89504e470d0a1a0a' && bytes.readUInt32BE(16) === 1440 && bytes.readUInt32BE(20) === 900, 'png', `${f.png} 签名或尺寸不符`);
    check(f.htmlSha256 === sha256(readFileSync(`design/ui/${f.html}`)) && f.pngSha256 === sha256(bytes), 'png', `${f.html} → ${f.png} 摘要不匹配；必须重导`);
  }
  note('png', `${manifest.files.length} 张 1440×900 PNG 与 HTML 摘要双向核对`);
} catch (e) { check(false,'png',e.message); }

if (process.argv.includes('--json')) console.log(JSON.stringify({ mustFix: problems.length, problems, notes },null,2));
else {
  for (const p of problems) console.error(`MUST [${p.area}] ${p.message}`);
  for (const p of notes) console.log(`note [${p.area}] ${p.message}`);
  console.log(`结果: must-fix=${problems.length} notes=${notes.length}`);
}
process.exitCode = problems.length ? 1 : 0;
