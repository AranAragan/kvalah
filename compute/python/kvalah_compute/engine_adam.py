def native_update(q, step_no, grad):
    parent = q.get("parent") or sha(bytes(114688))
    check(q.get("optimizer") == "adam-v1" and grad.shape == shape)
    req = dict(adam_v1=step_no, seq=q["seq"], round=q["round"], shard=q["shard"],
               parent=parent, gradient=pack(grad))
    print(json.dumps(req, separators=(",", ":")), flush=True)
    response = json.loads(sys.stdin.readline(160000))
    check(response["step"] == step_no and response["seq"] == q["seq"])
    return unpack(dict(parent=response["child"], delta=response["b"]))
