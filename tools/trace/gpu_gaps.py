import csv,sys,collections
r=list(csv.DictReader(open(sys.argv[1]))); fps=float(sys.argv[2])
iv=sorted((int(x['start_ns']),int(x['start_ns'])+int(x['dur_ns']),x) for x in r)
s,e=iv[0][0],max(b for a,b,_ in iv); frames=(e-s)/1e9*fps
gaps=[];cur=iv[0][1];prev=iv[0][2]
for a,b,x in iv[1:]:
    if a>cur: gaps.append((a-cur,prev,x))
    if b>cur: cur=b;prev=x
tot=sum(g for g,_,_ in gaps)
print(f"span {(e-s)/1e6:.0f} ms, frames {frames:.1f}, idle {tot/frames/1e6:.2f} ms/frame, busy {((e-s)-tot)/frames/1e6:.2f}")
b=collections.Counter()
for g,_,_ in gaps: b['<20us' if g<2e4 else '20-100us' if g<1e5 else '0.1-1ms' if g<1e6 else '>1ms']+=g
for k in ('<20us','20-100us','0.1-1ms','>1ms'): print(f"  {k:9} {b[k]/frames/1e6:.2f} ms/frame")
print("largest gaps (us): after -> before")
keys=[k for k in r[0].keys() if k not in('start_ns','dur_ns')]
for g,p,x in sorted(gaps,key=lambda t:-t[0])[:12]: print(f"  {g/1e3:8.0f}  {p['channel']}/{p.get('label','')[:40]} -> {x['channel']}/{x.get('label','')[:40]}")
