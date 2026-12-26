import subprocess as sp, os, sys, time
binp, port, W, gap = sys.argv[1], sys.argv[2], sys.argv[3], float(sys.argv[4])
P=W+'/proj'; H=W+'/hh'; os.makedirs(P)
ENV=dict(os.environ, GIT_CONFIG_NOSYSTEM='1', GIT_CONFIG_GLOBAL='/dev/null', LC_ALL='C', NO_COLOR='1')
def run(a,**k): 
    r=sp.run(a,capture_output=True,text=True,env=dict(ENV,**k)); assert r.returncode==0,(a,r.stderr); return r.stdout.strip()
git=lambda *a: run(['git','-C',P,'-c','user.name=t','-c','user.email=t@t',*a])
open(P+'/a','w').write('0'); git('init','-q','-b','main'); git('add','-A'); git('commit','-qm','0'); 
hk=run([binp,'key','show','--export'],PROJ_HOME=H); ps=[]
for n in (1,2):
    G=f'{W}/g{n}'; gk=run([binp,'key','show','--export'],PROJ_HOME=G)
    run([binp,'trust','add',gk,'--role','guest','--name',f'g{n}'],PROJ_HOME=H); run([binp,'trust','add',hk,'--role','host','--name','it'],PROJ_HOME=G)
def join(n):
    G,M=f'{W}/g{n}',f'{W}/m{n}'
    if n==1:
        ps.append(sp.Popen([binp,'--no-tui','host',P,'--listen',f'127.0.0.1:{port}','--no-pair','--no-mdns'],env=dict(ENV,PROJ_HOME=H),stdout=open(W+'/h.log','w'),stderr=sp.STDOUT,stdin=sp.PIPE)); time.sleep(2)
    ps.append(sp.Popen([binp,'--no-tui','join',M,'--connect',f'127.0.0.1:{port}','--host','it'],env=dict(ENV,PROJ_HOME=G),stdout=open(f'{W}/g{n}.log','w'),stderr=sp.STDOUT,stdin=sp.PIPE))
    t=time.time()
    while not os.path.exists(M+'/.git/objects/pack'):
        assert time.time()-t<40,open(f'{W}/g{n}.log').read()[-500:]; time.sleep(.1)
    return M
ls=lambda d: set(os.listdir(d+'/.git/objects/pack'))
try:
    A=join(1)
    for i in range(4):
        open(P+'/a','w').write(str(i+1)*9); git('commit','-qam',f'{i+1}'); git('gc','-q','--prune=now'); time.sleep(gap)
        left=sorted(x.split('.')[-1] for x in ls(A)-ls(P)); print('gc',i+1,'left on guest 1:',left,'missing:',len(ls(P)-ls(A)))
    time.sleep(5); print('5s later, guest 1:',sorted(x[-12:] for x in ls(A)-ls(P)),'missing:',len(ls(P)-ls(A)))
    B=join(2); print('fresh guest 2:',sorted(x[-12:] for x in ls(B)-ls(P)),'missing:',len(ls(P)-ls(B)))
finally:
    for p in reversed(ps): p.terminate()
    for p in reversed(ps): p.wait(20)
