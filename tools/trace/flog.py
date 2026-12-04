import sys,re,collections
L=[l.split() for l in open(sys.argv[1],errors='replace') if l.startswith('FLOG ') and len(l.split())>3 and re.match(r'^[0-9.]+$',l.split()[1])]
end=float(L[-1][1]); lo=end-float(sys.argv[2]) if len(sys.argv)>2 else 0; win=(end-lo)/1e3
kv=lambda t:{a.split('=')[0]:a.split('=')[1] for a in t[3:] if '=' in a}
sig={}  # (fence,value)->(time,queue)
qname={}; waits=[]; subs=collections.Counter(); gw=collections.Counter()
for t in L:
    tm=float(t[1]); k=t[2]; d=kv(t)
    if k=='signal': sig[(d['f'],int(d['v']))]=(tm,d['q'])
    if tm<lo: continue
    if k=='submit': subs[d['q']]+=1
    if k=='gpuwait': gw[(d['q'],d['f'])]+=1
    if k=='cpuwait': waits.append((tm,d['f'],int(d['v']),int(d['cur']),float(d['ms']),d.get('tid')))
print(f"window {win:.2f}s  submits/queue {dict(subs)}  gpu waits (q,f) {dict(gw)}")
by=collections.defaultdict(list)
for w in waits: by[w[1]].append(w)
for f,ws in sorted(by.items(),key=lambda x:-sum(w[4] for w in x[1])):
    blocked=[w for w in ws if w[3]<w[2]]
    age=[w[0]-sig[(f,w[2])][0] for w in blocked if (f,w[2]) in sig]
    q=collections.Counter(sig[(f,w[2])][1] for w in blocked if (f,w[2]) in sig)
    print(f"fence {f}: waits {len(ws)/win:.0f}/s blocked {len(blocked)/win:.0f}/s total {sum(w[4] for w in ws)/win:.0f} ms/s; "
          f"signal-submitted-before-wait median {sorted(age)[len(age)//2] if age else -1:.2f} ms, by queue {dict(q)}; threads {collections.Counter(w[5] for w in ws).most_common(2)}")
