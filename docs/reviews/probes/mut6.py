"""Round 6 (critic): take each fix of C117-C135 out, in a CLONE of the repository, and see which test fails.
    cd <clone>; INTELLI_NO_SANDBOX=1 python3 mut6.py [name prefix ...]     (it runs `git checkout crates`: never in a working copy)"""
import re, subprocess, sys
A='crates/ibos-agent/src/agent.rs';P='crates/ibos-cdp/src/page.rs';V='crates/ibos-vault/src/lib.rs';W='crates/ibos-vault/src/pieces.rs'
O='crates/ibos-ctx/src/observe.rs';E='crates/ibos-ctx/src/engine.rs';H='crates/ibos-ctx/src/history.rs';N='crates/ibos-agent/examples/perf/names.rs'
R='crates/ibos-model/src/route.rs';I='crates/ibos-model/src/install.rs';C='crates/ibos-cli/src/browse.rs';PR='crates/ibos-cli/src/provider.rs';U='crates/ibos-model/src/runner.rs'
ag=['ibos-agent']; md=['ibos-model','ibos-cli']
M=[
('BASE nothing changed',[],ag+['ibos-ctx','ibos-vault']+md),
('C117 lists from more not watched',[(A,'let stale = unwatched_list\n','let stale = false && unwatched_list\n'),(A,'                    if stale {','                    if stale && false {')],ag),
('C128a only the latest list watched',[(A,'                for h in note_handles.iter().filter(|_| log_on) {','                if !note_handles.is_empty() { listed_by_more.clear(); }\n                for h in note_handles.iter().filter(|_| log_on) {')],ag),
('C128b unrecorded list stays',[(A,'                        None => unwatched_list = true,','                        None => {}')],ag),
('C128c list from the old page',[(A,'now.as_ref().unwrap_or(obs),','{ let _ = &now; obs },')],ag),
('C118/C129a target without a record runs',[(A,'(None, Some(_)) if needs_record(action, shown) => Err','(None, Some(_)) if false && needs_record(action, shown) => Err')],ag),
('C129b took_the_place_of off',[(P,'        if other.role != then.role {','        if true || other.role != then.role {')],ag),
('C129c record not checked against the prompt',[(A,'if baseline.get(&h).is_some_and(|i| !told.agrees(h, i)) && doubted.insert(h) {','if false && baseline.get(&h).is_some_and(|i| !told.agrees(h, i)) && doubted.insert(h) {')],ag),
('C119 history and log not rewritten',[(A,'                ctx.redact_history(&|t| self.redact(Layer::History, t, &used_labels));\n','')],ag),
('C120/C133 a run does not end at plain text',[(O,'let len = seen[at..].iter().take_while(|s| **s).count();','let len = { let mut k = 0; let mut last = 0; while at + k < rows.len() && (seen[at + k] || rows[at + k].key.is_none()) { k += 1; if seen[at + k - 1] { last = k; } } last };')],ag+['ibos-ctx']),
('C120 a run never ends',[(O,'let len = seen[at..].iter().take_while(|s| **s).count();','let len = seen.iter().rposition(|s| *s).map_or(0, |l| (l + 1).saturating_sub(at));')],ag+['ibos-ctx']),
('C121+C130 no joint check',[(A,'copy != j.shown\n','false && copy != j.shown\n'),(A,'|| r.easier_to_put_together(j.grown.iter().copied(), j.restarted.iter().copied())','|| (false && r.easier_to_put_together(j.grown.iter().copied(), j.restarted.iter().copied()))')],ag),
('C130 search with other lines off',[(A,'|| r.easier_to_put_together(j.grown.iter().copied(), j.restarted.iter().copied())','|| (false && r.easier_to_put_together(j.grown.iter().copied(), j.restarted.iter().copied()))')],ag),
('C130b overlapping places skipped (f0b989d)',[(W,"value.char_indices().map(|(i, _)| i).filter(|&i| value[i..].starts_with(word.as_str()))","value.match_indices(word.as_str()).map(|(i, _)| i)")],['ibos-vault']),
('C122a history lines keep line breaks',[(H,'text.split_whitespace().collect::<Vec<_>>().join(" ")','text.to_owned()')],ag+['ibos-ctx']),
('C122b dialog text keeps line breaks',[(A,'one_line(&m)','{ let _ = one_line(&m); m }')],ag),
('C131a task not cleaned again',[(A,'                task = self.red.for_prompt(Layer::Task, typed, &std::collections::HashSet::new(), None);\n                ctx','                ctx')],ag),
('C131b prompt in the making is sent',[(A,'                if vault_edits() != seen_edits {\n                    note = kept_note;','                if false && vault_edits() != seen_edits {\n                    note = kept_note;')],ag),
('C132 old values forgotten',[(V,'            self.retired.push((label.to_owned(), old));','            let _ = old;')],ag+['ibos-vault']),
('C123 only the verb compared',[(N,'Some(format!("{verb} {}", line_of(page, h).unwrap_or_else(|| "?".into())))','{ let _ = line_of(page, h); Some(verb.to_owned()) }')],ag),
('C135 only role and name compared',[(N,'Some(format!("{} (no. {nth}, after: {})", lines[at].1, before.join(" / ")))','{ let _ = (nth, before); Some(lines[at].1.clone()) }')],ag),
('M1 confidential falls back to hosted in Router',[(R,'Sensitivity::Confidential => self.local.clone().ok_or(RouteError::NoLocalModel)','Sensitivity::Confidential => self.local.clone().or_else(|| self.hosted.clone()).ok_or(RouteError::NoLocalModel)')],md),
('M2 confidential_allows not called',[(C,'        crate::provider::confidential_allows(spec, a.base_url.as_deref())?;\n','')],md),
('M3 confidential without a model resolves by key',[(C,'if spec == Some("local") || (a.confidential && spec.is_none()) {','if spec == Some("local") {')],md),
('M4 checksum mismatch accepted',[(I,'if !actual.eq_ignore_ascii_case(&entry.sha256) {\n            let _ = fs','if false {\n            let _ = fs')],md),
('M5 consent ignored',[(I,'if consent != Consent::Given {','if false && consent != Consent::Given {')],md),
('M6 unsafe id or file name installed',[(I,'''        if !entry.id_is_safe() {
            return Err(ModelError::Unknown(entry.id.clone()));
        }
        if !entry.is_pinned()''','''        if !entry.is_pinned()''')],md),
('M7 redirect to plain http followed',[(I,'if attempt.previous().len() >= 5 || !allowed_url(attempt.url().as_str()) {','if attempt.previous().len() >= 5 {')],md),
('M8 server environment not cleaned',[(U,'if should_scrub(&k.to_string_lossy()) {','if false && should_scrub(&k.to_string_lossy()) {')],md),
('M9 a model changed on disk is run',[('crates/ibos-cli/src/model.rs','    inst.verify(e).context("the installed model no longer matches its checksum; remove it and install again")?;\n','')],md),
('M10 loopback rules off (proxy, redirect)',[('crates/ibos-llm/src/net.rs','builder.no_proxy().resolve(','builder.resolve('),('crates/ibos-llm/src/net.rs','builder.redirect(reqwest::redirect::Policy::none())','builder')],['ibos-llm']+md),
]
if __name__=='__main__':
    sel=sys.argv[1:]
    for name,eds,crates in M:
        if sel and not any(name.startswith(s) for s in sel): continue
        subprocess.run(['git','checkout','-q','crates']); bad=False
        for f,a,b in eds:
            s=open(f).read()
            if s.count(a)==0: print('NOAPPLY',name,f,a[:70]); bad=True; break
            open(f,'w').write(s.replace(a,b))
        if bad: continue
        out=''
        for c in crates:   # of ibos-agent only the regression tests of rounds 4 and 5
            what=['--test','c4','--test','round5'] if c=='ibos-agent' else ['--bins','--tests'] if c=='ibos-cli' else [] if c=='ibos-model' else ['--lib','--tests']
            r=subprocess.run(['cargo','test','--offline','--no-fail-fast','-p',c]+what,capture_output=True,text=True); out+=r.stdout+r.stderr
        if 'could not compile' in out: print('NOCOMPILE',name,re.findall(r'error.*',out)[:4],flush=True); continue
        f=sorted(set(re.findall(r'^test (\S+) \.\.\. FAILED',out,re.M)))
        n=sum(int(x) for x in re.findall(r'(\d+) passed',out))
        print(('caught  ' if f else 'SURVIVED'),name,'|',n,'passed |',', '.join(f)[:400],flush=True)
    subprocess.run(['git','checkout','-q','crates'])
