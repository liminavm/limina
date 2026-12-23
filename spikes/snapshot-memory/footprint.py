# samp.py <bundle name> <out>: phys_footprint of the VM's worker, 20 times a second
import ctypes,subprocess,sys,time
lib=ctypes.CDLL("/usr/lib/libproc.dylib")
def foot(pid):
    b=(ctypes.c_uint64*64)()
    return b[2+7] if lib.proc_pid_rusage(pid,2,ctypes.byref(b))==0 else None
def workers():
    o=subprocess.run(["ps","-axo","pid=,command="],capture_output=True,text=True).stdout
    return [int(l.split()[0]) for l in o.splitlines() if "limina-vmm --cpus" in l and sys.argv[1] in l]
out=open(sys.argv[2],"w"); t=0; ws=[]
while True:
    if time.time()-t>0.4: ws=workers(); t=time.time()
    for w in ws:
        f=foot(w)
        if f: out.write(f"{time.time():.2f} {w} {f>>20}\n")
    out.flush(); time.sleep(.05)
