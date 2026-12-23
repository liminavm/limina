# phases.py <out dir>: each phase's first, highest and last footprint, all processes of the VM sampled
import sys
d=sys.argv[1]
s=[tuple(map(float,l.split())) for l in open(d+"/foot")]
m=[(float(l.split()[0]),l.split()[1]) for l in open(d+"/marks")]
for (a,n),(b,_) in zip(m,m[1:]+[(1e12,"")]):
    v=[x[2] for x in s if a<=x[0]<b]
    if v: print(f"{n:10s} {b-a if b<1e12 else 0:6.1f}s first {v[0]:6.0f} peak {max(v):6.0f} last {v[-1]:6.0f} MiB")
