import assert from 'node:assert/strict';
import {test} from 'node:test';
import {assertAuthoritativeExpiry} from './evaluation-terminal-recovery.mjs';

test('expiry proof rejects an early or administratively released retirement',()=>{
  const deadline=150000;
  const proof={deadline,lastRenew:{body:{expires:deadline}},coordinatorAt:150001,observedAt:150012,
    reason:'LEASE_EXPIRED',acceptedReleases:0};
  assert.doesNotThrow(()=>assertAuthoritativeExpiry(proof));
  assert.throws(()=>assertAuthoritativeExpiry({...proof,coordinatorAt:deadline-73419}),/before the renewable deadline/);
  assert.throws(()=>assertAuthoritativeExpiry({...proof,acceptedReleases:1}),/administrative release/);
  assert.throws(()=>assertAuthoritativeExpiry({...proof,reason:'RECOVERY_UNSEALED'}),/LEASE_EXPIRED/);
  assert.throws(()=>assertAuthoritativeExpiry({...proof,lastRenew:{body:{expires:deadline+1}}}),/final acknowledged renewal/);
});
