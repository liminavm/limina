// Does mincore() tell a page nothing was stored in from one that macOS compressed? Build with
// `clang -O2`; it takes up to 26 GB until some of the test pages are paged out, then stops.

#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <sys/mman.h>
#include <mach/mach.h>
#include <mach/mach_vm.h>
#define PG 16384
int main(){size_t n=1ul<<30,np=n/PG;memory_object_size_t s=n;mach_port_t e;mach_make_memory_entry_64(mach_task_self(),&s,0,MAP_MEM_NAMED_CREATE|0x2000|3,&e,0);
 mach_vm_address_t a=0;mach_vm_map(mach_task_self(),&a,n,0,VM_FLAGS_ANYWHERE,e,0,0,3,3,VM_INHERIT_NONE);char*p=(char*)a;
 for(size_t i=0;i<np;i+=2)memset(p+i*PG,1+(i%200),PG); // odd pages never touched
 char*v=malloc(np);unsigned st=1;
 for(int g=0;g<26;g++){char*q=mmap(0,1ul<<30,3,MAP_ANON|MAP_PRIVATE,-1,0);for(size_t i=0;i<(1ul<<30);i+=64){st=st*1103515245+12345;*(unsigned*)(q+i)=st;}
  mincore(p,n,v);size_t in=0,out=0,none=0,bad=0;for(size_t i=0;i<np;i++){int f=(unsigned char)v[i];int m=f&0x21;if(m&1)in++;else if(m&0x20)out++;else{none++;}
    if((i%2==0)&&m==0)bad++; if((i%2==1)&&m!=0)bad++;}
  printf("pressure %2d GB: in core %zu, paged out %zu, nothing %zu, WRONG %zu\n",g+1,in,out,none,bad);fflush(stdout);
  if(out>2000){size_t w=0;for(size_t i=0;i<np;i+=2)if(p[i*PG]!=(char)(1+(i%200)))w++;printf("contents wrong after reading back: %zu\n",w);return 0;}
 }}
