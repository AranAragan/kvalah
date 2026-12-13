"""Rustc rename oracle. Never compile repo, user sources or build scripts."""
from pathlib import Path
import sys, tempfile, json, subprocess, hashlib, os
def run():
    with tempfile.TemporaryDirectory() as td:
        r = Path(td)
        mod, links = "", []
        for i in range(96):
            t, v = ("u32","u64","bool","i32")[i%4], f"arg{i%7}"
            mod+=f"pub fn probe_{i}({v}: {t}) -> {t} "+"{ "
            start = mod.rindex(v)
            if i%2: mod+="return "
            links.append([len(mod),start])
            mod+=v+("; " if i%2 else " ")+"}\n"
        def compile_scalar(src):
            (r/"oracle.rs").write_bytes(src.encode())
            return subprocess.run(["rustc","--edition=2024","--emit=metadata","--crate-type=lib","--error-format=json","oracle.rs"],cwd=td,capture_output=True,timeout=30)
        assert compile_scalar(mod).returncode==0
        bad=bytearray(mod.encode())
        for _,p in links:bad[p]=ord("z")
        out=compile_scalar(bad.decode())
        assert out.returncode!=0
        errors=[json.loads(l) for l in out.stderr.splitlines()]
        missing=sorted(s["byte_start"] for e in errors if (e.get("code") or {}).get("code")=="E0425" for s in e["spans"] if s["is_primary"])
        assert missing==[x[0] for x in links],missing
        (r/"scalar.rs").write_bytes(mod.encode())
        files=["scalar.rs"]
        for i,s in enumerate(["#[cfg(foo)]","fn a(){println!();}","trait Trait{}","type A=u8;","pub fn clash(a:u32)->u32{b}","unsafe fn f(){}","struct A;","mod external;"]):
            files.append(f"negative{i}.rs")
            (r/files[-1]).write_bytes((mod+s).encode())
        result=subprocess.run([str(Path(sys.argv[1]).resolve()),td],input="\n".join(files)+"\n",capture_output=True,text=True,timeout=15,check=True)
        items=[json.loads(l) for l in result.stdout.splitlines()]
        assert len(items)==len(files) and items[0]["partial"] and items[0]["links"]==links
        assert all(not x.get("links") and (x.get("error") or x.get("unsupported")) for x in items[1:])
        return dict(toolchain=subprocess.check_output(["rustc","-V"],text=True).strip(),corpus=hashlib.sha256(mod.encode()).hexdigest(),links=links,unbound=missing,negative=items[1:],hits=items[0]["hits"])
if __name__=="__main__":print(json.dumps(run()))
