# Source archive for the #470 measurements

These are the historical test and runner inputs for the CSVs. They assume a disposable, isolated Linux environment with an empty private temporary directory, no credentials and no development Stores. The paths and port numbers are specific to that environment. Do not run these on a shared host. In particular, the PostgreSQL variant replaces the Store test fixture for the measurement only. It creates a new schema per process and relies on disposal of the whole test database.

## Test inputs

The first diff is relative to d5600c6. For 6f1b44e1 the same test module is appended to the earlier concurrent_commits.rs. The second diff changes the SQLite probe to use PostgreSQL. Build the daemon store test in release mode separately for each arm and backend. The runners refer to the earlier executable as store-bench470prior29 and the later one as store-close470dec29.

### SQLite

```diff
--- a/engine/crates/layerfs-daemon/tests/store/concurrent_commits.rs
+++ b/engine/crates/layerfs-daemon/tests/store/concurrent_commits.rs
@@ -391,3 +391,6 @@
     }
     fixture.cleanup();
 }
+
+#[path = "../../../../../perf/layerfs-project-470/commit.rs"]
+mod close_cost;
--- /dev/null
+++ b/perf/layerfs-project-470/commit.rs
@@ -0,0 +1,151 @@
+use super::*;
+use layerfs_history::NodeId;
+use layerfs_protocol::daemon::{WorkspaceToken,CommitKnowledge};
+use std::{sync::mpsc,time::{Instant,Duration},thread};
+
+fn request(token:WorkspaceToken,force:bool,expected:Option<NodeId>)->Request {
+ Request::Commit(CommitControl{token,force,expected,caller:None,message:None})
+}
+fn stats()->(u64,u64,usize,usize){
+ let text=fs::read_to_string("/proc/self/status").unwrap();
+ let get=|k:&str|text.lines().find_map(|l|l.strip_prefix(k)).unwrap().split_whitespace().next().unwrap().parse::<u64>().unwrap();
+ (get("VmRSS:"),get("VmHWM:"),fs::read_dir("/proc/self/fd").unwrap().count(),fs::read_dir("/proc/self/task").unwrap().count())
+}
+fn finish(f:&Fixture,ts:&[WorkspaceToken]){
+ for &t in ts{
+  let Reply::Revoked(_,ticket)=f.service.execute_control(&Request::RevokeForUnmount(t)).unwrap().reply else {panic!()};
+  let done=f.service.execute_control(&Request::DetachRevoked(t,ticket)).unwrap();
+  assert!(matches!(done.reply,Reply::Unmounted(_)|Reply::UnmountPending(_,_)));
+ }
+ drain(f,ts)
+}
+fn drain(f:&Fixture,ts:&[WorkspaceToken]){
+ let start=Instant::now();
+ while f.service.workspaces()!=Some(0)||ts.iter().any(|t|f.sdk.owner.client().observe_cleanup(None,t.namespace,t.workspace.to_bytes()).unwrap()!=layerfs_overlay::CleanupState::Gone){
+  assert!(start.elapsed()<Duration::from_secs(8));thread::sleep(Duration::from_micros(50));
+ }
+}
+fn bytes(dir:&std::path::Path)->u64{
+ fs::read_dir(dir).unwrap().map(|e|{let e=e.unwrap();if e.file_type().unwrap().is_dir(){bytes(&e.path())}else{e.metadata().unwrap().len()}}).sum()
+}
+#[test]
+#[ignore]
+fn proof(){
+ let mode=std::env::var("MODE").unwrap();
+ let f=fixture("commit470");
+ let service=&f.service;
+ let cnt=match mode.as_str(){"independent"|"shared"=>4,_=>1};
+ let lanes:Vec<_>=(0..cnt).map(|i|if mode=="independent"{let name=format!("b{i}");f.sdk.fork(&name);name}else{LANE.to_string()}).collect();
+ let rounds=match mode.as_str(){"refusal"=>2,"large"=>1,_=>51};
+ for i in 0..rounds {
+  let mut tokens=vec![];
+  for (j,lane) in lanes.iter().enumerate(){
+    tokens.push(bind(&f,(j+1) as u8,lane));
+  }
+  let start=Instant::now();
+  thread::scope(|scope|{
+   for (j,&token) in tokens.iter().enumerate(){
+    let fixture=&f;
+    let m=&mode;
+    scope.spawn(move||write(fixture,token,(j+1) as u8,&format!("x{i}-{j}"),m,i));
+   }
+  });
+  let wrote=start.elapsed().as_micros();
+  let mut refused=0;let mut merged=0;let mut interrupt=0;let mut exit=0;
+  let t=tokens[0];
+  let store=bytes(&f.sdk.host.store_directory());
+  let overlay=bytes(&f.sdk.host.directory)-store;
+  if mode=="refusal"&&i==1{
+    let Reply::Status(s)=service.execute_control(&Request::Status(t)).unwrap().reply else{panic!()};
+    let a=Instant::now();
+    let err=service.execute_control(&request(t,false,Some(NodeId::Layer(s.binding.branch.base_layer)))).expect_err("stale");
+    refused=a.elapsed().as_micros();
+    assert!(format!("{err:?}").contains("HeadMoved"),"{err:?}");
+  }
+  let start=Instant::now();
+  let commit;
+  if mode=="interrupted"{
+    let (tx,rx)=mpsc::channel();let (go,wait)=mpsc::channel();
+    thread::scope(|scope|{
+     let worker=scope.spawn(move||service.execute(&request(t,false,None),move|_,_,s|{
+      tx.send(()).unwrap();wait.recv_timeout(Duration::from_secs(5)).unwrap();
+      Ok(layerfs_content::filesystem::FilesystemRootId(s.effective_root))
+     }).is_ok());
+     rx.recv_timeout(Duration::from_secs(5)).unwrap();
+     let a=Instant::now();
+     let Reply::Revoked(_,ticket)=service.execute_control(&Request::RevokeForUnmount(t)).unwrap().reply else{panic!()};
+     let done=service.execute_control(&Request::DetachRevoked(t,ticket)).unwrap();
+     interrupt=a.elapsed().as_micros();
+     assert_eq!(done.reply,Reply::UnmountPending(t,CommitKnowledge::Unknown));assert!(!worker.is_finished());
+     go.send(()).unwrap();let _=worker.join().unwrap();exit=a.elapsed().as_micros();
+    });
+    commit=start.elapsed().as_micros();drain(&f,&tokens);
+  }else{
+   let barrier=Barrier::new(cnt);
+   let force=mode=="forced";
+   let times=thread::scope(|scope|{
+    let workers:Vec<_>=tokens.iter().map(|&token|{
+     let b=&barrier;
+     scope.spawn(move||{b.wait();let a=Instant::now();let reply=service.execute_control(&request(token,force,None)).unwrap().reply;
+      (a.elapsed().as_micros(),match reply{Reply::Committed(_)=>0,Reply::MergeCommitted(_)=>1,_=>panic!("{reply:?}")})})
+    }).collect();
+    workers.into_iter().map(|w|w.join().unwrap()).collect::<Vec<_>>()
+   });
+   commit=start.elapsed().as_micros();
+   for (us,m) in times{merged+=m;eprintln!("ONE {i} {us}");}
+   finish(&f,&tokens);
+  }
+  let done=start.elapsed().as_micros();
+  let (rss,hwm,fd,threads)=stats();
+  eprintln!("ROW {i} {wrote} {commit} {refused} {merged} {interrupt} {exit} {done} {rss} {hwm} {fd} {threads} {store} {overlay}");
+ }
+ if mode=="refusal"{assert_eq!(read(&f,"/x1-0-999"),"payload");}
+ thread::sleep(Duration::from_millis(100));
+ eprintln!("IDLE {:?}",stats());f.cleanup();
+}
+fn bind(fixture:&Fixture,id:u8,lane:&str)->WorkspaceToken {
+    let bound = fixture
+        .service
+        .execute_control(&Request::Mount {
+            workspace: WorkspaceId::from_authority([id; 32]).unwrap(),
+            branch: BranchId::named(
+                LayerStackId::from_authority([23; 16]),
+                &HistoryName::new(lane).unwrap(),
+            ),
+        })
+        .unwrap();
+    let Reply::Bound { token, .. } = bound.reply else {
+        panic!("binding: {:?}", bound.reply);
+    };
+token
+}
+fn write(fixture:&Fixture,token:WorkspaceToken,id:u8,name:&str,mode:&str,i:usize) {
+    let operation = fixture.service.operation(token).unwrap();
+    let route = operation.workspace().route();
+    let source = operation
+        .overlay()
+        .acquire_base_source(route, 9000 + u64::from(id))
+        .unwrap();
+    let view = operation.workspace().view_for_source(source).unwrap();
+    let now = Time {
+        seconds: 123,
+        nanoseconds: 0,
+    };
+    let apply = |op| {
+        let outcome = operation
+            .workspace()
+            .mutate(operation.overlay(), operation.ports(), &view, op, now)
+            .unwrap();
+        let Outcome::Applied { publication, stat } = outcome else {
+            panic!("mutation: {outcome:?}");
+        };
+        operation.overlay().reply_attempted(publication).unwrap();
+        stat
+    };
+for k in 0..if mode=="refusal"&&i==1 {1000}else{1}{ let path=if mode=="refusal"{format!("{name}-{k}")}else{name.to_owned()}; let created=apply(Operation::Create{parent:view.root_serial(),name:PathName::new(&path).unwrap(),mode:0o644}).unwrap();for j in 0..if mode=="large"{8192}else{1}{let data=if mode=="large"{let mut v=vec![id;131072];v[..8].copy_from_slice(&(j as u64).to_le_bytes());v}else{b"payload".to_vec()};apply(Operation::Write{serial:created.serial,position:Position::At((j*131072)as u64),data:data.into()});}}
+    drop(view);
+    operation
+        .overlay()
+        .release_base_source(route, source)
+        .unwrap();
+}
```

