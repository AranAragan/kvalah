import fs from 'node:fs';
import path from 'node:path';
import {createTunnelClient} from '../../tunnel.mjs';
import {isPrivateAddress} from '../../lan.mjs';

export async function openPaired({names,data,build='b12651'}){
  const configured=JSON.parse(fs.readFileSync(path.join(data,'devices.json'),'utf8')).nodes;
  const tunnels=[];
  try{
    for(const name of names){
      const peers=configured.filter(n=>n.kind==='kvalah'&&n.name===name);
      if(peers.length!==1)throw Error('Exactly one paired Kvalah node is required for '+name);
      const peer=peers[0],url=new URL(peer.url);
      if(url.protocol!=='http:'||!isPrivateAddress(url.hostname)||!url.port||url.username||url.password||!peer.token)
        throw Error('The paired node has an invalid LAN URL or credential: '+name);
      const ping=await fetch(new URL('/peer/info',url),{headers:{'x-kvalah-token':peer.token},
        redirect:'error',signal:AbortSignal.timeout(3000)});
      if(!ping.ok)throw Error('Peer info unavailable for '+name+' (HTTP '+ping.status+')');
      const {rpc}=await ping.json();
      if(!rpc?.running||rpc.build!==build)throw Error('RPC must already be running the selected build on '+name);
      const tunnel=createTunnelClient({host:url.hostname,port:Number(url.port),token:peer.token});
      const port=await tunnel.listen();
      tunnels.push({tunnel,name,endpoint:'127.0.0.1:'+port,devices:rpc.devices,build:rpc.build});
    }
    return tunnels;
  }catch(e){for(const {tunnel} of tunnels)tunnel.close();throw e;}
}
