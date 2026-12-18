"""Content-addressed placement, restricted to trusted members of one lab.

'plan' uses no activations. 'bind' requires an approved real donor table and
does not transfer anything. Receipts must still be verified by the client.
"""
from pathlib import Path
from collections import Counter
import hashlib
import json
import struct
import sys

PROTOCOL = "728f86cbf821a1379c5ed20cd7b5bf1a34f4d4732ed5d32b1a57ed9de81efc51"
KEYS = "d1138c8e001442b3f11a5c33487af4d6c0b0f6c0c683309adb793e89c6f4d6df"
EXTRACT = "20b2221a4e2775f8c83e0944423f44f9bd22e0262b6995fcf38dfee2ac58d5f3"
NODES = ("msi", "rog", "mac", "s21")


def need(ok):
    if not ok:
        raise ValueError("invalid MT01 placement evidence")


def sha(data):
    return hashlib.sha256(data).hexdigest()


def checked(path, pin):
    data = path.read_bytes()
    need(sha(data)==pin)
    return data


def train(root):
    rows = json.loads(checked(root/"vault/tokens-a/extract.json", EXTRACT))
    count = Counter()
    for row in rows:
        count.update({k for group in row["aligned"] for k in group})
    keys = sorted(k for k in count if count[k] >= 2)
    need(len(rows)==256 and len(keys)==1200 and sha("".join(keys).encode())==KEYS)
    return keys, [count[k] for k in keys]


def placement(keys, width):
    # Rendezvous hashing leaves every non-S21 primary in place on removal of S21.
    need(width in (3,4))
    return {key: sorted(NODES[:width], key=lambda node: sha(
            b"MT01/placement/v1" + bytes.fromhex(PROTOCOL+key)+node.encode()),reverse=True)
            for key in keys}


def lookup(query, directory):
    return [next((k for k in suffixes if k in directory), None) for suffixes in query]


def plan(root):
    keys,_ = train(root)
    triple, four = (placement(keys, width) for width in (3,4))
    need(all([x for x in four[k] if x!="s21"]==triple[k] for k in keys))
    result = dict(protocol=PROTOCOL, dictionary=KEYS, status="ESTIMATE", measured=False,
                  rows=len(keys), row_bytes=3072, capacity={}, routes={})
    # Calculate demand solely from the pinned, label-free query hashes.
    for label, layout in (("three",triple),("four",four)):
        counts = Counter(order[0] for order in layout.values())
        result["capacity"][label] = {k:{"rows":n,"bytes":n*3072} for k,n in counts.items()}
        for role,pin in (("validation","e681a8ae377d07388f72f7e91201ca47c84fea70d6dd8173808f10cbf9b5642f"),
                         ("test","bbeefd6e3b5ea8522633db74af125df21a22221143e085db98a2de324beef1f1")):
            rows=json.loads(checked(root/"vault/tokens-a"/(role+"-target.json"),pin))
            hits=[set(lookup(row["query"],layout))-{None} for row in rows]
            ids=set().union(*hits)
            result["routes"][label+"_"+role]={
                k:dict(distinct=sum(layout[x][0]==k for x in ids),
                       queries=sum(any(layout[x][0]==k for x in h) for h in hits))
                for k in counts}
    result["failover_to_previous_primary"] = sum(four[k][0]=="s21" and four[k][1]==triple[k][0] for k in keys)
    return result


def bind(root,folder,key_pin,table_pin):
    keys,support=train(root)
    meta=json.loads(checked(folder/"keys.json",key_pin))
    need(meta==dict(keys=keys, support=support, protocol=PROTOCOL))
    table=checked(folder/"table.safetensors",table_pin)
    size,=struct.unpack("<Q",table[:8])
    need(1<=size<=16384)
    head=json.loads(table[8:8+size])
    data=memoryview(table)[8+size:]
    need(head=={"memory":dict(dtype="F16",shape=[len(keys),1536],data_offsets=[0,len(data)])}
         and len(data)==3072*len(keys))
    rows={}
    for i,k in enumerate(keys):
        raw=data[3072*i:3072*(i+1)]
        need(all((b&0x7c)!=0x7c for b in raw[1::2]))
        rows[k]=sha(raw)
    return dict(protocol=PROTOCOL, keys=key_pin, table=table_pin, ids=rows)


if __name__=="__main__":
    root=Path(sys.argv[2])
    if sys.argv[1]=="plan":
        print(json.dumps(plan(root),sort_keys=True,indent=2))
    elif sys.argv[1]=="bind":
        data=bind(root,Path(sys.argv[3]),sys.argv[4],sys.argv[5])
        with Path(sys.argv[6]).open("x") as f:
            json.dump(data,f,sort_keys=True)
    else:
        raise SystemExit("plan or bind required")
