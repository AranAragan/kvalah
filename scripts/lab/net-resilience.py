"""Run isolated signed HTTPS transfers and deterministic connection failures."""

import argparse
import asyncio
import json
from pathlib import Path
import shutil
import statistics
import time


LOOPBACK = "127.0.0.1"


async def spawn(binary, *args, **options):
    return await asyncio.create_subprocess_exec(
        str(binary), *(str(a) for a in args), **options
    )


class Relay:
    """Delay, pace and break actual TCP streams without touching host interfaces."""

    def __init__(self, port, *, cut_at=None, downtime=0, delay_ms=0, mbps=0):
        self.target = port
        self.cut_at = cut_at
        self.downtime = downtime
        self.delay = delay_ms / 1000
        self.bytes_s = mbps * 1_000_000 / 8
        self.until = 0
        self.events = []
        self.active = set()

    async def handle(self, reader, writer):
        sockets = [writer]
        task = asyncio.current_task()
        self.active.add(task)
        try:
            if time.monotonic() < self.until:
                writer.transport.abort()
                return
            incoming, outgoing = await asyncio.open_connection(LOOPBACK, self.target)
            sockets.append(outgoing)

            async def copy(source, sink, download):
                seen = 0
                if self.delay:
                    await asyncio.sleep(self.delay / 2)
                while data := await source.read(32 * 1024):
                    seen += len(data)
                    if download and self.cut_at is not None and seen >= self.cut_at:
                        self.events.append({"event": "tcp_abort", "tls_stream_bytes": seen,
                                            "at": time.monotonic()})
                        self.cut_at = None
                        self.until = time.monotonic() + self.downtime
                        for stream in sockets:
                            stream.transport.abort()
                        return
                    if download and self.bytes_s:
                        await asyncio.sleep(len(data) / self.bytes_s)
                    sink.write(data)
                    await sink.drain()
            pipes = [asyncio.create_task(copy(reader, outgoing, False)),
                     asyncio.create_task(copy(incoming, writer, True))]
            try:
                await asyncio.wait(pipes, return_when=asyncio.FIRST_COMPLETED)
            finally:
                for pipe in pipes:
                    pipe.cancel()
                await asyncio.gather(*pipes, return_exceptions=True)
        except (ConnectionError, OSError):
            pass
        finally:
            for stream in sockets:
                stream.close()
            self.active.discard(task)


async def run_receive(args, payload, cache, origin, mode, name, cancel=0):
    cache.mkdir(exist_ok=True)
    process = await spawn(args.binary, "receive", payload, args.certs, cache, origin,
                          mode, cancel, stdout=asyncio.subprocess.PIPE,
                          stderr=asyncio.subprocess.STDOUT)
    try:
        output, _ = await asyncio.wait_for(process.communicate(), args.deadline)
    except asyncio.TimeoutError:
        # Keep phase records from an orderly transfer stop. This hard limit
        # covers process failure and remains outside the transfer's deadline.
        return {"status": "INCOMPLETE", "reason": "harness_deadline",
                "deadline_s": args.deadline}
    finally:
        if process.returncode is None:
            process.kill()
            await process.wait()
    (args.output / f"{name}.log").write_bytes(output)
    lines = [json.loads(line) for line in output.decode("utf-8").splitlines()
             if line.startswith("{")]
    if process.returncode or not lines or "status" not in lines[-1]:
        raise RuntimeError(f"{name}: transfer did not return a result")
    return {**lines[-1], "requests": [line["requesting"] for line in lines[:-1]
                                     if "requesting" in line]}


