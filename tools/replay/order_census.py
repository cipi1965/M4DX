#!/usr/bin/env python3
# SPDX-License-Identifier: LGPL-3.0-or-later
"""Lost waits in a recorded frame, from an M4DX_PASSLOG (research/lost_waits.md).

  tools/replay/order_census.py LOG            transitions of one resource (directly after each other or in a chain, within one
                                              ExecuteCommandLists call) whose work before and after must be ordered and isn't by the
                                              recorded Metal barriers; barriers combine as this repo measured them
  tools/replay/order_census.py LOG doc        only as Apple documents: through work
  tools/replay/order_census.py LOG calls      what vertex shaders read that an earlier call rendered, with only the barrier between calls

Coarse: whole resources (no subresources, so mip chains can show up in the first form), copies as M4DX judged them (`tes` = the byte
ranges don't overlap), pixel shader and compute readers are "whatever ran in that state". Vertex shader readers need the `Vr` lines.
"""
import bisect, collections, sys
V,F,D,B=0,1,2,3
def st(m):   # MTLStages bits -> list
    m=int(m,16); r=[]
    if m&0x19: r.append(V)
    if m&0x2: r.append(F)
    if m&0x8000000: r.append(D)
    if m&0x10000000: r.append(B)
    return r
W=0x4|0x8|0x10|0x100|0x400|0x1000
def isw(s): return s==0 or s&W!=0
class Call:
    def __init__(s):
        s.before=[];s.work=[];s.stage=[];s.t0=[];s.t1=[];s.att=[];s.uav=[];s.copy=[];s.vread=[]
        s.ended=[0]*4;s.later=[0]*4;s.waits=[0]*4;s.own=[];s.now=[None]*4;s.open=None;s.atts=frozenset();s.t=0
        s.trans=collections.defaultdict(list)
        s.tp=False;s.dr=[]; s.vk=None
