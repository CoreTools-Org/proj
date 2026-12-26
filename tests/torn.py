import subprocess as sp, os, sys, time, threading, collections, json, hashlib, mmap, multiprocessing as mp, random
label, binp, secs, pause, port, W = sys.argv[1], sys.argv[2], float(sys.argv[3]), float(sys.argv[4]), sys.argv[5], sys.argv[6]
P=W+'/proj'; H,G,M=W+'/hh',W+'/gh',W+'/mnt'; os.makedirs(P)
ENV=dict(os.environ, GIT_CONFIG_NOSYSTEM='1', GIT_CONFIG_GLOBAL='/dev/null', LC_ALL='C', NO_COLOR='1')
def run(a,**k):
    r=sp.run(a,env=dict(ENV,**k),capture_output=True,text=True); assert r.returncode==0,(a,r.stderr); return r.stdout.strip()
g=lambda *a: run(['git','-C',P,'-c','user.name=t','-c','user.email=t@t',*a])
open(P+'/a','w').write('0'); g('init','-q','-b','main'); g('add','-A'); g('commit','-qm','0')
def body(n):
    b=(b'%08d ' % n)+random.Random(n).randbytes(random.Random(n).randrange(500,30000)).hex().encode()
    return hashlib.sha256(b).hexdigest().encode()+b' '+b+b'\n'
def good(d): return len(d)>70 and d[-1:]==b'\n' and hashlib.sha256(d[65:-1]).hexdigest().encode()==d[:64]
REL=os.environ.get('TORN','/.git/packed-refs'); T=P+REL
def put(n):
    open(T+'.new','wb').write(body(n)); os.rename(T+'.new',T)
put(0)
hk=run([binp,'key','show','--export'],PROJ_HOME=H); gk=run([binp,'key','show','--export'],PROJ_HOME=G)
run([binp,'trust','add',gk,'--role','guest','--name','g'],PROJ_HOME=H); run([binp,'trust','add',hk,'--role','host','--name','it'],PROJ_HOME=G)
lh,lg=open(W+'/h.log','w'),open(W+'/g.log','w')
ps=[sp.Popen([binp,'--no-tui','host',P,'--listen',f'127.0.0.1:{port}','--no-pair','--no-mdns'],env=dict(ENV,PROJ_HOME=H),stdout=lh,stderr=lh,stdin=sp.PIPE)]; time.sleep(2)
ps.append(sp.Popen([binp,'--no-tui','join',M,'--connect',f'127.0.0.1:{port}','--host','it'],env=dict(ENV,PROJ_HOME=G),stdout=lg,stderr=lg,stdin=sp.PIPE))
F=M+REL; t=time.time()
while not os.path.exists(F):
    if time.time()-t>40: print('no mount',open(W+'/g.log').read()[-500:]); [p.terminate() for p in ps]; sys.exit(1)
    time.sleep(.1)
def writer(i,q,end):
    C=collections.Counter(); bad=[]; k=0
    while time.time()<end:
        k+=1; C['saves']+=1; b=body(10**6*(i+1)+k); beat[i]=time.time()
        try:
            with open(F,'wb',0) as f:
                n=0
                while n<len(b): n+=f.write(b[n:])
        except OSError as e:
            C['SAVE_'+str(e.strerror)]+=1
            if len(bad)<4: bad.append((round(time.time()*1000),'save',str(e.strerror)))
        time.sleep(random.random()*float(os.environ.get('SAVE_NAP','.4')))
    q.put((dict(C),bad))
