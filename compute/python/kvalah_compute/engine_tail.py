# Embedded with the pinned train kernel only.
tail_pin = "e38bbf8f5ae41a09e66b5e39a28456b8901bb683c9188e172aecc79fc8cbe974"
tail_ids = "39c7fc567c2d2ecdff6c6cdd676e0a9a72b00bb47158f112a09854b04e9e6608"


def checked(name, pin, size):
    p = root / name
    check(p.is_file() and not p.is_symlink())
    with p.open("rb") as f:
        raw = f.read(size+1)
    check(len(raw) <= size and sha(raw) == pin)
    return raw


def boundary_inputs(pin):
    check(not (root/"model.safetensors").exists() and not (work/"tickets.json").exists())
    obj = json.loads(checked("boundary.json", pin, 131072))
    check(obj["ids"] == tail_ids and obj["source"] == pins["model.safetensors"])
    check(obj["cut"] == 20 and obj["subset"] == tail_pin)
    check(obj["scope"] in (("apple", "apple_pair") if apple else ("all",)))
    return obj["packets"]


def load_tail():
    pin = "fe415542494d1ea4ab84fc3d33de93515ab3f3e7a4919a1192139740805d13cc"
    m = json.loads(checked("manifest.json", pin, 11238))
    raw = checked("tail.safetensors", tail_pin, 391575856)
    check(int.from_bytes(raw[:8], "little") == 5672 and json.loads(raw[8:5680]) == m["tensors"])
    result = {}
    for k, expected in m["checksums"].items():
        v = m["tensors"][k]
        i, j = v["data_offsets"]
        buf = memoryview(raw)[5680+i:5680+j]
        check(sha(buf) == expected and v["dtype"] == "BF16")
        bf = np.frombuffer(buf, dtype="<u2")
        data = np.empty(len(bf), dtype="<f2")
        for i in range(0, len(bf), 1 << 20):
            block = slice(i, i+(1 << 20))
            data[block] = (bf[block].astype("<u4") << 16).view("<f4")
        result[k] = tensor(data.reshape(v["shape"]))
    check(len(result) == 50)
    return result


def export_batch(x, indices):
    buf = np.asarray(cpu(x), dtype="<f2")
    check(x.shape == buf.shape and np.isfinite(buf).all())
    packet = dict(indices=indices, n=buf.shape[1], lengths=[len(rows[i][0])+1 for i in indices],
                  labels=[rows[i][1] for i in indices], masks=digest([rows[i] for i in indices]),
                  sha=sha(buf.tobytes()))
    p = work / ("x%d.bin" % indices[0])
    if p.exists():
        check(not p.is_symlink() and sha(p.read_bytes()) == packet["sha"])
    else:
        with p.open("xb") as dest:
            dest.write(buf.tobytes())
    exported_packets.append(packet)


def tail_batch(indices):
    i = indices[0]
    p = packets[str(i)]
    n, lengths, targets = p["n"], p["lengths"], p["labels"]
    check(p["indices"] == indices and len(lengths) == len(targets) == 8)
    check(2 <= n <= 96 and max(lengths) == n and min(lengths) >= 2)
    check(all(32 <= t <= 38 and e == 151645 for t, e in targets))
    raw = checked("x%d.bin" % i, p["sha"], 8*n*896*2)
    x = np.frombuffer(raw, dtype="<f2").reshape(8, n, 896).copy()
    check(np.isfinite(x).all())
    return [[0]*k for k in lengths], targets, tensor(x)


def checked_en02(pin):
    p = work / "en02.json"
    check(p.is_file() and not p.is_symlink())
    with p.open("rb") as f:
        raw = f.read((1 << 20)+1)
    check(len(raw) <= 1 << 20 and sha(raw) == pin)
    return raw


def export_en02():
    import os
    slot = prefix_plans.index(plan)
    ordinal, shard = (0, 2) if slot == 6 else divmod(slot, 2)
    indexes = en_data["schedule"][shard][ordinal]
    check(len(indexes) == 8 and len(set(indexes)) == (7 if (shard, ordinal) == (1, 2) else 8))
    check(all(en_data["train"][i]["shard"] == shard for i in indexes))
    sequences = [rows[i][0]+rows[i][1][:1] for i in indexes]
    packet = dict(indices=indexes, lengths=list(map(len, sequences)),
                  labels=[rows[i][1] for i in indexes], masks=digest([rows[i] for i in indexes]))
    pins02 = ("c75175d5f89863913af915e6390dc90552487beb3ab14ef1ef87f2cdb566eb86",
              "311eaafca119a1a98028b3205ba96330091e5badfe646c167d58ae48c8310200",
              "366a31924a109d498ba45433435f0d069ec9924acbf8e16a181ad331695362df",
              "e78f6ae56579c667ec1b5201524e9c5607a03ee299e2f8f04eacd84d108d63d6",
              "2712db62a8cf4d122da09fbbe87a97907d297a8850d134e3400a3130babf2255",
              "2dbe84fcb414bfc46bba72713cc74e518ce36b62ea1f751986494824456dcf4e",
              "65730c7830b05e816bef497432c3ec41820ddce8731f165a7f035ad8c7e211d1")
    check(digest(packet) == pins02[slot])
    with xp.inference_mode():
        hidden = forward(None, batch(sequences), None)
        check(hidden.is_cuda and hidden.shape == (8, (76, 96, 96, 72, 96, 83, 82)[slot], 896))
        buf = np.asarray(cpu(hidden), dtype="<f2")
    check(np.isfinite(buf).all())
    raw = buf.tobytes()
    with (work / "x02.bin").open("xb") as dest:
        dest.write(raw)
        dest.flush()
        os.fsync(dest.fileno())
    return dict(en_batch=packet, activation=sha(raw))
