import sys,re
L=[l.split() for l in open(sys.argv[1],errors='replace') if l.startswith('FLOG ') and len(l.split())>3 and re.match(r'^[0-9.]+$',l.split()[1])]
end=float(L[-1][1]); lo=end-4000
kv=lambda t:{a.split('=')[0]:a.split('=')[1] for a in t[3:] if '=' in a}
ev=[(float(t[1]),t[2],kv(t)) for t in L if float(t[1])>=lo]
wakes=sorted(t+float(d['ms']) for t,k,d in ev if k=='cpuwait' and d['f']==sys.argv[2] and int(d['cur'])<int(d['v']))
subs=sorted(t for t,k,d in ev if k=='submit' and d['q']==sys.argv[3])
import bisect
dl=[]; n5=[]
for w in wakes:
    i=bisect.bisect_left(subs,w)
    if i<len(subs): dl.append(subs[i]-w)
    j=bisect.bisect_left(subs,w+5); n5.append(j-i)
dl.sort(); print(f"wakes {len(wakes)}: first main-queue submit after wake: median {dl[len(dl)//2]:.2f} ms p90 {dl[int(len(dl)*.9)]:.2f}; submits within 5 ms: median {sorted(n5)[len(n5)//2]}")
# submits per frame timeline relative to wake
import collections
rel=collections.Counter()
for w in wakes:
    for s in subs[bisect.bisect_left(subs,w):bisect.bisect_left(subs,w+34)]: rel[int((s-w)//2)*2]+=1
print("main-queue submits by ms after wake (2 ms bins, per frame):", {k:round(v/len(wakes),1) for k,v in sorted(rel.items())})
