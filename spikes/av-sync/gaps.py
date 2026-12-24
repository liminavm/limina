# how much of the playing time had no guest sound, and how many separate gaps: gaps.py <run dir>
import sys,numpy as np
w=np.fromfile(sys.argv[1]+'/tap.bin','<u4'); M=int.from_bytes(b'STAP','little'); i=int(np.flatnonzero(w==M)[0]); b=[]
while i+9<=len(w) and w[i]==M:
    ch,n,g=int(w[i+1]),int(w[i+2]),int(w[i+3]); b.append((n,g)); i+=9+ch*n
k=[j for j,(n,g) in enumerate(b) if g]; b=b[k[0]:k[-1]+1]
# a second in from the start, so a player's own start does not count
t=0; s=0
while t<48000 and s<len(b): t+=b[s][0]; s+=1
b=b[s:-20] if len(b)>s+20 else b
n=sum(x[0] for x in b); g=sum(x[1] for x in b); gaps=sum(1 for p,q in zip(b,b[1:]) if p[0]==p[1] and q[1]<q[0])
print(f"   playing {n/48000:.1f} s, no sound for {100*(n-g)/n:.2f} % in {gaps} gaps")
