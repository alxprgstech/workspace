"""Air-gapped synthetic smoke in two independent disposable project roots."""
import base64, hashlib, io, json, os, pathlib, subprocess, sys, shutil, tarfile, tempfile, zipfile
P=pathlib.Path
script=P(__file__).with_name("hydrate-dependency-cache.py").resolve()
for tool in ("cargo","rustc","npm","node"):
    if not shutil.which(tool):
        raise SystemExit(f"NOT VERIFIED: required executable {tool} unavailable (configure your Rust/Node toolchain)")

def run(args,cwd,env):
    subprocess.run(args,cwd=cwd,env=env,check=True)
with tempfile.TemporaryDirectory() as tmp:
    root=P(tmp); downloads=root/"download";downloads.mkdir()
    def archive(file, members):
        with tarfile.open(downloads/file,"w:gz") as a:
            for n,v in members.items():
                data=v.encode();i=tarfile.TarInfo(n);i.size=len(data);a.addfile(i,io.BytesIO(data))
    archive("fixture-1.0.0.tgz",{"package/package.json":'{"name":"fixture","version":"1.0.0","main":"index.js"}',"package/index.js":"module.exports=42;"})
    archive("fixture-1.0.0.crate",{"fixture-1.0.0/Cargo.toml":'[package]\nname="fixture"\nversion="1.0.0"\nedition="2021"\n',"fixture-1.0.0/src/lib.rs":"pub fn value()->u32{42}"})
    whl="fixture-1.0.0-py3-none-any.whl"
    with zipfile.ZipFile(downloads/whl,"w") as a:
        for n,v in {"fixture.py":"value=42","fixture-1.0.0.dist-info/METADATA":"Metadata-Version: 2.1\nName: fixture\nVersion: 1.0.0\n","fixture-1.0.0.dist-info/WHEEL":"Wheel-Version: 1.0\nRoot-Is-Purelib: true\nTag: py3-none-any\n","fixture-1.0.0.dist-info/RECORD":""}.items():a.writestr(n,v)
    npm_sri="sha512-"+base64.b64encode(hashlib.sha512((downloads/"fixture-1.0.0.tgz").read_bytes()).digest()).decode()
    cargo_sha=hashlib.sha256((downloads/"fixture-1.0.0.crate").read_bytes()).hexdigest()
    wheel_sha=hashlib.sha256((downloads/whl).read_bytes()).hexdigest()
    manifest=[{"ecosystem":eco,"name":"fixture","version":"1.0.0","file":name,"integrity":integrity} for eco,name,integrity in [("npm","fixture-1.0.0.tgz",npm_sri),("cargo","fixture-1.0.0.crate","sha256:"+cargo_sha),("pip",whl,"sha256:"+wheel_sha)]]
    (root/"manifest.json").write_text(json.dumps(manifest))
    for k in ("one","two"):
        w=root/k;w.mkdir();env=os.environ.copy();env.update({"NPM_CONFIG_CACHE":str(w/"npm-cache"),"CARGO_HOME":str(w/"cargo-home"),"CARGO_TARGET_DIR":str(w/"target"),"PIP_NO_INDEX":"1"})
        run([sys.executable,str(script),str(root/"manifest.json"),str(downloads),str(w/"hydrated")],w,env)
        (w/"package.json").write_text('{"name":"fixture-project","version":"1.0.0","dependencies":{"fixture":"1.0.0"}}')
        (w/"package-lock.json").write_text(json.dumps({"name":"fixture-project","version":"1.0.0","lockfileVersion":3,"requires":True,"packages":{"":{"name":"fixture-project","version":"1.0.0","dependencies":{"fixture":"1.0.0"}},"node_modules/fixture":{"version":"1.0.0","resolved":"https://registry.npmjs.org/fixture/-/fixture-1.0.0.tgz","integrity":npm_sri}}}))
        run(["npm","ci","--offline","--ignore-scripts","--no-audit","--no-fund"],w,env)
        run(["node","-e","if(require('fixture')!==42) process.exit(1)"],w,env)
        (w/"Cargo.toml").write_text('[package]\nname="fixture-project"\nversion="1.0.0"\nedition="2021"\n[dependencies]\nfixture="1.0.0"\n')
        (w/"Cargo.lock").write_text(f'version = 4\n[[package]]\nname="fixture"\nversion="1.0.0"\nsource="registry+https://github.com/rust-lang/crates.io-index"\nchecksum="{cargo_sha}"\n[[package]]\nname="fixture-project"\nversion="1.0.0"\ndependencies=["fixture"]\n')
        (w/"src").mkdir();(w/"src/main.rs").write_text("fn main(){ assert_eq!(fixture::value(),42); }")
        run(["cargo","--config",str(w/"hydrated/cargo-config.toml"),"run","--offline","--locked"],w,env)
        (w/"requirements.txt").write_text(f"fixture==1.0.0 --hash=sha256:{wheel_sha}\n")
        run([sys.executable,"-m","pip","install","--no-index","--find-links",str(w/"hydrated/wheels"),"--require-hashes","--target",str(w/"python-target"),"-r","requirements.txt"],w,env)
        run([sys.executable,"-c","import sys; sys.path.insert(0,'python-target'); import fixture; assert fixture.value==42"],w,env)
    print("Both independent project roots: npm ci, cargo --offline --locked, pip --no-index --require-hashes PASS")