def run(path,doc):
    c=None; res=collections.Counter(); ex={}; calls=0; global pairs,ias; ias=collections.Counter(); pairs=collections.Counter()
    def seg(stages):
        for s in stages:
            b=c.waits[s]
            if s==F:
                for ss,n in c.own:
                    if ss==V and c.work[n]: b|=c.before[n]|(1<<n)
            if c.now[s] is not None: c.t1[c.now[s]]=c.t
            n=len(c.before); c.before.append(b); c.work.append(not doc); c.stage.append(s); c.t0.append(c.t); c.t1.append(1<<60)
            c.att.append(c.atts); c.uav.append(False); c.copy.append(False); c.vread.append(False)
            c.now[s]=n; c.own.append((s,n))
            if s==F:   # own vertex work first
                v=c.now[V]
                if v is not None: c.before[n]|=c.before[v]|(1<<v)
    def own(stages):
        b=0
        for s,n in c.own:
            if s in stages and c.work[n]: b|=c.before[n]|(1<<n)
        return b
    def close():
        if not c or not c.open: return
        for s,n in c.own:
            if c.work[n]: c.ended[s]|=c.before[n]|(1<<n)
            if c.t1[n]>c.t: c.t1[n]=c.t
        c.own=[]; c.now=[None]*4; c.open=None; c.atts=frozenset()
    def openenc(kind,atts=frozenset()):
        close(); c.open=kind; c.atts=atts; c.used=False; c.waits=list(c.later); seg([V,F] if kind=='r' else [D,B])
        if kind=='r':
            c.work[c.now[F]]=c.work[c.now[F]] or bool(atts)
    def queue(a,b):
        w=0
        for s in a: w|=c.ended[s]
        for s in b:
            c.waits[s]|=w
            if doc: c.later[s]|=w
        if not c.used:   # at the encoder's start: covers the load too
            for x in b:
                n=c.now[x]
                if n is not None: c.before[n]|=w
            v=c.now[V]
            if v is not None: c.before[c.now[F]]|=c.before[v]
            return
        seg([V,F] if c.open=='r' else [D,B])
        if c.open=='r' and c.atts: c.work[c.now[F]]=True
    def finish():
        nonlocal calls
        if not c: return
        close(); calls+=1
        for r,tr in c.trans.items():
            if r=='0': continue
            if not any(isw(b) or isw(a) for _,b,a in tr): continue
            for j,(tj,bj,aj) in enumerate(tr):
                tend=tr[j+1][0] if j+1<len(tr) else 1<<59
                for i in range(j,max(-1,j-8),-1):
                    ti,bi,ai=tr[i]
                    if not(isw(bi) or isw(aj)): continue
                    tbeg=tr[i-1][0] if i else -1
                    A=nodes(r,bi,tbeg,ti,False); Bn=nodes(r,aj,tj,tend,True)
                    if not A or not Bn: continue
                    if aj&0x203 or bi&0x203: ias['%x>%x'%(bi,aj)+(' chain' if i<j else '')]+=1
                    pairs['%s%s->%s'%('direct ' if i==j else 'chain ',''.join(sorted({'VFDB'[c.stage[x]] for x in A})),''.join(sorted({'VFDB'[c.stage[y]] for y in Bn})))]+=1
                    miss=[(x,y) for y in Bn for x in A if x!=y and not (c.before[y]>>x)&1 and x<y]
                    if miss:
                        x,y=miss[0]; mids='>'.join('%x'%tr[k][2] for k in range(i,j))
                        k=('direct' if i==j else 'chain')+' %x>'%bi+(mids+'>' if mids else '')+'%x'%aj+' %s->%s'%('VFDB'[c.stage[x]],'VFDB'[c.stage[y]])
                        res[k]+=1; ex.setdefault(k,(r,calls,len(miss)))
    def nodes(r,s,lo,hi,after):
        out=[]
        for n in range(max(0,bisect.bisect_right(c.t0,lo)-16),bisect.bisect_left(c.t0,hi)):
            if c.t1[n]<=lo or c.t0[n]>=hi or not c.work[n]: continue
            g=c.stage[n]
            if s in(4,0x10,0x20|0x10): 
                if g==F and r in c.att[n]: out.append(n)
                continue
            if s==8:
                if g==D and not c.copy[n] and c.work[n]=='D' or c.uav[n]: out.append(n)
                continue
            if s in(0x400,0x800,0x1000,0x2000):
                if g==B and c.copy[n]: out.append(n)
                continue
            if s==0: continue
            ok=False
            if g==F and s&(0x80|0x1) : ok= c.work[n]=='F'
            if g==D and s&(0x40|0x1|0x200): ok= c.work[n]=='D'
            if g==V and s&(0x40|0x1|0x2|0x200): ok= c.work[n]=='F' if s&(0x1|0x2|0x200) else bool(c.vread[n]) and r in c.vread[n]
            if ok: out.append(n)
        return out
    for l in open(path):
        t=l.split()
        if not t: continue
        k=t[0]
        if k=='S': finish(); c=Call(); continue
        if c is None: continue
        c.t+=1
        if c.tp and k not in('te','tq','tes','tqs','I','Q','Qs','Y','o'):
            c.tp=False
            if c.open=='c': c.work[c.now[B]]='B'; c.copy[c.now[B]]=True; c.used=True
        if k=='D': c.used=True
        if c.dr and k not in('Vr','V','v','Dp','Du'):
            if c.open=='r':
                c.used=True; v,f=c.now[V],c.now[F]; c.work[v]=c.work[f]='F'
                for x in c.dr:
                    if x[0]=='Vr': c.vread[v]=(c.vread[v] or set())|set(x[1:])
                    if x[0]=='Du':
                        if x[3]=='1': c.uav[v]=True
                        if x[5]=='1' or x[3]=='0': c.uav[f]=True
            c.dr=[]
        if k in('Vr','Dp','Du'):
            if k=='Vr' and any(x[0]=='Vr' for x in c.dr):   # a second draw with nothing between
                v=c.now[V]; 
                if v is not None and c.open=='r': c.vread[v]=(c.vread[v] or set())|set(t[1:]); c.work[v]='F'
            else: c.dr.append(t)
            continue
        if k=='B':
            if c.open:
                w=[c.work[c.now[x]] if c.now[x] is not None else None for x in range(4)]
                seg([V,F] if c.open=='r' else [D,B])
                for x in range(4):
                    if c.now[x] is not None: c.work[c.now[x]]= (not doc)
            c.trans[t[1]].append((c.t,int(t[2],16),int(t[3],16)))
        elif k=='R':
            openenc('r',frozenset(x.split(':')[1] for x in t[3:] if ':' in x))
        elif k=='K' and len(t)>2:
            openenc('r',frozenset(x.split(':')[1] for x in t[4:] if ':' in x) if t[1]=='g' else frozenset([t[2]])); c.work[c.now[F]]='F'
        elif k=='C': openenc('c')
        elif k=='X': openenc('c'); queue([V,F,D,B],[D,B])
        elif k in('D','T'):
            if c.open!='c': openenc('c')
            if k=='T': c.tp=True
            else: c.work[c.now[D]]='D'
        elif k=='I':
            if c.open!='c': openenc('c')
            queue([V,F,D,B],[D,B]); c.work[c.now[B]]='B'; c.copy[c.now[B]]=True
            # its end makes everything wait (pending_all): the next encoders' own barriers show it
        elif k in('Q','q'):
            if c.open is None: continue
            queue(st(t[1]),st(t[2]))
        elif k=='V': c.vk= t[1]=='any' or t[1]=='hit' and t[4]==t[5]
        elif k=='v':
            if c.open is None: continue
            queue(st(t[1]),[V]); c.used=True; c.work[c.now[V]]=c.work[c.now[F]]='F'
        elif k in('e','te'):
            if c.open!='c': continue
            w=own([D,B]); 
            for s in ([D] if k=='e' else [D,B]): c.waits[s]|=w
            seg([D,B])
        elif k=='tq':
            if c.open=='c': queue([V,F,D,B],[D,B])
        elif k in('P','p'):
            if c.open is None: continue
            if k=='P': a=[V,F] if c.open=='r' else [D,B]; b=st(t[1])
            else: a=[V]; b=st(t[1])
            w=own(a)
            if doc:
                for s in a: w|=c.ended[s]
            for s in b: c.later[s]|=w
    finish()
    return calls,res,ex
