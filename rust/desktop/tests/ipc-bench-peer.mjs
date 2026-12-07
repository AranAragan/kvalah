import codec from '../bridge.cjs';

// Synthetic Node comparator for the experimental stdio framing contract.
// Only the four immutable responses exercised by ipc-bench are implemented.
const { FrameDecoder,frame }=codec;
const state=Object.freeze({busy:false,compute_admission:'not_evaluated',daemon_alive:true,ipc_ready:true,
  last_probe:null,last_probe_error:null,python_ready:false});
const replies={hello:{protocol:1,scope:'desktop.read'},ping:{pong:true},state,shutdown:{closing:true}};
let last=0, closing=false;
const decoder=new FrameDecoder();
for await(const chunk of process.stdin){
  decoder.push(chunk,message=>{
    if(closing||message.version!==1||!Number.isSafeInteger(message.id)||message.id<=last)throw Error('invalid frame');
    const {op,scope}=message.command;
    if(!(op in replies)||(!last && !(op==='hello'&&scope==='desktop.read'))||(last&&op==='hello'))throw Error('invalid operation');
    last=message.id;
    process.stdout.write(frame({id:last,ok:true,result:replies[op],version:1}));
    if(op==='shutdown')closing=true;
  });
  if(closing)break;
}

