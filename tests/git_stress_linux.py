import subprocess as sp, os, sys, time, threading, collections, json
label, binp, secs, pause, port, W = sys.argv[1], sys.argv[2], float(sys.argv[3]), float(sys.argv[4]), sys.argv[5], sys.argv[6]
P=W+'/proj'; H,G,M=W+'/hh',W+'/gh',W+'/mnt'; os.makedirs(P)
ENV=dict(os.environ, GIT_CONFIG_NOSYSTEM='1', GIT_CONFIG_GLOBAL='/dev/null', LC_ALL='C', NO_COLOR='1', GIT_OPTIONAL_LOCKS='0')
def git(d,*a):
    c=['git','-C',d,'-c','user.name=t','-c','user.email=t@t','-c','safe.directory=*',*a]
    p=sp.Popen(c,env=ENV,stdout=sp.PIPE,stderr=sp.PIPE,text=True); o,e=p.communicate(); r=sp.CompletedProcess(c,p.returncode,o,e); r.pid=p.pid; return r
def ok(r):
    assert r.returncode==0,(r.args,r.stdout,r.stderr); return r
def proj(home,*a): return ok(sp.run([binp,*a],env=dict(ENV,PROJ_HOME=home),capture_output=True,text=True)).stdout.strip()
for i in range(4): open(f'{P}/f{i}.txt','w').write(f'file {i}\n')
ok(git(P,'init','-q','-b','main')); ok(git(P,'add','-A')); ok(git(P,'commit','-qm','base')); ok(git(P,'commit','-q','--allow-empty','-m','second'))
hk=proj(H,'key','show','--export'); gk=proj(G,'key','show','--export')
proj(H,'trust','add',gk,'--role','guest','--name','g'); proj(G,'trust','add',hk,'--role','host','--name','it-host')
lh,lg=open(W+'/h.log','w'),open(W+'/g.log','w')
ps=[sp.Popen([binp,'--no-tui','host',P,'--listen',f'127.0.0.1:{port}','--no-pair','--no-mdns'],env=dict(ENV,PROJ_HOME=H),stdout=lh,stderr=lh,stdin=sp.PIPE)]; time.sleep(2)
ps.append(sp.Popen([binp,'--no-tui','join',M,'--connect',f'127.0.0.1:{port}','--host','it-host'],env=dict(ENV,PROJ_HOME=G),stdout=lg,stderr=lg,stdin=sp.PIPE))
end=time.time()+40
while git(M,'rev-parse','HEAD~1').returncode or git(M,'status','--porcelain').returncode:
    if time.time()>end: print('no mount',open(W+'/g.log').read()[-800:]); [p.terminate() for p in ps]; sys.exit(1)
    time.sleep(.2)
order={git(P,'rev-parse','HEAD').stdout.strip():0}; top=[0]; made=collections.deque(maxlen=6); known=collections.deque(maxlen=6)
stop=threading.Event(); C=collections.Counter(); L=threading.Lock(); bad=[]; wins=[]
def miss(k,r):
    t=time.time(); n=0
    while git(M,*r.args[9:]).returncode and time.time()-t<20: n+=1
    with L: C[k]+=1; bad.append((k,(r.stderr or r.stdout).strip()[:90],n,round((time.time()-t)*1000)))
def head():
    while not stop.is_set():
        f=top[0]; r=git(M,'rev-parse','HEAD'); C['head']+=1
        if r.returncode: miss('HEAD_MISSING',r); continue
        i=order.get(r.stdout.strip(),f)
        if i<f: C['WENT_BACK']+=1
        with L: top[0]=max(top[0],i)
def branch():
    while not stop.is_set():
        for b in list(made):
            if b not in known and git(M,'rev-parse','--verify','-q',b).returncode==0: known.append(b)
        for b in list(known):
            r=git(M,'rev-parse','--verify',b); C['branch']+=1
            if r.returncode: miss('BRANCH_MISSING',r)
def listed():
    while not stop.is_set():
        must=set(known)|{'main'}; t0=time.time(); r=git(M,'for-each-ref','--format=%(refname:short)','refs/heads'); t1=time.time(); C['listed']+=1
        if r.returncode: miss('LIST_FAILED',r)
        elif not must<=set(r.stdout.split()): C['NOT_LISTED']+=1; wins.append((t0,t1,'list',str(must-set(r.stdout.split())),r.pid)); bad.append(('NOT_LISTED',str(must-set(r.stdout.split()))))
