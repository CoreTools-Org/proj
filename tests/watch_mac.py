# do a mac guest's programs hear of host changes: a directory watcher (fsevents), a watcher per file (kqueue), tail -f
import subprocess as sp, os, sys, time, json, threading
label, binp, port, W = sys.argv[1:5]
P=W+'/proj'; H,G,M=W+'/hh',W+'/gh',W+'/mnt'; os.makedirs(P+'/src')
ENV=dict(os.environ, NO_COLOR='1')
def run(a,**k): return sp.run(a,env=dict(ENV,**k),capture_output=True,text=True,check=True).stdout.strip()
for n in ('inplace','atomic','bulk'): open(f'{P}/src/{n}','w').write('v 0\n')
for i in range(200): open(f'{P}/src/b{i}','w').write('0\n')
open(P+'/log','w').write('line 0\n')
hk=run([binp,'key','show','--export'],PROJ_HOME=H); gk=run([binp,'key','show','--export'],PROJ_HOME=G)
run([binp,'trust','add',gk,'--role','guest','--name','g'],PROJ_HOME=H); run([binp,'trust','add',hk,'--role','host','--name','it'],PROJ_HOME=G)
lh,lg=open(W+'/h.log','w'),open(W+'/g.log','w')
ps=[sp.Popen([binp,'--no-tui','host',P,'--listen',f'127.0.0.1:{port}','--no-pair','--no-mdns'],env=dict(ENV,PROJ_HOME=H),stdout=lh,stderr=lh,stdin=sp.PIPE)]; time.sleep(2)
ps.append(sp.Popen([binp,'--no-tui','join',M,'--connect',f'127.0.0.1:{port}','--host','it'],env=dict(ENV,PROJ_HOME=G),stdout=lg,stderr=lg,stdin=sp.PIPE))
t=time.time()
while not os.path.exists(M+'/log'):
    if time.time()-t>40: print('no mount',open(W+'/g.log').read()[-500:]); [p.terminate() for p in ps]; sys.exit(1)
    time.sleep(.1)
JS=r'''
const fs=require('fs'),path=require('path'),M=process.argv[2];
const say=(k,f)=>{let v='';try{v=fs.readFileSync(path.join(M,'src',f),'utf8').trim()}catch(e){v='ERR '+e.code} console.log(JSON.stringify([Date.now(),k,f,v]))};
fs.watch(path.join(M,'src'),{recursive:true},(e,f)=>{if(f)say('dir',path.basename(f))});
const one=f=>{const p=path.join(M,'src',f);let ino=0;const arm=()=>{try{ino=fs.statSync(p).ino;const w=fs.watch(p,(e)=>{say('file',f);let now=0;try{now=fs.statSync(p).ino}catch(_){ } if(e==='rename'||now!==ino){w.close();setTimeout(arm,5)}})}catch(e){setTimeout(arm,20)}};arm()};
['inplace','atomic'].forEach(one); console.log('ready');
'''
open(W+'/w.js','w').write(JS)
for d,_,fs in os.walk(M+'/src'):
    for f in fs: open(d+'/'+f).read()
out=open(W+'/w.out','w'); w=sp.Popen(['node',W+'/w.js',M],stdout=out,stderr=out)
tl=open(W+'/tail.out','w'); tail=sp.Popen(['tail','-n','+1','-f',M+'/log'],stdout=tl)
time.sleep(3)
N=25; made={}
lf=open(P+'/log','a')
for i in range(1,N+1):
    for n in ('inplace','atomic'):
        p=f'{P}/src/{n}'; v=f'v {i} '+'x'*(i*37%300)
        if n=='inplace': f=open(p,'w'); f.write(v+'\n'); f.close()
        else: open(p+'.t','w').write(v+'\n'); os.rename(p+'.t',p)
        made[(n,v)]=time.time()*1000
    lf.write(f'line {i}\n'); lf.flush(); time.sleep(.7)
t0=time.time()*1000
for i in range(200): open(f'{P}/src/b{i}','w').write(f'bulk {i}\n')
time.sleep(8); w.terminate(); tail.terminate()
ev=[json.loads(l) for l in open(W+'/w.out') if l.startswith('[')]
res=dict(label=label)
for kind in ('dir','file'):
    for n in ('inplace','atomic'):
        lat=[]
        for (m,v),at in made.items():
            if m!=n: continue
            hit=[e[0]-at for e in ev if e[1]==kind and e[2]==n and e[3]==v and e[0]>=at-50]
            if hit: lat.append(min(hit))
        res[f'{kind}_{n}']=f'{len(lat)}/{N} median {sorted(lat)[len(lat)//2]:.0f}ms' if lat else f'0/{N}'
seen={e[2]:e[0]-t0 for e in ev if e[1]=='dir' and e[3].startswith('bulk ')}
res['bulk']=f'{len(seen)}/200 last after {max(seen.values()):.0f}ms' if seen else '0/200'
res['errors']=sum(e[3].startswith('ERR') for e in ev)
res['tail']=f"{open(W+'/tail.out').read().count('line')}/{N+1}"
res['wrong_end']=sum(open(f'{P}/src/{n}').read()!=open(f'{M}/src/{n}').read() for n in ('inplace','atomic',*(f'b{i}' for i in range(200))))
print(json.dumps(res)); sys.stdout.flush()
for p in reversed(ps): p.terminate()
for p in reversed(ps):
    try: p.wait(10)
    except sp.TimeoutExpired: p.kill()
