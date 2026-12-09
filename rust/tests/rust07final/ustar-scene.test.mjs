import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import vm from 'node:vm';

const source = readFileSync(new URL('../../ui/src/ustar-scene.js', import.meta.url), 'utf8');

function runScene() {
  let time = 0;
  let seq = 0;
  let observer;
  let paint = [];
  const frames = new Map();
  const timers = new Map();
  const events = [];
  const listeners = new Map();
  const document = { visibilityState:'visible', addEventListener:(name,fn)=>listeners.set(name,fn),
    removeEventListener:name=>listeners.delete(name) };
  const media = {matches:false, addEventListener:(name,fn)=>listeners.set('media-'+name,fn),
    removeEventListener:name=>listeners.delete('media-'+name)};
  const context = new Proxy({}, {get(object,key){
    if (key in object) return object[key];
    if (key==='setTransform') return ()=>{paint=[];};
    if (key==='fillRect') return (...args)=>paint.push([...args,object.fillStyle]);
    return ()=>{};
  }});
  const mount = vm.runInNewContext(source+'\nmountUstar', {
    Image:class {decode(){return Promise.resolve();}},
    document, matchMedia:()=>media,
    IntersectionObserver:class { constructor(callback){observer=callback;} observe(){}
      disconnect(){observer=undefined;} },
    requestAnimationFrame:fn=>{frames.set(++seq,fn);return seq;},
    cancelAnimationFrame:id=>frames.delete(id),
    setTimeout:(fn,delay)=>{timers.set(++seq,{fn,at:time+delay});return seq;},
    clearTimeout:id=>timers.delete(id),
  });
  const scene = mount({getContext:()=>context,getClientRects:()=>[{}]}, Array(12).fill('sprite'),
    event=>events.push(event));
  const show = visible=>observer?.([{isIntersecting:visible}]);
  show(true);
  function advance(ms){
    const until=time+ms;
    for(;time<until;){
      time+=16;
      for(const [id,job] of timers) if(job.at<=time){timers.delete(id);job.fn();}
      const pending=[...frames];
      for(const [id,update] of pending) if(frames.delete(id))update(time);
      assert.ok(frames.size<=1,'exactly one drawing frame owner');
      assert.ok(timers.size<=1,'exactly one dormant timer owner');
    }
  }
  const view = overrides=>({id:'A',target:1,status:'working',night:false,paused:false,on_ac:true,...overrides});
  const hasTop = ()=>paint.some(([x,y,w,h,color])=>x===32&&y===87&&w===18&&h===9&&color==='#934a3c');
  return {scene,view,show,hasTop,advance,frames,timers,events,listeners,media};
}

test('top brick is picked exactly once and restored by cancellation during transport', async()=>{
  const lab=runScene();
  await new Promise(setImmediate);
  lab.scene.update(lab.view());
  assert.ok(lab.hasTop());
  lab.advance(1400);
  assert.equal(lab.hasTop(),false);
  lab.scene.update(lab.view({status:'cancelled',target:0}));
  assert.ok(lab.hasTop());
  assert.equal(lab.events.filter(event=>event.kind==='position'&&event.completed).length,0);
  lab.show(false);
  assert.equal(lab.frames.size+lab.timers.size,0);
  lab.scene.dispose();
  assert.equal(lab.listeners.size,0);
});

test('reduced motion and hidden views quiesce rendering and success projects one finished house',async()=>{
  const lab=runScene();
  await new Promise(setImmediate);
  lab.scene.update(lab.view({target:0}));
  lab.media.matches=true;
  lab.listeners.get('media-change')();
  assert.equal(lab.frames.size+lab.timers.size,0);
  lab.scene.update(lab.view({target:29,status:'succeeded'}));
  assert.equal(lab.events.filter(event=>event.kind==='position'&&event.completed&&event.blocks===29).length,1);
  lab.scene.update(lab.view({target:29,status:'succeeded',night:true}));
  assert.equal(lab.events.filter(event=>event.kind==='position'&&event.completed).length,1);
  lab.scene.dispose();
});
