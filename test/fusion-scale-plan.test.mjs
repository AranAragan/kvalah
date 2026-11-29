import assert from 'node:assert/strict';
import {test} from 'node:test';
import {estimateFusionScale} from '../compute/fusion/scale-plan.mjs';

test('Fusion scale estimate separates unique weights, trained rows, executed layers and traffic',()=>{
  const config={text_parameters:3_429_000_000,vision_parameters:420_090_048,backbone_dtype:'int4',replicas:2,
    expert_groups:[{width:3072,inner:512,layers:2,instances:3,active:1,passes:2,training_mode:'down'}],
    engram_groups:[{heads:4,buckets:19531,dimension:128,width:3072,trained_rows:123}],
    runtime:{context:256,batch:1,hidden_width:3072,kv_width:1024,logical_layers:26,boundaries:2}};
  const unknown=estimateFusionScale(config);
  assert.equal(unknown.classification,'ESTIMATED');
  assert.equal(unknown.bytes.weights,null,'quantized physical sizes require metadata assumptions');
  const plan=estimateFusionScale({...config,int4_metadata_bytes_per_group:4});
  assert.equal(plan.parameters.engram_rows,9_999_872);
  assert.equal(plan.parameters.engram_projections,3_145_729);
  assert.equal(plan.parameters.ffn,28_311_552);
  assert.equal(plan.parameters.dense_trainable,9_437_184+3_145_729);
  assert.equal(plan.per_token.ffn_executed,18_874_368);
  assert.equal(plan.bytes.sparse_optimizer,8*123*128);
  assert.equal(plan.bytes.replicated_weights,2*plan.bytes.weights);
  assert.equal(plan.buffers.forward_backward_boundary_bytes,6_291_456);
  assert.throws(()=>estimateFusionScale({...config,backbone_dtype:'toString'}),{code:'INVALID_SCHEMA'});
  assert.throws(()=>estimateFusionScale({...config,engram_groups:[{...config.engram_groups[0],trained_rows:-1}]}),{code:'INVALID_SCHEMA'});
});