def objs():
    while not stop.is_set():
        for a in (['log','--oneline','-n','5'],['cat-file','-p','HEAD^{tree}'],['diff','--stat','HEAD~1','HEAD']):
            t0=time.time(); r=git(M,*a); t1=time.time(); C['objects']+=1
            if r.returncode: wins.append((t0,t1,a[0],r.stderr.strip()[:70],r.pid)); miss('OBJECT_FAILED',r)
T=[threading.Thread(target=f) for f in (head,branch,listed,objs,objs,objs)]; [t.start() for t in T]
end=time.time()+secs; n=1; lag=[]
while time.time()<end:
    open(f'{P}/f{n%4}.txt','w').write(f'rev {n}\n'); ok(git(P,'commit','-qam',f'n{n}')); order[git(P,'rev-parse','HEAD').stdout.strip()]=n
    ok(git(P,'branch',f'x{n}')); made.append(f'x{n}'); n+=1; time.sleep(pause)
    ok(git(P,'gc','-q','--prune=now') if n%5==0 else git(P,'pack-refs','--all'))
stop.set(); [t.join() for t in T]
t=time.time(); want=git(P,'rev-parse','HEAD').stdout
while git(M,'rev-parse','HEAD').stdout!=want and time.time()-t<30: pass
C['settle_ms']=round((time.time()-t)*1000)
if C['settle_ms']>5000:
    def rd(p):
        try: return open(p).read().strip()
        except OSError as e: return repr(e)
    for d,k in ((P,'host'),(M,'mac')):
        r=git(d,'rev-parse','HEAD'); pk=[l for l in rd(d+'/.git/packed-refs').splitlines() if l.endswith('/main')]
        print(k,'HEAD',r.stdout.strip()[:10],order.get(r.stdout.strip()),r.stderr[:60],'| loose',rd(d+'/.git/refs/heads/main')[:60],'| packed',pk,'| ls',sorted(os.listdir(d+'/.git/refs/heads'))[:4])
    print('guest log:',''.join(open(W+'/g.log').read().splitlines(True)[-3:])[-500:])

def files(d): return sorted(os.path.join(r,f)[len(d):] for r,_,fs in os.walk(d+'/.git/objects') for f in fs)
t=time.time()
while files(M)!=files(P) and time.time()-t<30: time.sleep(.05)
if files(M)!=files(P):
    m,h=set(files(M)),set(files(P)); only=sorted(m-h); lack=sorted(h-m)
    print('only on the mac',len(only),only[:3],'| missing on the mac',len(lack),lack[:3])
    for f in only[:3]+lack[:2]:
        def st(d):
            try: x=os.stat(d+f); return ('ok',x.st_size,oct(x.st_mode))
            except OSError as e: return e.strerror
        def op(d):
            try: return len(open(d+f,'rb').read())
            except OSError as e: return e.strerror
        print('  ',f[-30:],'mac stat',st(M),'open',op(M),'| host',st(P))
    dirs=[d for d in sorted({os.path.dirname(f) for f in only})][:2]
    for d in dirs: print('  dir',d,'host exists',os.path.isdir(P+d),'mac ls',len(os.listdir(M+d)))
C['same_files_ms']=round((time.time()-t)*1000) if files(M)==files(P) else -1
f=git(M,'fsck','--full'); C['fsck_ok']=int(f.returncode==0)
print(json.dumps(dict(label=label,commits=n,**C))); seen=collections.Counter()
for b in bad:
    seen[b[0]]+=1
    if seen[b[0]]<=3: print('  ',b)
if f.returncode: print('  fsck',(f.stdout+f.stderr)[:200])
for p in reversed(ps): p.terminate()
for p in reversed(ps): p.wait(20)

import re
L=[(int(m[1]),m[2]) for m in re.finditer(r'DBGT (\d{13}) ([^\n\r]*)',open(W+'/g.log',errors='replace').read())]
for t0,t1,c,e,pid in wins[:2]:
    print('--',pid,c,e.replace(chr(10),' '),'took',round((t1-t0)*1000)); p=None
    for t,m in L:
        d=t-t0*1000
        k=re.sub(r'([0-9a-f]{6})[0-9a-f]{28,}',r'\1..',m)[:110]
        if -250<=d<=(t1-t0)*1000+10 and k!=p and (k.startswith('p%d '%pid) or 'held' in k or 'read-err' in k or 'apply' in k and 'pack' in k and 'tmp' not in k): print('    %6d %s'%(d,k)); p=k
