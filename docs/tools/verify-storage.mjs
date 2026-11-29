import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';

// Design fixtures only. No live paths, Git, or persistent database are opened.
export function runStorageChecks(db) {
  let count = 0;
  const exec = (s, ...args) => db.prepare(s).run(...args);
  const get = (s, ...args) => db.prepare(s).get(...args);
  const equal = (actual, expected, label) => { assert.equal(actual, expected, label); count++; };
  const throws = (fn, reason, label) => { assert.throws(fn, reason, label); count++; };
  const reject = (s, args, reason, label) => throws(() => exec(s,...args), reason, label);
  const fileId = 'a'.repeat(32);
  const otherFileId = 'b'.repeat(32);
  const path = 'D:\\test\\repo';
  const common = `${path}\\.git`;
  const insertRepo = (key, id, p = common) => exec(`INSERT INTO repo_identities
    (repo_key,volume_serial,file_id_hex,common_dir_display,common_dir_key,identity_strength,first_seen_at,last_verified_at)
    VALUES (?, 'vol', ?, ?, ?, 1, 1, 1)`, key,id,p,p);
  insertRepo('r1',fileId);
  insertRepo('r2',otherFileId);
  equal(get('SELECT count(*) AS n FROM repo_identities WHERE common_dir_key=?',common).n,2,'同路径的新旧身份可共存');
  exec('INSERT INTO projects(id,name,path_display,path_key,repo_key,identity_strength,add_mode,valid_status) VALUES (1,?,?,?,?,1,1,1)','fixture',path,path,'r1');
  reject('INSERT INTO projects(id,name,path_display,path_key,add_mode) VALUES (2,?,?,?,1)', ['duplicate',path,path], /UNIQUE/, '活跃路径唯一');
  for (const [id,p] of [[10,'D:\\'],[11,'D:\\test']]) {
    exec('INSERT INTO roots(id,path_display,path_key,name) VALUES (?,?,?,?)',id,p,p,`fixture ${id}`);
    exec("INSERT INTO root_projects(root_id,project_id,link_source) VALUES (?,1,'manual')",id);
  }
  const primary = () => get('SELECT primary_root_id FROM projects WHERE id=1').primary_root_id;
  equal(primary(),10,'首条关联自动选为主根');
  exec('UPDATE projects SET primary_root_id=11 WHERE id=1');
  equal(primary(),11,'重叠根原子重选');
  exec('DELETE FROM roots WHERE id=11');
  equal(primary(),10,'删主根后保留其他关联');
  equal(get('SELECT count(*) AS n FROM root_projects WHERE project_id=1').n,1,'仅解除所选根的关联');

  exec("UPDATE meta SET value='test-current' WHERE key='boot_id'");
  const identity = (boot, verdict, key = 'r1', file = fileId) => exec(`INSERT INTO identity_checks
    (project_id,identity_generation,boot_id,checked_at,observed_repo_key,observed_volume_serial,observed_file_id_hex,verdict)
    VALUES (1,1,?,2,?,'vol',?,?)`,boot,key,file,verdict);
  const writable = () => get('SELECT write_eligible FROM v_project_write_gate WHERE project_id=1')?.write_eligible ?? 0;
  exec("UPDATE meta SET value='test-previous' WHERE key='boot_id'");
  identity('test-previous','match');
  exec("INSERT INTO repo_reconciliation(repo_key,boot_id,state,checked_at) VALUES ('r1','test-previous','complete',1)");
  exec("UPDATE meta SET value='test-current' WHERE key='boot_id'");
  equal(writable(),0,'上次启动的 match 和对账不得放行');
  identity('test-current','match');
  equal(writable(),0,'未完成本次对账仍拒绝');
  exec("INSERT INTO repo_reconciliation(repo_key,boot_id,state,checked_at) VALUES ('r1','test-current','complete',1)");
  equal(writable(),1,'当次身份及对账同时有效');
  identity('test-current','mismatch','r2',otherFileId);
  equal(writable(),0,'较旧的本次 match 不能覆盖最新 mismatch');
  reject('DELETE FROM projects WHERE id=1',[],/archiv|delete/i,'项目身份和历史不得物理删除');
  exec('UPDATE projects SET archived_at=3 WHERE id=1');
  equal(writable(),0,'归档禁止写入');
  equal(get('SELECT count(*) AS n FROM identity_checks WHERE project_id=1').n,3,'显式移除仍保留身份账本');
  equal(db.prepare('PRAGMA foreign_key_check').all().length,0,'所有样本操作保持外键完整性');

  const boot = 'test-current', ref = 'refs/heads/main', remote = 'origin';
  const endpointHash = 'c'.repeat(64), otherEndpointHash = 'd'.repeat(64);
  const result = 'e'.repeat(40), old = 'f'.repeat(40);
  const sha256 = text => createHash('sha256').update(text).digest('hex');
  for (const [id,key,identityId] of [[20,'b1','1'.repeat(32)],[21,'b2','2'.repeat(32)],[22,'b3','3'.repeat(32)]]) {
    const path = `D:\\test\\${key}`;
    insertRepo(key,identityId,`${path}\\.git`);
    exec(`INSERT INTO projects (id,name,path_display,path_key,repo_key,identity_strength,add_mode,valid_status)
      VALUES (?,?,?,?,?,1,1,1)`,id,key,path,path,key);
    exec(`INSERT INTO identity_checks(project_id,identity_generation,boot_id,checked_at,observed_repo_key,observed_volume_serial,observed_file_id_hex,verdict)
      VALUES (?,1,?,2,?,'vol',?,'match')`,id,boot,key,identityId);
    exec("INSERT INTO repo_reconciliation(repo_key,boot_id,state,checked_at) VALUES (?,?,'complete',2)",key,boot);
  }

  const transition = 'UPDATE transactions SET phase=? WHERE id=?';
  const prepareBatch = (batch, mode, results) => {
    exec("INSERT INTO batches(id,state,mode,members_total,created_at,updated_at) VALUES (?,'Preparing',?,?,1,1)",batch,mode,results.length);
    return results.map((oid, index) => {
      const seq = index + 1, id = 19 + seq, key = `b${seq}`, tx = `${batch}-${seq}`;
      const push = mode === 'Push', resultRef = `refs/gfm/result/${tx}`;
      exec(`INSERT INTO transactions(id,project_id,repo_key,batch_id,phase,baseline_kind,source_ref,target_ref,
        remote_name,local_target_old,remote_expected_old,remote_endpoint_hash,result_oid,result_ref,created_at,updated_at)
        VALUES (?,?,?,?,'Created',?,'refs/heads/develop',?,?,?,?,?,?,?,1,1)`,
        tx,id,key,batch,push ? 'RemoteBaseline' : 'LocalBaseline',ref,push ? remote : null,
        push ? null : old,push ? old : null,push ? endpointHash : null,oid,resultRef);
      exec(transition,'Checking',tx);
      if (batch === 'push' && seq === 1) {
        reject(transition,['EffectReady',tx],/illegal phase transition/,'合并不可跳过 Fetch');
      }
      for (const phase of ['Fetching','Computing','ResultReady','EffectReady']) exec(transition,phase,tx);
      exec(`INSERT INTO batch_members(batch_id,seq,tx_id,project_id,project_name,repo_key,result_oid,member_state,prepared_at)
        VALUES (?,?,?,?,?,?,?,'Prepared',2)`,batch,seq,tx,id,key,key,oid);
      return { batch, tx, id, key, oid, resultRef, attempt: `${tx}-attempt`, kind: push ? 'push' : 'local_apply' };
    });
  };
  const freeze = members => exec(`UPDATE batches SET state='ReadyToCommit',barrier_tx=?,gate_created_at=2,
    gate_boot_id=?,members_ready=? WHERE id=?`,members[0].tx,boot,members.length,members[0].batch);
  const confirm = batch => exec("UPDATE batches SET state='Committing',commit_boot_id=?,commit_confirmed_at=3 WHERE id=?",boot,batch);
  const next = batch => db.prepare('SELECT tx_id FROM v_batch_next_effect WHERE batch_id=? ORDER BY tx_id').all(batch).map(row => row.tx_id).join(',');
  const effects = batch => get(`SELECT count(*) AS n FROM attempts a JOIN transactions t ON t.id=a.tx_id
    WHERE t.batch_id=? AND a.kind<>'prepare'`,batch).n;
  const effectAdmission = /attempts: effect needs fresh current intent and authorized mode\/order/;
  const commitIntent = (member, { kind = member.kind, at = 3 } = {}) => {
    const { tx, id, key, oid, resultRef, attempt } = member;
    const intent = JSON.stringify({ kind, target_ref: ref, expected_old: old, intended_new: oid,
      result_ref: resultRef, ...(kind === 'push' && { remote_name: remote, endpoint_hash: endpointHash }) });
    db.exec('SAVEPOINT fixture_intent');
    try {
      const { attempt_no } = get('UPDATE transactions SET attempt_no=attempt_no+1 WHERE id=? RETURNING attempt_no',tx);
      exec(`INSERT INTO attempts(id,tx_id,attempt_no,kind,project_id,project_name,repo_key,boot_id,
        intent_json,intent_sha256,requested_at,intent_committed_at) VALUES (?,?,?,?,?,?,?,?,?,?,?,?)`,
        attempt,tx,attempt_no,kind,id,key,key,boot,intent,sha256(intent),at,at);
      exec(transition,'IntentCommitted',tx);
    } catch (error) {
      db.exec('ROLLBACK TO fixture_intent');
      throw error;
    } finally {
      db.exec('RELEASE fixture_intent');
    }
  };
  const launch = "UPDATE attempts SET launch_state='launched',launched_at=4 WHERE id=?";
  const dispatch = ({ attempt, tx }) => {
    for (const code of ['git_env','repo_identity','strict_clean','worktree_occupancy','capability','endpoint_gate']) {
      exec("INSERT INTO preflight_results(attempt_id,check_code,outcome,checked_at) VALUES (?,?,'pass',3)",attempt,code);
    }
    exec(launch,attempt);
    exec(transition,'Recording',tx);
  };
  const observe = `INSERT INTO remote_observations(attempt_id,observed_at,remote_name,ref_name,endpoint_hash,observation,observed_oid)
    VALUES (?,?,?,?,?,?,?)`;
  const porcelain = (member, target, endpoint) => exec(`INSERT INTO remote_observations
    (attempt_id,observed_at,remote_name,ref_name,endpoint_hash,observation,source,raw_sha256,porcelain_result)
    VALUES (?,5,?,?,?,'NotChecked','push_porcelain',?,'accepted')`,member.attempt,remote,target,endpoint,
    sha256(` \t${member.resultRef}:${target}\t${old.slice(0,7)}..${member.oid.slice(0,7)}\n`));
  const outcome = `INSERT INTO attempt_outcomes(attempt_id,effect_evidence,remote_effect,local_outcome,
    cleanup_state,result_oid,recorded_at,is_final,detail_json) VALUES (?,?,?,'NotRequested',?,?,5,1,?)`;
  const ackArgs = member => [member.attempt,'porcelain_accepted','AckAccepted','Clean',member.oid,'{}'];
  const latestEffect = member => get('SELECT remote_effect FROM v_attempt_latest WHERE attempt_id=?',member.attempt).remote_effect;
  const settle = `UPDATE batch_members SET member_state=?,continue_allowed=?,no_write_evidence_json=?,settled_at=?
    WHERE batch_id=? AND tx_id=?`;
  const settlementEvidence = /batch_members: settlement requires final effect or qualified no-write evidence/;
  const cleanup = 'UPDATE transactions SET cleanup_state=? WHERE id=?';
  const qualified = { boot_id: boot, ref_name: ref, qualified: true };

  const push = prepareBatch('push','Push',[result,old,result]);
  const [acked, noOp, afterNoOp] = push;
  throws(() => commitIntent(acked),effectAdmission,'Preparing 禁止效果意图');
  freeze(push);
  equal(next('push'),'','ReadyToCommit 尚无派发成员');
  throws(() => commitIntent(acked),effectAdmission,'ReadyToCommit 确认前禁止效果意图');
  equal(effects('push'),0,'冻结与失败尝试不留下效果意图');
  confirm('push');
  equal(next('push'),acked.tx,'确认后只有首成员可派发');
  reject(transition,['IntentCommitted',acked.tx],/requires the current durable effect attempt/,'进入 IntentCommitted 需要持久化意图');
  throws(() => commitIntent(acked, { kind: 'local_apply' }),effectAdmission,'Push 批次禁止本地效果意图');
  commitIntent(acked);
  equal(get('SELECT id FROM v_current_effect_attempt WHERE tx_id=?',acked.tx)?.id,acked.attempt,'持久化意图绑定当前事务与 attempt_no');
  reject(launch,[acked.attempt],/passing preflight/,'未复核不得启动');
  dispatch(acked);
  throws(() => commitIntent(noOp),effectAdmission,'首成员未结算前禁止第二成员的效果意图');
  const ackSettlement = ['Acked',1,null,6,acked.batch,acked.tx];
  exec(observe,acked.attempt,5,remote,ref,endpointHash,'EqualDesired',result);
  reject(outcome,ackArgs(acked),/classification requires a durable effect intent/,'只读相等不是同次 ACK');
  porcelain(acked,'refs/heads/other',endpointHash);
  reject(outcome,ackArgs(acked),/classification requires a durable effect intent/,'其他 ref 的 porcelain 不是匹配 ACK');
  porcelain(acked,ref,otherEndpointHash);
  reject(outcome,ackArgs(acked),/classification requires a durable effect intent/,'其他端点的 porcelain 不是匹配 ACK');
  porcelain(acked,ref,endpointHash);
  exec(cleanup,'Clean',acked.tx);
  reject(settle,ackSettlement,settlementEvidence,'匹配回报尚未写入终局分类时不得结算');
  exec(outcome,...ackArgs(acked));
  equal(next('push'),acked.tx,'终局 ACK 不代替成员结算');
  exec(transition,'Cleaning',acked.tx);
  exec(transition,'Closed',acked.tx);
  exec(settle,...ackSettlement);
  equal(next('push'),noOp.tx,'匹配 ACK 结算后放行第二成员');
  exec(observe,acked.attempt,7,remote,ref,endpointHash,'Other',old);
  exec("UPDATE transactions SET remote_observation='Other' WHERE id=?",acked.tx);
  equal(latestEffect(acked),'AckAccepted','事后只读观测不改写历史 ACK');
  equal(get('SELECT remote_effect FROM transactions WHERE id=?',acked.tx).remote_effect,'AckAccepted','事务保留 ACK，同时可更新观测');

  exec(transition,'Cleaning',noOp.tx);
  exec(cleanup,'Retained',noOp.tx);
  const remoteNoOp = { ...qualified, endpoint_hash: endpointHash, observed_oid: old };
  const settleNoOp = `UPDATE batch_members SET member_state='RemoteNoOp',continue_allowed=1,no_write_evidence_json=?,
    detail_json='{"retained_reason":"local_pending"}',settled_at=8 WHERE batch_id=? AND tx_id=?`;
  reject(settleNoOp,[JSON.stringify({ ...remoteNoOp, observed_oid: result }),noOp.batch,noOp.tx],settlementEvidence,'远端 OID 不匹配时不能结算为无操作');
  reject(settle,['LocalPending',1,JSON.stringify({ ...qualified, reason: 'no_exclusivity' }),8,noOp.batch,noOp.tx],
    settlementEvidence,'Push 批次不能以 LocalPending 放行');
  exec(settleNoOp,JSON.stringify(remoteNoOp),noOp.batch,noOp.tx);
  const noOpState = get('SELECT remote_effect,remote_observation FROM transactions WHERE id=?',noOp.tx);
  equal(noOpState.remote_effect,'NotDispatched','RemoteNoOp 不产生 ACK');
  equal(noOpState.remote_observation,'EqualDesired','RemoteNoOp 保留等值观测');
  equal(effects('push'),1,'RemoteNoOp 不产生效果意图');
  equal(next('push'),afterNoOp.tx,'合格的 RemoteNoOp 放行下一成员');
  exec(transition,'Closed',noOp.tx);
  commitIntent(afterNoOp, { at: 9 });

  const local = prepareBatch('local','Local',[result,result]);
  const [pending, afterPending] = local;
  freeze(local);
  confirm('local');
  exec(transition,'Cleaning',pending.tx);
  exec(cleanup,'Retained',pending.tx);
  const localPending = { ...qualified, reason: 'no_exclusivity' };
  reject(settle,['LocalPending',1,JSON.stringify({ ...localPending, qualified: false }),6,pending.batch,pending.tx],
    settlementEvidence,'未通过资格复核的 LocalPending 不得放行');
  exec(settle,'LocalPending',1,JSON.stringify(localPending),6,pending.batch,pending.tx);
  equal(get('SELECT local_outcome FROM transactions WHERE id=?',pending.tx).local_outcome,'Pending','合格的 LocalPending 写入本地待应用状态');
  equal(effects('local'),0,'LocalPending 不产生效果意图');
  equal(next('local'),afterPending.tx,'合格的 LocalPending 放行下一成员');
  exec(transition,'Closed',pending.tx);
  commitIntent(afterPending, { at: 7 });

  const uncertain = prepareBatch('unknown','Push',[result,result]);
  const [unknown, blocked] = uncertain;
  freeze(uncertain);
  confirm('unknown');
  commitIntent(unknown);
  dispatch(unknown);
  reject(outcome,ackArgs(unknown),/classification requires a durable effect intent/,'其他 attempt 的 porcelain 不是同次 ACK');
  exec(outcome,unknown.attempt,'dispatch_uncertain','Unknown','Retained',result,'{"reason":"fixture timeout"}');
  exec(transition,'NeedsReview',unknown.tx);
  exec(cleanup,'Retained',unknown.tx);
  exec(observe,unknown.attempt,6,remote,ref,endpointHash,'EqualDesired',result);
  // Probe sequence while still Committing so Stopping cannot mask the order guard.
  reject(settle,['Unknown',1,null,6,unknown.batch,unknown.tx],settlementEvidence,'Unknown 不能授权继续');
  exec(settle,'Unknown',0,null,6,unknown.batch,unknown.tx);
  equal(next('unknown'),'','Unknown 后没有可派发成员');
  throws(() => commitIntent(blocked),effectAdmission,'Unknown 后禁止后续成员的效果意图');
  reject(transition,['IntentCommitted',blocked.tx],/requires the current durable effect attempt/,'被阻断的成员不能进入 IntentCommitted');
  equal(effects('unknown'),1,'Unknown 后未留下第二份意图');
  equal(latestEffect(unknown),'Unknown','只读相等不升级 Unknown');
  exec("UPDATE batches SET state='Stopping' WHERE id=?",unknown.batch);
  exec(transition,'Stopping',blocked.tx);
  exec(settle,'Cancelled',0,null,7,blocked.batch,blocked.tx);
  exec("UPDATE batches SET state='NeedsReview' WHERE id=?",unknown.batch);
  equal(db.prepare('PRAGMA foreign_key_check').all().length,0,'批次样本保持外键完整性');
  return count;
}
