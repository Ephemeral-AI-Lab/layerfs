import random,os,json,subprocess,tempfile
from calls import Path,call,guest
a,b=[Path(os.getenv(var, '/layerfs/workspaces/build-target/'+name)) for var,name in [('A','base510'),('B','final510')]]
env=dict(os.environ,LAYERFS_CALLER="codex_510review")
with tempfile.TemporaryDirectory(dir=Path.home()) as h:
    env.update(LAYERFS_ROOT=h,TMPDIR=h)
    for args in [['help','--json'],['file','read','--bad-option'],['file','write','s/p','work','/file','--create','--from','/no-such-510']]:
        def run(x):
            p=subprocess.run([x,*args],capture_output=True,env=env,timeout=8)
            return p.returncode,p.stdout,p.stderr
        left,right=run(a),run(b)
        assert left==right and (left[0]!=0 if args[0]!='help' else left[0]==0),(args,left[0],right[0])
        print(args[:2], left[0], 'identical')
for worker,client in [(a,b),(b,a)]:
    with tempfile.TemporaryDirectory(dir=Path.home()) as h:
        root=Path(h)
        env.update(LAYERFS_ROOT=h,TMPDIR=h)
        call(client,env,"home","init")
        with guest(worker,env,root):
            call(client,env,'store','create','s','--machine','docker')
            seed=root/'seed'
            seed.mkdir()
            call(client,env,'project','init','s/p',seed)
            call(client,env,'branch','fork','s/p','work','main')
            rng=random.Random(510)
            expected={}
            for i,n in enumerate([0,1,1023,4096,65535,65536,65537,1048576]):
                payload=rng.randbytes(n)
                name='file'+str(i)
                path=root/'input'
                path.write_bytes(payload)
                call(client,env,'file','write','s/p','work','/'+name,'--create','--from',path)
                expected[name]=payload
            call(client,env,'project','export','s/p',root/'out','--branch','work')
            assert {f.name:f.read_bytes() for f in (root/'out').iterdir()}==expected
            print(worker.name,client.name,'8 writes roundtripped')
