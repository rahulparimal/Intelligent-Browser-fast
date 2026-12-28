"""Round 7 (critic): take each fix of C137-C151 and each routing rule out, in a CLONE of the repository, and see which test fails.
    cd <clone>; INTELLI_NO_SANDBOX=1 python3 mut7.py [name prefix ...]     (it runs `git checkout crates training`: never in a working copy)"""
import re, subprocess, sys
A='crates/ibos-agent/src/agent.rs';P='crates/ibos-cdp/src/page.rs';D='crates/ibos-agent/src/redact.rs';RO='crates/ibos-agent/src/routing.rs'
PR='crates/ibos-cli/src/provider.rs';B='crates/ibos-cli/src/browse.rs';O='crates/ibos-llm/src/openai.rs';L='crates/ibos-llm/src/route.rs';V='crates/ibos-vault/src/lib.rs';U='crates/ibos-model/src/runner.rs'
r6=['-p','ibos-agent','--test','round6']; r65=r6+['--test','round5']; rt=['-p','ibos-agent','--lib','--test','routing']; cli=['-p','ibos-cli','--bins','--test','confidential']; llm=['-p','ibos-llm']
def refresh(nth):  # the nth call of refresh_vault in the run does nothing
    def f(s):
        parts=s.split('if let Err(why) = self.refresh_vault() {'); assert len(parts)==4
        out=parts[0]
        for i,x in enumerate(parts[1:]): out+=('if let Err(why) = Ok::<(), StopReason>(()) {' if i==nth else 'if let Err(why) = self.refresh_vault() {')+x
        return out
    return f
M=[
('BASE',[],['--workspace']),
('C137a exact row not compared',[(P,'if self.listed || now.listed {','if false && (self.listed || now.listed) {')],r65),
('C137b every drift is harmless',[(P,'        if !(clocks || again) {\n            return false;\n        }','        if true {\n            return true;\n        }')],r65),
('C137c a changed name is let through',[(A,'Sameness::Renamed => Err(refuse("it has another name now")),','Sameness::Renamed => Ok(Some(format!("{} {}", now.role, now.name))),')],r65),
('C137d not checked again after the approval',[(A,'if checked.elapsed() > RECHECK_AFTER','if false && checked.elapsed() > RECHECK_AFTER')],r65),
('C138a no look at the file before the prompt',[(A,refresh(0),None)],r6),
('C138b no look right before it is sent',[(A,refresh(1),None)],r6),
('C138c no look when the reply is there',[(A,refresh(2),None)],r6),
('C138 none of the three',[(V,'        if disk == self.disk {\n            return Ok(false);','        if true || disk == self.disk {\n            return Ok(false);')],r6+['-p','ibos-vault','--lib']),
('C139a Ollama cloud names allowed',[(PR,'&& (model.ends_with("-cloud") || model.ends_with(":cloud"))','&& false && (model.ends_with("-cloud") || model.ends_with(":cloud"))')],cli),
('C139b relay marks ignored',[(O,'        match relay_mark(resp.headers()) {','        match relay_mark(resp.headers()).filter(|_| false) {')],cli+llm),
('C148a server key not given',[(U,'        "--api-key-file".into(),','        "--api-key-fil".into(),')],['-p','ibos-model']),
('C148b slots page on',[(U,'        "--no-slots".into(),\n','')],['-p','ibos-model']),
('C148c LLAMA_API_KEY kept',[(U,'k == "LLAMA_API_KEY"','k == "LLAMA_API_KEY_"')],['-p','ibos-model']),
('C149 dialogs not searched together',[(D,'let found = r.easier_to_put_together(told.iter().map(String::as_str), []);','let found = false && r.easier_to_put_together(told.iter().map(String::as_str), []);')],r6),
('C151 count without pending changes',[(P,'q.count()','q.n'),(P,'window.__ibosQuiet.count()','window.__ibosQuiet.n')],r6),
('R1 log not restarted on a model change',[(A,'if last_model.as_ref().is_some_and(|m| *m != model) {','if false && last_model.as_ref().is_some_and(|m| *m != model) {')],rt+['--test','e2e']),
('R2 an invalid reply is no failure',[(A,'                        invalid += 1;\n                        fails += 1;','                        invalid += 1;')],rt),
('R3 a refused target is no failure',[(A,'fails = if step_failed || was_refused ||','fails = if step_failed ||')],rt),
('R4 the last batch is not a signal',[(A,'last_batched = !pending.is_empty();','last_batched = false;')],rt),
('R5 the rule for elements reads 0',[(A,'elements: dist.snapshot.elems.len(),','elements: 0,')],rt),
('R6 usage always under the first model',[(A,'ctx.record_usage_for(&req.model, resp.usage);','ctx.record_usage_for(&self.cfg.model, resp.usage);')],rt),
('R7 routing allowed for confidential (second guard)',[(PR,'    if confidential {\n        bail!(\n            "--confidential: model routing','    if false && confidential {\n        bail!(\n            "--confidential: model routing')],cli),
('R8 confidential_allows not called',[(B,'        crate::provider::confidential_allows(spec, a.base_url.as_deref())?;\n','')],cli),
('R9 effort sent to every model',[(O,'let mut with_effort = req.effort.is_some() && reasoning;','let mut with_effort = req.effort.is_some();'),(O,'        } else {\n            json!({"model": req.model, "messages": messages, "max_tokens": req.max_tokens, "temperature": req.temperature})','        } else if let Some(e) = req.effort {\n            json!({"model": req.model, "messages": messages, "max_tokens": req.max_tokens, "reasoning_effort": e.as_str()})\n        } else {\n            json!({"model": req.model, "messages": messages, "max_tokens": req.max_tokens, "temperature": req.temperature})')],llm),
('R10 CLI: --plan does nothing',[(B,'plan_first: a.plan,','plan_first: false,')],cli+['--test','browser_cli']),
('R11 CLI: the table is not given to the agent',[(B,'        routing: table\n','        routing: None::<ibos_llm::route::RoutingTable>\n')],cli+['--test','browser_cli']),
]
if __name__=='__main__':
    sel=sys.argv[1:]
    for name,eds,what in M:
        if (sel and not any(name.startswith(s) for s in sel)) or (not sel and name=='BASE'): continue
        subprocess.run(['git','checkout','-q','crates']); bad=False
        for f,a,b in eds:
            s=open(f).read()
            if callable(a): n=a(s)
            elif a not in s: print('NOAPPLY',name,f,a[:70],flush=True); bad=True; break
            else: n=s.replace(a,b)
            open(f,'w').write(n)
        if bad: continue
        r=subprocess.run(['cargo','test','--offline','--no-fail-fast']+what,capture_output=True,text=True); out=r.stdout+r.stderr
        if 'could not compile' in out: print('NOCOMPILE',name,re.findall(r'^error.*',out,re.M)[:4],flush=True); continue
        f=sorted(set(re.findall(r'^test (\S+) \.\.\. FAILED',out,re.M))); n=sum(int(x) for x in re.findall(r'(\d+) passed',out))
        print(('caught  ' if f else 'SURVIVED'),name,'|',n,'passed |',', '.join(f)[:400],flush=True)
    subprocess.run(['git','checkout','-q','crates'])