### PostgreSQL changes

```diff
--- a/engine/crates/layerfs-store-service/tests/support/installed_store.rs
+++ b/engine/crates/layerfs-store-service/tests/support/installed_store.rs
@@ -79,8 +79,7 @@
         let config = PersistenceConfig::sqlite(&sealed)
             .with_sqlite_profile(SqlitePersistenceProfile::Normal)
             .with_sqlite_acquisition(SqliteAcquisitionSchema::Tables);
-        let handles = SqliteHandles::create(
-            config.clone(),
+let handles=layerfs_persistence::PostgresHandles::create(&pg(),
             policy,
             &HistoryCatalogConfig {
                 binding_key: BINDING.to_vec(),
@@ -120,12 +119,7 @@
             })
             .unwrap();
         drop(storage);
-        let sealed = handles.seal().unwrap();
-        let installed = store_directory.join("store.sqlite");
-        std::fs::copy(sealed.path, &installed).unwrap();
-        // No source or sealed original remains available to the consumer.
-        std::fs::remove_dir_all(source).unwrap();
-        std::fs::remove_file(&config.path).unwrap();
+drop(handles); std::fs::remove_dir_all(source).unwrap(); let installed=sealed;
         Self {
             directory,
             config: PersistenceConfig {
@@ -164,3 +158,4 @@
 pub fn bytes(n: usize) -> Vec<u8> {
     format!("complete installed file {n:06}\n").into_bytes()
 }
+pub fn pg()->layerfs_persistence::PostgresSelection { layerfs_persistence::PostgresSelection::new(&std::env::var("SCRATCH_PG").unwrap(),&format!("proof{}",std::process::id())) }
--- a/engine/crates/layerfs-store-service/tests/support/sdk.rs
+++ b/engine/crates/layerfs-store-service/tests/support/sdk.rs
@@ -83,7 +83,7 @@
     fn open_profile(host: installed::Fixture, profile: layerfs_overlay::ProfileConfig) -> Self {
         let config = OwnerConfig::default();
         let opened = open_store_observed(
-            host.config.clone(),
+            installed::pg(),
             installed::BINDING,
             installed::CURSOR,
             config.namespaces,
--- a/perf/layerfs-project-470/commit.rs
+++ b/perf/layerfs-project-470/commit.rs
@@ -36,7 +36,7 @@
  let service=&f.service;
  let cnt=match mode.as_str(){"independent"|"shared"=>4,_=>1};
  let lanes:Vec<_>=(0..cnt).map(|i|if mode=="independent"{let name=format!("b{i}");f.sdk.fork(&name);name}else{LANE.to_string()}).collect();
- let rounds=match mode.as_str(){"refusal"=>2,"large"=>1,_=>51};
+ let rounds=match mode.as_str(){"refusal"=>2,"large"=>1,_=>std::env::var("N").ok().map(|s|s.parse::<usize>().unwrap()+1).unwrap_or(51)};
  for i in 0..rounds {
   let mut tokens=vec![];
   for (j,lane) in lanes.iter().enumerate(){
@@ -68,10 +68,10 @@
     let (tx,rx)=mpsc::channel();let (go,wait)=mpsc::channel();
     thread::scope(|scope|{
      let worker=scope.spawn(move||service.execute(&request(t,false,None),move|_,_,s|{
-      tx.send(()).unwrap();wait.recv_timeout(Duration::from_secs(5)).unwrap();
+      tx.send(()).unwrap();wait.recv_timeout(Duration::from_secs(12)).unwrap();
       Ok(layerfs_content::filesystem::FilesystemRootId(s.effective_root))
      }).is_ok());
-     rx.recv_timeout(Duration::from_secs(5)).unwrap();
+     rx.recv_timeout(Duration::from_secs(12)).unwrap();
      let a=Instant::now();
      let Reply::Revoked(_,ticket)=service.execute_control(&Request::RevokeForUnmount(t)).unwrap().reply else{panic!()};
      let done=service.execute_control(&Request::DetachRevoked(t,ticket)).unwrap();
```


