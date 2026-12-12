// This process receives the endpoint address only. The primary QA process retains all credentials.
import net from 'node:net';
import os from 'node:os';

const endpoint=process.argv[2];
const peer=net.createConnection(endpoint);
const identity=os.userInfo();
const report=code=>{
  clearTimeout(deadline);
  peer.destroy();
  console.log(JSON.stringify({code,identity:identity.username,uid:identity.uid}));
};
const deadline=setTimeout(()=>report('DEADLINE'),2500);
peer.once('connect',()=>report('CONNECTED'));
peer.once('error',error=>report(error.code));
