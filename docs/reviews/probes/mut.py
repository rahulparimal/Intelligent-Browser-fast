import subprocess,re,sys
A='crates/ibos-agent/src/agent.rs';P='crates/ibos-cdp/src/page.rs';V='crates/ibos-vault/src/lib.rs';L='crates/ibos-vault/src/loose.rs';R='crates/ibos-retrieval/src/lib.rs';O='crates/ibos-ctx/src/observe.rs';E='crates/ibos-ctx/src/engine.rs'
ag=['ibos-agent'];
OUT=(A,'let text = self.redact(&text, &used_labels);','let text = text;')
ALL=(A,'log.outcome = self.redact_all(&outcome).chars()','log.outcome = outcome.chars()')
AUD=(A,'self.guard.audit(step, &walk(entry, &|s| self.redact_all(s)));','self.guard.audit(step, &walk(entry, &|s| s.to_owned()));')
DEN=(A,'''                    let reason = self.redact(&reason, &used_labels);
                    self.audit(n''','''                    self.audit(n''')
PRE=(A,'''                            let reason = self.redact(&reason, &used_labels);
                            self.audit(n''','''                            self.audit(n''')
AC1=(A,'                    redact_across(&v, &mut dist.snapshot);\n','')
AC2=(A,'''        if let Some(r) = self.redactor_for(used) {
            redact_across(&r, &mut full.snapshot);
        }
''','')
M=[
('C45/C12 step redaction only',[OUT],ag),('C45 final redact_all only',[ALL],ag),('C45 both step+final',[OUT,ALL],ag),('C45 step+final+audit',[OUT,ALL,AUD],ag),
('C47 deny reason only',[DEN],ag),('C47 deny+final',[DEN,ALL],ag),('C47 deny+final+audit',[DEN,ALL,AUD],ag),('C47 audit walk off',[AUD],ag),('C47 prepare-error reason',[PRE],ag),('C47 prepare-error+final+audit',[PRE,ALL,AUD],ag),
('C47 fatal error text',[(A,'StopReason::BrowserError(self.redact(&e.to_string(), &used_labels))','StopReason::BrowserError(e.to_string())')],ag),
('C47 lookup_full name',[(A,'.map(|(_, e)| self.redact(&format!("{} {}", e.role, e.text), used))','.map(|(_, e)| format!("{} {}", e.role, e.text))')],ag),
('C48 distiller hook off',[(A,'DistillOptions { redact, ..base.clone() }','{ let _ = redact; base.clone() }')],ag),
('C49/C50 loose matching off in the page redactor',[(V,'Redactor { steps, loose: chosen_keys(self, also) }','Redactor { steps, loose: Vec::new() }')],ag+['ibos-vault']),
('C50 redact_across off for the page',[AC1],ag),('C50 redact_across off for more and lookup',[AC2],ag),
('C51 date forms off',[(L,'''    for (y, m, d) in parse_date(value) {''','''    for (y, m, d) in parse_date("") { let _ = value;''')],ag),
('C51 base64 forms off',[(V,'    v.extend(loose::base64_forms(value));\n','')],ag),
('C52 history rewrite off (log restart kept)',[(E,'self.history.map_text(f);','let _ = f;')],ag+['ibos-ctx']),
('C52 log restart off (history rewrite kept)',[(E,'''        self.history.map_text(f);
        self.restart_log = true;''','''        self.history.map_text(f);''')],ag+['ibos-ctx']),
('C53 task text not redacted',[(A,'let task = redacted_task.as_str();','let task = typed; let _ = &redacted_task;')],ag),
('C53 direct-open description not redacted',[(A,'let description = self.redact_all(&action.describe());','let description = action.describe();')],ag),
('note of more not redacted',[(A,'*n = self.redact(n, &used_labels);','let _ = &n;')],ag),
('action text not redacted',[(A,'log.action = self.redact_all(&action.describe());','log.action = action.describe();')],ag),
('C54 access check in passages off',[(R,'WHERE c.rowid IN ({marks}) AND {vis}','WHERE c.rowid IN ({marks}) AND (1 OR {vis})')],['ibos-retrieval','ibos-server']),
('C54 current_vectors off',[(R,'Some(ids) => Some(self.current_vectors(&ids)?)','Some(ids) => Some(ids)')],['ibos-retrieval','ibos-server']),
('C54 both off',[(R,'WHERE c.rowid IN ({marks}) AND {vis}','WHERE c.rowid IN ({marks}) AND (1 OR {vis})'),(R,'Some(ids) => Some(self.current_vectors(&ids)?)','Some(ids) => Some(ids)')],['ibos-retrieval','ibos-server']),
('C55 check before sending off',[(R,'still_valid(&db, batch.iter().map(|t| (t.0, t.1, t.3.as_slice())), !emb.is_local())?','still_valid(&db, batch.iter().map(|t| (t.0, t.1, t.3.as_slice())), false)?')],['ibos-retrieval']),
('C55 check before storing off',[(R,'still_valid(&tx, copies.iter().chain(&fresh).map(|r| (r.0, r.1, r.2.as_slice())), !emb.is_local())?','still_valid(&tx, copies.iter().chain(&fresh).map(|r| (r.0, r.1, r.2.as_slice())), false)?')],['ibos-retrieval']),
('C55 drop at the end off',[(R,'            stats.removed += drop_confidential_vectors(&db)?;\n','')],['ibos-retrieval']),
('C46 hit test off',[(P,'if verdict != "ok" {\n                covered','if false && verdict != "ok" {\n                covered')],ag+['ibos-cdp']),
('C46 queued name not judged',[(A,'if !e.contains(now.as_str()) {','if false && !e.contains(now.as_str()) {')],ag),
('C63 context ignored',[(P,'let context = self.call_on(backend_id, WHERE, json!([])).await.unwrap_or_default();','let context = String::new(); let _ = WHERE;')],ag+['ibos-cdp']),
('C64 dialog does not end batch',[(A,'                        dialog_shown = true;','                        dialog_shown = false;')],ag),
('C66 type does not settle',[(A,'                self.settle().await; // a suggestion list that arrives by fetch\n','')],ag),
('C67 begin_action off',[(P,'.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = now;','.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = { let _ = now; std::collections::HashSet::new() };')],ag+['ibos-cdp']),
('X47 name, more list, refusal, final, audit all off',[DEN,ALL,AUD,OUT,AC2,(A,'.map(|(_, e)| self.redact(&format!("{} {}", e.role, e.text), used))','.map(|(_, e)| format!("{} {}", e.role, e.text))'),(A,'*n = self.redact(n, &used_labels);','let _ = &n;')],ag),
('X47 plus distiller hook off',[DEN,ALL,AUD,OUT,AC2,(A,'.map(|(_, e)| self.redact(&format!("{} {}", e.role, e.text), used))','.map(|(_, e)| format!("{} {}", e.role, e.text))'),(A,'*n = self.redact(n, &used_labels);','let _ = &n;'),(A,'DistillOptions { redact, ..base.clone() }','{ let _ = redact; base.clone() }')],ag),
('X51 base64 again',[(V,'    v.extend(loose::base64_forms(value));\n','')],ag),
('XC56 same target not required',[(O,'Some(a) => same = a.target != 0 && a.target == next.target,','Some(_) => {}')],ag+['ibos-ctx','ibos-dom']),
('XC57 relied_on ignored',[(O,'|| withheld(&r.text) || relied_on[k]','|| withheld(&r.text)'),(O,'.filter(|&j| j != k && !shortened[j] &&','.filter(|&j| j != k &&')],ag+['ibos-ctx']),
('XC62 imitation not quoted',[(O,'} else if imitates_the_view(&r.text) {','} else if false && imitates_the_view(&r.text) {')],ag+['ibos-ctx']),
('XC65 disabled not compared',[(P,'Ok(Some(NodeIdentity { role, name, disabled, context }))','Ok(Some(NodeIdentity { role, name, disabled: { let _ = disabled; false }, context }))')],ag+['ibos-cdp']),
('XC66 go does not settle',[(A,'''        // a page that loads its content by fetch once the document is complete
        self.settle().await;
''','')],ag),
('XC67 navigation does not clear requests',[(P,'''                            lock().clear();
                        } else if''','''                        } else if''')],ag+['ibos-cdp']),
('XC68 cap not applied to calls',[(P,'tokio::time::timeout(left(), self.evaluate(js)).await','{ let _ = left(); tokio::time::timeout(Duration::from_secs(60), self.evaluate(js)).await }')],ag+['ibos-cdp']),
('XC79 expiry',[('crates/ibos-search/src/cache.rs','        g.map.retain(|_, e| e.at.elapsed() < max_age);\n','        let _ = max_age;\n')],['ibos-search']),
('XC61 iframe line off',[('crates/ibos-dom/src/distill.rs','&& n.role() == "Iframe"','&& n.role() == "IframeX"')],ag+['ibos-dom']),
('C73 cut ignored',[(E,'            || log.cut\n            || cut\n','')],['ibos-ctx']),
]
sel=sys.argv[1:] 
for name,eds,crates in M:
    if sel and not any(name.startswith(s) for s in sel): continue
    subprocess.run(['git','checkout','-q','crates']); bad=False
    for f,a,b in eds:
        s=open(f).read(); c=s.count(a)
        if c==0: print('NOAPPLY',name,f,a[:60]); bad=True; break
        open(f,'w').write(s.replace(a,b))
    if bad: continue
    cmd=['cargo','test','--no-fail-fast','--lib','--tests']+sum([['-p',c] for c in crates],[])
    r=subprocess.run(cmd,capture_output=True,text=True); out=r.stdout+r.stderr
    if 'could not compile' in out: print('NOCOMPILE',name,re.findall(r'error.*',out)[:3]); continue
    f=sorted(set(re.findall(r'^test (\S+) \.\.\. FAILED',out,re.M)))
    n=sum(int(x) for x in re.findall(r'(\d+) passed',out))
    print(('caught  ' if f else 'SURVIVED'),name,'|',n,'passed |',', '.join(f)[:260],flush=True)
subprocess.run(['git','checkout','-q','crates'])