## Runners and aggregation

SQLite takes a mode name. PostgreSQL takes the mode, the sequence AAAAAA or ABBAAB, and the number of warm groups. The relay listens on loopback port 5433 in front of the disposable server. The pinned variant takes the same arguments and stores its results under bound470. For those rows the PostgreSQL summarizer used bound470 in place of proof470. Each summarizer prints rows without the header. The CSV files include the header and preserve arm order within each mode. The SQLite large case ran the first two control arms separately and appended the remaining arms to that record.

### sqlite.py

```python
import signal,subprocess as sp,time,statistics as st,sys,os,json,tempfile,re
signal.alarm(118)
for m in sys.argv[1:]:
 out=[]
 for k in ('AAAAAA','ABBAAB'):
  for arm in k:
   exe='release/store-'+('bench470prior29' if arm=='A' else 'close470dec29')
   with tempfile.TemporaryDirectory(dir='/layerfs/home/tmp') as d:
    t=time.monotonic()
    p=sp.run([exe,'--ignored','--exact','concurrent_commits::close_cost::proof','--nocapture','--test-threads=1'],env=dict(os.environ,MODE=m,TMPDIR=d,LAYERFS_ROOT=d+'/root'),capture_output=True,text=True,timeout=110 if m=='large' else 15)
    if p.returncode: print(p.stdout[-500:],p.stderr[-1200:]);sys.exit(2)
    rows=[list(map(int,x.split())) for x in re.findall('ROW ([0-9 ]+)',p.stderr)]
    assert rows
    samples=rows[1:] or rows
    med=[st.median(c) for c in zip(*samples)]
    idle=re.search('IDLE (.*)',p.stderr)[1]
    print(m,k,arm,round(time.monotonic()-t,2),*med,idle,flush=True)
    out.append([k,arm,rows,idle,p.stderr])
    json.dump(out,open('/tmp/proof470'+m+'.json','w'))
```


