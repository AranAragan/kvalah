import {fail} from '../protocol/errors.mjs';

// FNV-1a with a 32-bit seed, little-endian uint32 token IDs and explicit overflow.
export function engramBucket(tokens,{order,buckets,seed}){
  if(![2,3].includes(order)||!Number.isSafeInteger(buckets)||buckets<2||buckets>2**30||
    !Number.isInteger(seed)||seed<0||seed>0xffffffff||!Array.isArray(tokens)||tokens.length!==order||
    !tokens.every(token=>Number.isInteger(token)&&token>=0&&token<=0xffffffff))
    fail('INVALID_SCHEMA','invalid Engram hash input');
  let hash=0x811c9dc5^seed;
  for(const token of tokens)for(let shift=0;shift<32;shift+=8)hash=Math.imul(hash^((token>>>shift)&0xff),0x01000193);
  return (hash>>>0)%buckets;
}