def between_calls(path):
    V=0x19; F=2
    class Q: pass
    qs={}; res=collections.Counter(); ex={}; calls=0; reads=0; unk=0; pairs=0
    q=None; n=0
    def end(q):
        for r in q.open: q.w[r]=(q.call,n)
        q.open=set()
    lines=open(path).read().split('\n')
    # a draw's `v` line follows its `Vr`: put the wait first
    i=0
    while i<len(lines):
        if lines[i].startswith('Vr'):
            j=i+1
            while j<len(lines) and lines[j].split(' ')[0] in('V','Dp','Du','u'): j+=1
            if j<len(lines) and lines[j].startswith('v '): lines.insert(i,lines.pop(j)); i+=1
        i+=1
    for l in lines:
        t=l.split(); n+=1
        if not t: continue
        k=t[0]
        if k=='S':
            if q: end(q)
            q=qs.get(t[1])
            if not q: q=qs[t[1]]=Q(); q.w={};q.open=set();q.call=0;q.cov=0;q.wide=0
            q.call+=1; calls+=1; q.work=False; q.render=False
            continue
        if q is None: continue
        if k in('D','T','I') : q.comp=n
        if k in('R','C','I') or k=='K' and len(t)>2:
            end(q); q.render= k!='C' and k!='I'
            if k=='R': q.open={x.split(':')[1] for x in t[3:] if ':' in x and x[0] in 'cd'}
            elif k=='K': q.open={x.split(':')[1] for x in t[4:] if ':' in x} if t[1]=='g' else {t[2]}
        if k=='Q' and int(t[1],16)&F and int(t[2],16)&V: q.cov=n
        if k=='v' and int(t[1],16)&F: q.cov=n
        if k in('P',) and q.render and int(t[1],16)&V: q.cov=n+0.5; end(q)
        if k=='Vr':
            reads+=1; unk+='0' in t[1:]
            for r in t[1:]:
                w=q.w.get(r)
                if w and w[0]<q.call:
                    pairs+=1
                    if w[1]>q.cov: res[r]+=1; ex.setdefault(r,(w[0],q.call))
    print(path.split('/')[-1],'calls',calls,'VS-reading draws',reads,'(unknown binding %d)'%unk,'cross-call render->VS reads',pairs,'only the call barrier',sum(res.values()),'resources',len(res),list(ex.items())[:4])

if __name__=='__main__':
    if len(sys.argv)<2: sys.exit(__doc__)
    mode=sys.argv[2] if len(sys.argv)>2 else ''
    if mode=='calls': between_calls(sys.argv[1]); sys.exit()
    calls,res,ex=run(sys.argv[1],mode=='doc')
    print(sys.argv[1].split('/')[-1],'calls',calls,'model',mode or 'measured')
    for k,n in res.most_common(40): print('  %6d %s   e.g. %s'%(n,k,ex[k]))
    print('  pairs checked:',dict(pairs.most_common(14)))
    print('  with a vertex/constant buffer, index buffer or indirect state:',dict(ias.most_common(20)))