### postgres.py

```python
import signal,subprocess as sp,time,statistics as st,sys,os,json,tempfile,re
signal.alarm(118)
for m in [sys.argv[1]]:
 out=[]
 for k in [sys.argv[2]]:
  for arm in k:
   exe='/tmp/store-'+('bench470prior29' if arm=='A' else 'close470dec29')
   with tempfile.TemporaryDirectory(dir='/tmp') as d:
    t=time.monotonic()
    p=sp.run([exe,'--ignored','--exact','concurrent_commits::close_cost::proof','--nocapture','--test-threads=1'],env=dict(os.environ,MODE=m,N=sys.argv[3],SCRATCH_PG='postgresql://postgres@127.0.0.1:5433/postgres',TMPDIR=d,LAYERFS_ROOT=d+'/root'),capture_output=True,text=True,timeout=110)
    if p.returncode: print(p.stdout[-500:],p.stderr[-1200:]);sys.exit(2)
    rows=[list(map(int,x.split())) for x in re.findall('ROW ([0-9 ]+)',p.stderr)]
    assert rows
    samples=rows[1:] or rows
    med=[st.median(c) for c in zip(*samples)]
    idle=re.search('IDLE (.*)',p.stderr)[1]
    print(m,k,arm,round(time.monotonic()-t,2),*med,idle,flush=True)
    out.append([k,arm,rows,idle,p.stderr])
    json.dump(out,open('/tmp/proof470'+k+m+'.json','w'))
```


