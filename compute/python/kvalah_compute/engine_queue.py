def queue_forward(q):
    global A
    check(q["op"] == "score" and digest(q["rows"]) == q["input"])
    sequences = q["rows"]
    check(len(sequences) in (4, 8) and all(0 < len(r) < 96 and all(
        type(x) is int and 0 <= x < 151936 for x in r) for r in sequences))
    # Identical full vocabulary projection and position indexing to step().
    # Only the last real prompt position participates. No labels or targets.
    A = tensor(frozen(39017))
    columns = tensor(np.asarray([[len(r)-1] for r in sequences], dtype=np.int32))
    started = clock()
    y = forward(tensor(np.zeros(shape, dtype="<f4")), batch(sequences), columns)
    tokens = cpu(xp.argmax(y[:, 0, :], -1)).tolist()
    check(bool(cpu(xp.isfinite(y).all())))
    sync()
    return dict(input=q["input"], tokens=tokens, forward_ns=clock()-started,
                device_peak=xp.get_peak_memory() if apple else xp.cuda.max_memory_allocated())