def reader(i,q,end):
    C=collections.Counter(); bad=[]
    while time.time()<end:
        C['reads']+=1; t0=time.time(); beat[i]=t0
        try:
            fd=os.open(F,os.O_RDONLY)
            try:
                st=os.fstat(fd)
                if i%2 and st.st_size: d=bytes(mmap.mmap(fd,st.st_size,prot=mmap.PROT_READ,flags=mmap.MAP_PRIVATE))
                else:
                    d=b''
                    while len(d)<st.st_size:
                        x=os.read(fd,st.st_size-len(d))
                        if not x: break
                        d+=x
                if not good(d) or len(d)!=st.st_size:
                    C['TORN']+=1
                    if len(bad)<4: bad.append((round(t0*1000),'mmap' if i%2 else 'read','ino',st.st_ino,'size',st.st_size,'got',len(d),d[65:73].decode(errors='replace'),'want',len(body(int(d[65:73]))) if d[65:73].isdigit() else '?', 'nul',d.count(b'\0')))
            finally: os.close(fd)
        except ValueError: C['TORN']+=1
        except OSError as e:
            C['ERR_'+str(e.strerror)]+=1
            if len(bad)<4: bad.append((round(t0*1000),e.strerror))
        dt=time.time()-t0
        if dt>1:
            C['SLOW']+=1
            if len(bad)<4: bad.append((round(t0*1000),'slow %.1fs'%dt))
        if i>=int(os.environ.get('SPIN','4')): time.sleep(random.random()*float(os.environ.get('NAP','.006')))
    q.put((dict(C),bad))
mp.set_start_method('fork'); beat=mp.Array('d',32); q=mp.Queue(); end=time.time()+secs; R=[mp.Process(target=reader,args=(i,q,end)) for i in range(int(os.environ.get('READERS','6')))]; R+=[mp.Process(target=writer,args=(len(R)+i,q,end)) for i in range(int(os.environ.get('WRITERS','0')))]; [r.start() for r in R]
n=0
def watch():
    time.sleep(1)
    while time.time()<end:
        old=[time.time()-b for b in beat if b]
        if old and max(old)>2 and os.environ.get('SAMPLE'):
            sp.run(['sample',str(ps[1].pid),'1','-mayDie','-file',W+'/stuck.txt'],capture_output=True); print('SAMPLED at',round(time.time()*1000)); return
        time.sleep(.1)
threading.Thread(target=watch,daemon=True).start()
def drop():
    while time.time()<end and os.environ.get('DROP'):
        try: open('/proc/sys/vm/drop_caches','w').write('2')
        except ValueError: C['TORN']+=1
        except OSError as e: print(e); return
        time.sleep(float(os.environ.get('DROP')))
threading.Thread(target=drop,daemon=True).start()
while time.time()<end: n+=1; put(n); time.sleep(pause*random.random()*2)
C=collections.Counter(writes=n); bad=[]
import queue
got=0
watched=time.time()+15
while got<len(R) and time.time()<watched:
    try: c,b=q.get(timeout=1); C.update(c); bad+=b; got+=1
    except queue.Empty:
        if got+sum(1 for r in R if r.exitcode)>=len(R): break
for r in R:
    r.join(1)
    if r.exitcode: C['CRASH_sig%s'%-r.exitcode]+=1
    elif r.is_alive(): C['STUCK']+=1
if not C['STUCK']:
    # both sides end on the same whole file
    t=time.time(); same=False
    while time.time()-t<20 and not same:
        time.sleep(.5); h=open(T,'rb').read(); m=sp.run(['cat',F],capture_output=True,timeout=15).stdout; same=h==m and good(h)
    C['end_same']=int(same)
    if not same: print('END host',len(h),good(h),'guest',len(m),good(m))
print(json.dumps(dict(label=label,**C))); [print('  ',b) for b in sorted(bad)[:6]]
sys.stdout.flush()
if C['STUCK'] and os.environ.get('SPIN_OUT'): sp.run(['sudo','spindump','-notarget','3','10','-file',os.environ['SPIN_OUT']],capture_output=True,timeout=120)
for p in reversed(ps): p.terminate()
for p in reversed(ps):
    try: p.wait(10)
    except sp.TimeoutExpired: print('did not end',p.args[2]); p.kill()
sys.stdout.flush(); os._exit(1 if C['STUCK'] else 0)
