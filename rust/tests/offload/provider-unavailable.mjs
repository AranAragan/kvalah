import http from 'node:http';
const name=process.argv[2];
let calls=0;
const server=http.createServer((req,res)=>{
  req.resume();
  res.setHeader('Content-Type','application/json');
  switch(req.url){
    case '/api/tags':return res.end(JSON.stringify({models:[{name,digest:'1'.repeat(64)}]}));
    case '/api/show':return res.end(JSON.stringify({model_info:{'fixture.context_length':4096}}));
    case '/api/ps':return res.end('{"models":[]}');
    case '/api/chat':
      calls++;
      res.writeHead(503);
      return res.end('{"error":"lab unavailable"}');
    case '/count':return res.end(String(calls));
    default:res.writeHead(404);res.end();
  }
});
server.listen(0,'127.0.0.1',()=>console.log(server.address().port));