async def restart_receiver(args, payload, cache, endpoint):
    cache.mkdir()
    process = await spawn(args.binary, "receive", payload, args.certs, cache,
                          endpoint, "adaptive", 0, stdout=asyncio.subprocess.PIPE,
                          stderr=asyncio.subprocess.STDOUT)
    observed = []
    try:
        while line := await asyncio.wait_for(process.stdout.readline(), 25):
            observed.append(line)
            if line.startswith(b"{") and json.loads(line).get("requesting") == 3:
                break
        else:
            raise RuntimeError("receiver did not reach a committed prefix")
        record = json.loads((payload / "layout.json").read_text(encoding="utf-8"))
        ledger = json.loads((cache / f"{record['sha256']}.json").read_text(encoding="utf-8"))
        assert ledger["received"]
    finally:
        if process.returncode is None:
            process.kill()
        await process.wait()
    (args.output / "restart-before.log").write_bytes(b"".join(observed))
    restarted = await run_receive(args, payload, cache, endpoint, "adaptive", "restart-after")
    assert restarted["status"] == "PASS"
    assert not set(ledger["received"]) & set(restarted["requests"])
    assert restarted["receipt"]["reused"] >= len(ledger["received"])
    return {"durable_before_stop": ledger["received"], "result": restarted,
            "old_process_exited": process.returncode is not None}


def clean(cache, parent):
    assert cache.resolve().parent == parent.resolve() and cache.name.startswith("run-")
    shutil.rmtree(cache)


async def measure(args, payload, endpoint):
    if args.suite == "control":
        control = await run_receive(args, payload, payload / "control", endpoint, "control",
                                    "isolated-control", cancel=12_000)
        return {"control": control}
    if args.suite == "stable":
        observations = []
        for i in range(3):
            pair = {}
            order = ("base", "adaptive") if i % 2 == 0 else ("adaptive", "base")
            for mode in order:
                cache = payload / f"run-{i}-{mode}"
                pair[mode] = await run_receive(args, payload, cache, endpoint, mode, f"pair-{i}-{mode}")
                clean(cache, payload)
            observations.append(pair)
        ratios = [row["base"]["wall_ms"] / row["adaptive"]["wall_ms"] for row in observations
                  if row["base"]["status"] == row["adaptive"]["status"] == "PASS"]
        median = statistics.median(ratios) if ratios else None
        return {"ratio_median": median, "observations": observations,
                "status": "PASS" if len(ratios) == 3 and median >= .95 else "FAIL"}
    if args.suite == "profile":
        rows = {}
        for mode in ("base", "adaptive"):
            cache = payload / f"run-profile-{mode}"
            stop_ms = args.transfer_limit * 1000
            rows[mode] = await run_receive(args, payload, cache, endpoint, mode, f"profile-{mode}",
                                           cancel=stop_ms)
            clean(cache, payload)
        return {"observations": rows}
    if args.suite == "paced":
        stop_ms = args.transfer_limit * 1000
        return {"observations": {"adaptive": await run_receive(
            args, payload, payload / "paced", endpoint, "adaptive", "loaded", cancel=stop_ms)}}
    if args.suite == "restart":
        return await restart_receiver(args, payload, payload / "restart-cache", endpoint)

    port = int(endpoint.rsplit(":", 1)[1])
    if args.suite == "break":
        results = {}
        control = await run_receive(args, payload, payload / "control", endpoint, "control",
                                    "isolated-control", cancel=4_000)
        for mode in ("base", "adaptive"):
            relay = Relay(port, cut_at=(8 << 20) + (128 << 10), downtime=1)
            proxy = await asyncio.start_server(relay.handle, LOOPBACK, 0)
            async with proxy:
                proxy_port = proxy.sockets[0].getsockname()[1]
                observed = await run_receive(args, payload, payload / f"break-{mode}",
                                             f"https://{LOOPBACK}:{proxy_port}", mode, f"break-{mode}")
                assert len(relay.events) == 1
                results[mode] = {"observed": observed, "injected_fault": relay.events[0]}
            if relay.active:
                await asyncio.gather(*list(relay.active), return_exceptions=True)
        new = results["adaptive"]["observed"]
        prior = results["base"]["observed"]
        p95 = new["control"]["p95_ms"]
        isolated = control["control"]["p95_ms"]
        assert prior["status"] == "INCOMPLETE" and new["status"] == "PASS"
        assert new["data"]["retried"] >= 1 and new["data"]["recovery_ms"] <= 30_000
        assert new["requests"] == list(range(new["receipt"]["received"]))
        assert new["control"]["errors"] == 0 and p95 is not None and isolated is not None
        assert p95 - isolated <= 250
        return {"control": control, "comparison": results, "status": "PASS"}

    relay = Relay(port, mbps=4)
    proxy = await asyncio.start_server(relay.handle, LOOPBACK, 0)
    async with proxy:
        proxy_port = proxy.sockets[0].getsockname()[1]
        cancelled = await run_receive(args, payload, payload / "cancelled",
                                      f"https://{LOOPBACK}:{proxy_port}", "adaptive", "cancel", cancel=500)
    if relay.active:
        await asyncio.gather(*list(relay.active), return_exceptions=True)
    assert cancelled["status"] == "INCOMPLETE" and cancelled["wall_ms"] <= 2_500
    resumed = await run_receive(args, payload, payload / "cancelled", endpoint, "adaptive", "cancel-resume")
    assert resumed["status"] == "PASS"
    return {"cancelled": cancelled, "resumed": resumed, "status": "PASS"}


