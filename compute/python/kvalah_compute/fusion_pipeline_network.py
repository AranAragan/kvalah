"""Pinned mutual-TLS transport for the bounded CPU reference pipeline."""

from contextlib import suppress
from hashlib import sha256
from hmac import compare_digest
import ipaddress
import json
from pathlib import Path
import re
import socket
import ssl
import sys
import time

from .fusion_pipeline import receive, send, serve_stage


PRIVATE = tuple(ipaddress.ip_network(s) for s in ("127.0.0.0/8", "10.0.0.0/8", "172.16.0.0/12", "192.168.0.0/16"))


def address(host, port):
    ip = ipaddress.IPv4Address(host)
    if not any(ip in network for network in PRIVATE) or type(port)!=int or not 0<=port<=65535:
        raise ValueError("pipeline requires an explicit private IPv4 endpoint")
    return str(ip), port


def check_pin(cert, expected):
    if not isinstance(expected,str) or not re.fullmatch("[a-f0-9]{64}",expected):
        raise ValueError("pipeline requires a SHA-256 certificate pin")
    if not cert or not compare_digest(sha256(cert).hexdigest(),expected):
        raise ssl.SSLError("pipeline peer certificate pin did not match")


class NetworkStage:
    def __init__(self, spec, width, blocks, tensors, epoch, device):
        if device!="cpu":
            raise ValueError("the network reference stage supports CPU only")
        endpoint=address(spec["host"],spec["port"])
        self.epoch=epoch
        self.telemetry={"bytes_in":0,"bytes_out":0,"rpc_ms":{}}
        self.sock=self.input=self.output=None
        context=ssl.create_default_context(ssl.Purpose.SERVER_AUTH,cafile=spec["ca"])
        context.minimum_version=ssl.TLSVersion.TLSv1_2
        context.load_cert_chain(spec["certificate"],spec["key"])
        raw=socket.create_connection(endpoint,timeout=15)
        try:
            self.sock=context.wrap_socket(raw,server_hostname=endpoint[0])
            check_pin(self.sock.getpeercert(binary_form=True),spec["server_sha256"])
            self.input=self.sock.makefile("rb")
            self.output=self.sock.makefile("wb")
            if not self.rpc("init",tensors,width=width,blocks=blocks,device=device)[0]["ready"]:
                raise RuntimeError("pipeline network stage did not become ready")
        except BaseException:
            raw.close()
            self.close()
            raise

    def rpc(self, name, tensors=None, **fields):
        if self.sock is None:
            raise ConnectionError("pipeline stage disconnected")
        start=time.perf_counter()
        self.telemetry["bytes_out"]+=send(self.output,{"op":name,"epoch":self.epoch,**fields},tensors)
        def account(size):
            self.telemetry["bytes_in"]+=size
        header,result=receive(self.input,on_bytes=account)
        if header["epoch"]!=self.epoch:
            raise ValueError("unexpected pipeline stage version")
        rpc=self.telemetry["rpc_ms"]
        rpc[name]=rpc.get(name,0.)+(time.perf_counter()-start)*1000
        return header,result

    def close(self):
        if self.sock is not None:
            with suppress(OSError):
                self.sock.shutdown(socket.SHUT_RDWR)
        for stream in (self.input,self.output,self.sock):
            if stream is not None:
                with suppress(OSError):
                    stream.close()
        self.sock=self.input=self.output=None


class PipelineListener:
    def __init__(self, spec):
        if spec.get("cpu_consent") is not True:
            raise ValueError("a storage or volunteer registration cannot authorize a pipeline stage")
        if not isinstance(spec.get("epoch"),str) or not re.fullmatch(r"[a-zA-Z0-9_.:-]{1,100}",spec["epoch"]):
            raise ValueError("pipeline stage requires an explicitly pinned epoch")
        self.epoch=spec["epoch"]
        self.checkpoint=spec.get("checkpoint_sha256")
        if not isinstance(self.checkpoint,str) or not re.fullmatch(r"[a-f0-9]{64}",self.checkpoint):
            raise ValueError("pipeline stage requires an explicitly pinned checkpoint")
        self.client_pin=spec["client_sha256"]
        self.context=ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        self.context.minimum_version=ssl.TLSVersion.TLSv1_2
        self.context.verify_mode=ssl.CERT_REQUIRED
        self.context.load_cert_chain(spec["certificate"],spec["key"])
        self.context.load_verify_locations(cafile=spec["ca"])
        self.listener=socket.create_server(address(spec["host"],spec["port"]),backlog=1)
        self.endpoint=self.listener.getsockname()[:2]

    def serve_once(self):
        raw,_=self.listener.accept()
        with raw:
            raw.settimeout(15)
            with self.context.wrap_socket(raw,server_side=True) as connection:
                check_pin(connection.getpeercert(binary_form=True),self.client_pin)
                with connection.makefile("rb") as source, connection.makefile("wb") as destination:
                    serve_stage(source,destination,expected_epoch=self.epoch,local_device="cpu",max_activation_tokens=256,
                                expected_checkpoint=self.checkpoint)

    def close(self):
        self.listener.close()


def main():
    if len(sys.argv)!=2:
        raise SystemExit("python -m kvalah_compute.fusion_pipeline_network <pipeline-stage.json>")
    config=Path(sys.argv[1])
    if config.stat().st_size>16384:
        raise ValueError("pipeline configuration exceeds its size limit")
    server=PipelineListener(json.loads(config.read_text(encoding="utf-8")))
    try:
        print(json.dumps({"host":server.endpoint[0],"port":server.endpoint[1],"device":"cpu"}),flush=True)
        while True:
            try:
                server.serve_once()
            except (ValueError,EOFError,OSError,RuntimeError,KeyError,TypeError) as error:
                print(type(error).__name__,file=sys.stderr,flush=True)
    except KeyboardInterrupt:
        pass
    finally:
        server.close()


if __name__=="__main__":
    main()