### delay.py

```python
import asyncio as a
async def pipe(r,w,lag):
 loop=a.get_running_loop()
 try:
  while True:
   data=await r.read(65536)
   if not data:break
   if lag:loop.call_later(.010,w.write,data)
   else:w.write(data)
   await w.drain()
 except OSError:pass
 finally:
  if lag:await a.sleep(.011)
  w.close()
async def accept(r,w):
 u,v=await a.open_connection('127.0.0.1',5432)
 await a.gather(pipe(r,v,True),pipe(u,w,False))
async def main():
 s=await a.start_server(accept,'127.0.0.1',5433)
 await s.serve_forever()
a.run(main())
```


### pinned.py

```python
import signal,subprocess as sp,time,statistics as st,sys,os,json,tempfile,re
signal.alarm(118)
os.sched_setaffinity(0,range(8,16))
for m in [sys.argv[1]]:
 out=[]
 for k in [sys.argv[2]]:
  for arm in k:
   exe='/tmp/store-'+('bench470prior29' if arm=='A' else 'close470dec29')
   with tempfile.TemporaryDirectory(dir='/tmp') as d:
    t=time.monotonic()
    p=sp.run([exe,'--ignored','--exact','concurrent_commits::close_cost::proof','--nocapture','--test-threads=1'],env=dict(os.environ,MODE=m,N=sys.argv[3],SCRATCH_PG='postgresql://postgres@127.0.0.1:5433/postgres',TMPDIR=d,LAYERFS_ROOT=d+'/root'),capture_output=True,text=True,timeout=110)
    if p.returncode: print(p.stdout[-500:],p.stderr[-1200:]);sys.exit(2)
    rows=[list(map(int,x.split())) for x in re.findall('ROW ([0-9 ]+)',p.stderr)]
    assert rows
    samples=rows[1:] or rows
    med=[st.median(c) for c in zip(*samples)]
    idle=re.search('IDLE (.*)',p.stderr)[1]
    print(m,k,arm,round(time.monotonic()-t,2),*med,idle,flush=True)
    out.append([k,arm,rows,idle,p.stderr])
    json.dump(out,open('/tmp/bound470'+k+m+'.json','w'))
```


### summarize.py

```python
import glob,json,statistics as st,ast,math,re
for path in sorted(glob.glob('/tmp/proof470*.json')):
 a=json.load(open(path))
 for num,(k,arm,series,idle,log) in enumerate(a):
  rows=series[1:] or series
  commits=[int(t) for i,t in re.findall(r'ONE (\d+) (\d+)',log) if int(i)>0 or len(series)==1]
  result=[path.split('proof470')[1].split('.')[0],num,arm,len(rows),sum(r[4] for r in rows)]
  for z in ([r[1] for r in rows],[r[2] for r in rows],commits or [0],[r[3] for r in rows],[r[5] for r in rows],[r[6] for r in rows],[r[7] for r in rows]):
   result.extend([st.median(z),sorted(z)[math.ceil(len(z)*.95)-1]])
  result.extend(ast.literal_eval(idle))
  result.extend(rows[-1][12:14])
  result.append(round(1e6*(len(commits) or len(rows))/sum(r[2] for r in rows),2))
  print(','.join(map(str,result)))
```


### summarize-pg.py

```python
import glob,json,statistics as st,ast,math,re
for path in sorted(glob.glob('/tmp/proof470*.json')):
 a=json.load(open(path))
 for num,(k,arm,series,idle,log) in enumerate(a):
  rows=series[1:] or series
  commits=[int(t) for i,t in re.findall(r'ONE (\d+) (\d+)',log) if int(i)>0 or len(series)==1]
  result=[path.split('proof470')[1].split('.')[0][6:],num+(6 if k=='ABBAAB' else 0),arm,len(rows),sum(r[4] for r in rows)]
  for z in ([r[1] for r in rows],[r[2] for r in rows],commits or [0],[r[3] for r in rows],[r[5] for r in rows],[r[6] for r in rows],[r[7] for r in rows]):
   result.extend([st.median(z),sorted(z)[math.ceil(len(z)*.95)-1]])
  result.extend(ast.literal_eval(idle))
  result.extend(rows[-1][12:14])
  result.append(round(1e6*(len(commits) or len(rows))/sum(r[2] for r in rows),2))
  print(','.join(map(str,result)))
```
