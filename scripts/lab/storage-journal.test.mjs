import assert from 'node:assert/strict';
import { test } from 'node:test';
import fs from 'node:fs/promises';
import os from 'node:os';
import path from 'node:path';
import { persistEvidence, rollingJournal } from './storage-journal.mjs';
import { observe } from './native-storage-lan.mjs';

const deadline = () => performance.now() + 1000;

function limitedJournal(capacity) {
  let latest = 0;
  let epoch = 'first';
  let rows = [];
  return {
    append(count) {
      for (let i = 0; i < count; i++) rows.push({ seq: ++latest });
      rows = rows.slice(-capacity);
    },
    restart() {
      epoch = 'second';
      latest = 0;
      rows = [];
    },
    page(previousEpoch, after) {
      const oldest = rows[0]?.seq ?? 1;
      const gap = previousEpoch !== undefined && previousEpoch !== epoch || after < oldest - 1;
      return { epoch, oldest, latest, gap, decisions: gap ? [] : rows.filter(r => r.seq > after).slice(0, 2) };
    },
  };
}

test('incremental capture covers every entry after multiple ring rotations', async () => {
  const ring = limitedJournal(6);
  const live = rollingJournal('decisions', 'seq');
  for (let i = 0; i < 6; i++) {
    ring.append(3);
    const trace = await live.collect(ring.page, deadline());
    assert.equal(trace.complete, true);
  }
  const result = await live.collect(ring.page, deadline());
  assert.deepEqual(result.pages.flatMap(page => page.decisions).map(row => row.seq),
    Array.from({ length: 18 }, (_, offset) => offset + 1));

  const terminalOnly = await rollingJournal('decisions', 'seq').collect(ring.page, deadline());
  assert.equal(terminalOnly.complete, false);
  assert.equal(terminalOnly.pages[0].oldest, 13);
});

test('epoch change cannot join independent coordinator histories', async () => {
  const ring = limitedJournal(6);
  const live = rollingJournal('decisions', 'seq');
  ring.append(3);
  assert.equal((await live.collect(ring.page, deadline())).complete, true);
  ring.restart();
  ring.append(2);
  const trace = await live.collect(ring.page, deadline());
  assert.equal(trace.complete, false);
  assert.equal(trace.reason, 'journal_epoch_changed');
  assert.equal(trace.pages.flatMap(page => page.decisions).length, 3);
});

test('the last published checkpoint survives without a terminal observer', async () => {
  const directory = await fs.mkdtemp(path.join(os.tmpdir(), 'kvalah-storage-journal-'));
  try {
    const file = path.join(directory, 'checkpoint.json');
    const ring = limitedJournal(6);
    const reader = rollingJournal('decisions', 'seq');
    for (let count = 1; count <= 5; count++) {
      ring.append(2);
      const trace = await reader.collect(ring.page, deadline());
      await persistEvidence(file, {terminal:false, trace});
    }
    const interrupted = JSON.parse(await fs.readFile(file, 'utf8'));
    assert.equal(interrupted.terminal, false);
    assert.equal(interrupted.trace.complete, true);
    assert.equal(interrupted.trace.pages.at(-1).decisions.at(-1).seq, 10);
    assert.deepEqual(await fs.readdir(directory), ['checkpoint.json']);
  } finally {
    await fs.rm(directory, {recursive:true, force:true});
  }
});

test('a local command timeout cannot shorten the original assignment window', async () => {
  const job = { id:'fixture-job' };
  let attempts = 0;
  const pending = new Promise(()=>{});
  const server = {command(input) {
    switch (input.op) {
      case 'storage_status':
        if (attempts++ === 0) return Promise.resolve({state:'active'});
        return pending;
      case 'storage_observation_page':
        return Promise.resolve({epoch:'first',oldest:1,latest:0,events:[]});
      case 'storage_traffic':
        return Promise.resolve({decision_page:{epoch:'first',oldest:1,latest:0,decisions:[]}});
      default:
        assert.fail('unexpected observer command');
    }
  }};
  const checkpoints = [];
  const proof = await observe(server,'fixture-device',job,null, async value=>{
    checkpoints.push(value);
  },3500);
  assert.match(proof.error,/storage_status exceeded 4000 ms/);
  assert.ok(proof.wall_ms >= 5450);
  assert.equal(proof.assignment.state,'active');
  assert.equal(checkpoints.length,1);
  assert.equal(checkpoints[0].terminal,false);
});

test('an expired assignment retains its terminal state and yields an error', async () => {
  const job={id:'expired-job'};
  const page={epoch:'first',oldest:1,latest:0};
  const server={command:async ({op})=>({
    storage_status:{state:'expired'},
    storage_observation_page:{...page,events:[]},
    storage_traffic:{decision_page:{...page,decisions:[]}},
    device:{metrics:{traffic_remaining:0}},
  })[op]};
  const proof=await observe(server,'fixture-device',job,null,async()=>{},500);
  assert.equal(proof.assignment.state,'expired');
  assert.match(proof.error,/expired/);
});

test('optional checkpoints can return a Promise or complete synchronously', async () => {
  for (const asynchronous of [false,true]) {
    let reads=0;
    const page={epoch:'first',oldest:1,latest:0};
    const server={command:async ({op})=>({
      storage_status:()=>({state:reads++===0?'active':'completed',sha256:'fixture-sha'}),
      storage_observation_page:()=>({...page,events:[]}),
      storage_traffic:()=>({decision_page:{...page,decisions:[]}}),
      device:()=>({metrics:{traffic_remaining:0}}),
    })[op]()};
    const checkpoints=[];
    const save=value=>{checkpoints.push(value);};
    const checkpoint=asynchronous?async value=>save(value):save;
    const proof=await observe(server,'fixture-device',{id:'completed-job'},null,checkpoint,1000);
    assert.equal(checkpoints.length,1);
    assert.equal(checkpoints[0].terminal,false);
    assert.equal(proof.assignment.state,'completed');
    assert.equal(proof.assignment.sha256,'fixture-sha');
    assert.equal(proof.error,null);
    assert.deepEqual(proof.missing,{});
  }
});