async def main(args):
    payload = args.workspace.resolve()
    payload.mkdir()
    args.output.mkdir()
    block = [args.chunk_kib] if args.chunk_kib != 4096 else []
    prepare = await spawn(args.binary, "prepare", payload, args.mib, *block,
                          stdout=asyncio.subprocess.PIPE)
    output, _ = await asyncio.wait_for(prepare.communicate(), 180)
    assert prepare.returncode == 0
    (args.output / "fixture.json").write_bytes(output)
    log = (args.output / "server.log").open("xb")
    pacing = [args.pacing, args.bits] if args.pacing else []
    server = await spawn(args.binary, "serve", payload, args.certs, 0, *pacing,
                         stdin=asyncio.subprocess.PIPE, stdout=asyncio.subprocess.PIPE,
                         stderr=log)
    address = await asyncio.wait_for(server.stdout.readline(), 20)
    endpoint = json.loads(address)["origin"]
    log.write(address)
    log.flush()

    async def collect_lines():
        while line := await server.stdout.readline():
            log.write(line)
            log.flush()

    collector = asyncio.create_task(collect_lines())
    try:
        measurements = await measure(args, payload, endpoint)
    finally:
        server.stdin.close()
        try:
            await asyncio.wait_for(server.wait(), 6)
        except asyncio.TimeoutError:
            server.kill()
            await server.wait()
        await collector
        log.close()
    measurements["server_exit"] = server.returncode
    (args.output / "result.json").write_text(json.dumps(measurements, indent=2) + "\n", encoding="utf-8")
    print(json.dumps({"mib": args.mib, "suite": args.suite,
                      "status": measurements.get("status", "MEASURED")}), flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    for field in ("binary", "certs", "workspace", "output"):
        parser.add_argument(field, type=Path)
    parser.add_argument("--mib", type=int, choices=(32, 512, 2048), default=32)
    parser.add_argument("--chunk-kib", type=int, choices=(256, 512, 1024, 2048, 4096), default=4096)
    parser.add_argument("--suite", choices=("stable", "break", "restart", "cancel", "profile", "control", "paced"), required=True)
    parser.add_argument("--deadline", type=int, default=420)
    parser.add_argument("--transfer-limit", type=int, default=0)
    parser.add_argument("--pacing", choices=("fixed", "adaptive"))
    parser.add_argument("--bits", type=int, default=0)
    args = parser.parse_args()
    if args.pacing and args.bits < 64_000:
        parser.error("--pacing requires a path capacity in --bits")
    asyncio.run(main(args))
