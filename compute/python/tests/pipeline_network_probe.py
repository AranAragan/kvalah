"""Compare a three-stage mutual-TLS CPU pipeline with the monolithic reference."""

from contextlib import ExitStack
import json
from pathlib import Path
import sys
from threading import Event, Thread

import torch

from kvalah_compute.fusion_pipeline import Stage, pipeline_step, stage_digest
from kvalah_compute.fusion_pipeline_network import NetworkStage, PipelineListener


def main(root):
    config = json.loads((root/'network.json').read_text(encoding='utf-8'))
    torch.manual_seed(31)
    torch.set_num_threads(1)
    layouts=[[(10,False)],[(11,True)],[(12,False)]]
    stages=[Stage(6,layout) for layout in layouts]
    snapshots=[{k:v.detach().clone() for k,v in stage.state_dict().items()} for stage in stages]
    x=[torch.randn(3,6),torch.randn(2,6)]
    y=[torch.randn_like(t) for t in x]
    reference=torch.nn.Sequential(*stages)
    loss=sum((reference(a)-b).square().sum() for a,b in zip(x,y,strict=True))/sum(t.numel() for t in y)
    loss.backward()
    learning_rate=.03
    cancelled=Event()

    def serve(listener):
        listener.listener.settimeout(.25)
        while not cancelled.is_set():
            try:
                listener.serve_once()
            except (EOFError,OSError,ValueError):
                pass

    with ExitStack() as cleanup:
        servers=[]
        clients=[]
        for index,(server,client) in enumerate(config):
            listener=PipelineListener({**server,"epoch":"test-1","checkpoint_sha256":stage_digest(snapshots[index])})
            cleanup.callback(listener.close)
            thread=Thread(target=serve,args=(listener,),daemon=True)
            thread.start()
            servers.append(thread)
            clients.append({**client,"port":listener.endpoint[1]})
        cleanup.callback(cancelled.set)
        target=root/'checkpoint.safetensors'
        target.write_bytes(b'old checkpoint')

        def factory(index,*args):
            return NetworkStage(clients[index],*args)

        def drop(remote_stages):
            remote_stages[1].close()

        def run(**options):
            return pipeline_step(6,layouts,x,y,snapshots,epoch="test-1",lr=learning_rate,
                                 destination=target,**options)

        try:
            run(stage_factory=lambda i,*args:NetworkStage({**clients[i],"server_sha256":"0"*64},*args))
        except OSError:
            assert target.read_bytes()==b'old checkpoint'
        else:
            raise AssertionError('TLS pin mismatch was accepted')
        try:
            run(stage_factory=factory,failure_hook=drop)
        except (EOFError,OSError):
            assert target.read_bytes()==b'old checkpoint'
        else:
            raise AssertionError('an incomplete remote step was committed')
        result=run(stage_factory=factory)
        assert abs(result["loss"]-float(loss.detach()))<1e-6
        maximum_error=0.
        for name,parameter in reference.named_parameters():
            i,key=name.split('.',1)
            expected=parameter.detach() if parameter.grad is None else parameter.detach()-learning_rate*parameter.grad
            torch.testing.assert_close(result["weights"][name],expected,rtol=0,atol=2e-7)
            if parameter.grad is not None:
                actual=result["gradients"][int(i)][key]
                torch.testing.assert_close(actual,parameter.grad,rtol=0,atol=2e-7)
                maximum_error=max(maximum_error,float((actual-parameter.grad).abs().max()))
        assert all(t["bytes_in"]>0 and t["bytes_out"]>0 and t["rpc_ms"]["backward"]>0 for t in result["transport"])
        print(json.dumps({"scope":"loopback CPU reference","stages":len(servers),"microbatches":len(x),
                          "max_abs_gradient_error":maximum_error,"transport":result["transport"],"recovered":True}))


if __name__=='__main__':
    main(Path(sys.argv[1]))
