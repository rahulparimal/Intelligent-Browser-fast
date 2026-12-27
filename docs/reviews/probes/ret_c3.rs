#![allow(warnings)]
// Regression tests for the second critic round (C54, C55): vectors left over from a deleted passage, and a document that becomes
// confidential while its vectors are being made.


use std::path::Path;
use std::sync::{Arc, Mutex};

use ibos_mem::MemoryBudget;
use ibos_retrieval::{EmbedError, Embedder, Mode, Query, Retriever};
use ibos_search::{IndexOptions, LiteStore, sensitivity::Sensitivity};

type Hook = Arc<Mutex<Option<Box<dyn FnOnce() + Send>>>>;

/// An embedder that records every text it is given. `hook` runs once, during the first call (to change things mid-sync).
#[derive(Clone)]
struct E {
    local: bool,
    seen: Arc<Mutex<Vec<String>>>,
    hook: Hook,
}

impl std::fmt::Debug for E {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("E")
    }
}

impl E {
    fn new(local: bool) -> Self {
        Self { local, seen: Arc::default(), hook: Arc::default() }
    }
}

impl Embedder for E {
    fn id(&self) -> String {
        "m".into()
    }
    fn dim(&self) -> usize {
        4
    }
    fn is_local(&self) -> bool {
        self.local
    }
    fn embed(&self, t: &[&str]) -> Result<Vec<Vec<f32>>, EmbedError> {
        self.seen.lock().unwrap().extend(t.iter().map(|x| (*x).to_string()));
        let hook = self.hook.lock().unwrap().take();
        if let Some(h) = hook {
            h();
        }
        Ok(t.iter().map(|_| vec![1.0, 0.5, 0.5, 0.25]).collect())
    }
}

fn open(d: &Path, e: &E) -> (LiteStore, Retriever) {
    let s = LiteStore::open(Some(&d.join("i.db")), None).unwrap();
    let r = Retriever::open(&s, Some(Arc::new(e.clone())), MemoryBudget::new(1 << 24, 1 << 26)).unwrap();
    (s, r)
}

fn q(t: &str, mode: Mode) -> Query {
    let mut q = Query::new(t);
    q.mode = mode;
    q
}


#[derive(Clone)] struct M{id:&'static str,axis:usize,fail:Arc<Mutex<bool>>}
impl std::fmt::Debug for M{fn fmt(&self,f:&mut std::fmt::Formatter<'_>)->std::fmt::Result{f.write_str("M")}}
impl Embedder for M{fn id(&self)->String{self.id.into()} fn dim(&self)->usize{4} fn is_local(&self)->bool{true}
 fn embed(&self,t:&[&str])->Result<Vec<Vec<f32>>,EmbedError>{ if *self.fail.lock().unwrap(){return Err(EmbedError::Request("down".into()))}
  // model A: "cat"->axis0,"dog"->axis1 ; model B swaps the axes
  Ok(t.iter().map(|x|{let mut v=vec![0.01;4]; if x.contains("cat"){v[self.axis]=1.0} if x.contains("dog"){v[1-self.axis]=1.0} v}).collect())}}
#[test] fn swap(){
 let t=tempfile::tempdir().unwrap(); let docs=t.path().join("docs"); std::fs::create_dir_all(&docs).unwrap();
 std::fs::write(docs.join("c.txt"),"the cat sleeps on the warm red sofa all day").unwrap(); std::fs::write(docs.join("d.txt"),"the dog barks at the postman every morning").unwrap();
 let s=LiteStore::open(Some(&t.path().join("i.db")),None).unwrap(); s.index_path(&docs,IndexOptions::default(),None).unwrap();
 let a=M{id:"A",axis:0,fail:Arc::default()}; let b=M{id:"B",axis:1,fail:Arc::default()};
 let mk=|m:&M|Retriever::open(&s,Some(Arc::new(m.clone())),MemoryBudget::new(1<<24,1<<26)).unwrap();
 let ra=mk(&a); ra.sync_vectors(None).unwrap();
 println!("A dense cat -> {:?}",ra.search(&q("cat",Mode::Dense)).unwrap().passages.iter().map(|p|p.text.clone()).collect::<Vec<_>>());
 let rb=mk(&b); let o=rb.search(&q("cat",Mode::Dense).rerank(false)).unwrap();
 println!("B (never synced) dense cat -> {:?} notes {:?}",o.passages.iter().map(|p|p.text.clone()).collect::<Vec<_>>(),o.notes);
 *b.fail.lock().unwrap()=true; println!("B sync fails: {:?}",rb.sync_vectors(None).is_err()); *b.fail.lock().unwrap()=false;
 let o=rb.search(&q("cat",Mode::Dense).rerank(false)).unwrap(); println!("after failed swap: B -> {:?} notes {:?} count {}",o.passages.len(),o.notes,rb.vector_count().unwrap());
 let o=ra.search(&q("cat",Mode::Hybrid)).unwrap(); println!("A -> {} {:?} {:?}",o.passages.len(),o.mode_used,o.notes);
}
#[test] fn concurrent(){
 let t=tempfile::tempdir().unwrap(); let docs=t.path().join("docs"); many_docs(&docs);
 let e=E::new(true); let (s,r)=open(t.path(),&e); s.index_path(&docs,IndexOptions::default(),None).unwrap(); r.sync_vectors(None).unwrap();
 let root=docs.canonicalize().unwrap(); let sec=root.join("d0599.txt").to_string_lossy().into_owned();
 let (r,s)=(Arc::new(r),Arc::new(s)); let stop=Arc::new(std::sync::atomic::AtomicBool::new(false));
 r.set_acl(&sec,&["hr"]).unwrap();
 let mut hs=vec![];
 for k in 0..2 { let (r,stop)=(r.clone(),stop.clone()); hs.push(std::thread::spawn(move||{let mut n=0;let mut leak=0;let mut miss=0;let mut err=0;
   while !stop.load(std::sync::atomic::Ordering::Relaxed){ for m in [Mode::Dense,Mode::Hybrid,Mode::Lexical]{ let mut qq=q("CANARYSECRET merger",m); let hr=(n%2==0)==(k==0); if hr{qq=qq.principals(["hr"])} match r.search(&qq){Ok(o)=>{let has=o.passages.iter().any(|p|p.text.contains("CANARYSECRET")); if has&&!hr{leak+=1} if !has&&hr&&m!=Mode::Dense{miss+=1}},Err(e)=>{err+=1; if err==1{println!("{e}")}}} n+=1;}} (n,leak,miss,err)}));}
 let t0=std::time::Instant::now(); let mut i=0;
 while t0.elapsed().as_secs()<12 { i+=1; std::fs::write(docs.join(format!("d{:04}.txt",i%600%599)),format!("changed {i}")).unwrap(); if i%3==0{let _=std::fs::remove_file(docs.join(format!("d{:04}.txt",(i*7)%599)));} std::fs::write(docs.join("d0599.txt"),format!("CANARYSECRET merger v{i}")).unwrap(); s.index_path(&docs,IndexOptions::default(),None).unwrap(); r.sync_vectors(None).unwrap(); }
 stop.store(true,std::sync::atomic::Ordering::Relaxed); for h in hs{println!("rounds {i} (searches, leaks, misses, errors) = {:?}",h.join().unwrap());}
}
fn many_docs(docs: &Path) {
    std::fs::create_dir_all(docs).unwrap();
    for i in 0..600 {
        std::fs::write(
            docs.join(format!("d{i:04}.txt")),
            format!("ordinary document number {i} {}", if i == 599 { "CANARYSECRET merger" } else { "" }),
        )
        .unwrap();
    }
}

