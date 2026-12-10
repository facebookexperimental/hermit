/* Controlled x86-64 native/ptrace lifecycle + two independent writers. */
#include <stddef.h>
#include <stdint.h>
static inline long call4(long n,long a,long b,long c,long d) {
 register long r10 __asm__("r10")=d; long v;
 __asm__ volatile("syscall":"=a"(v):"a"(n),"D"(a),"S"(b),"d"(c),"r"(r10):"rcx","r11","memory"); return v;
}
__attribute__((noreturn)) static void finish(int c) {call4(60,c,0,0,0);__builtin_unreachable();}
static void spin(unsigned long n) {
 volatile uint64_t sum=0; for(uint64_t i=0;i<n;i++) sum+=i;
 if(sum!=(uint64_t)n*(n-1)/2) finish(74);
}
static long vfork_exec(const char *image,char *const *args,char *const *env) {
 long nr=58;
 __asm__ volatile("syscall\n\ttest %%rax,%%rax\n\tjnz 2f\n\t"
 "mov $120000000,%%r9d\n\t1: dec %%r9d\n\tjnz 1b\n\t"
 "mov $59,%%eax\n\tsyscall\n\tmov $71,%%edi\n\tmov $60,%%eax\n\tsyscall\n\tud2\n\t2:"
 :"+a"(nr):"D"(image),"S"(args),"d"(env):"rcx","r11","r9","memory","cc"); return nr;
}
static void wait_child(long child) {
 int status=-1; long result; if(child<=0) finish(68);
 do {result=call4(61,child,(long)&status,0,0);} while(result==-4);
 if(result!=child||status) finish(69);
}
static void writer(const char *path,char byte,int files) {
 long fd=-1; if(files) {fd=call4(257,-100,(long)path,1|64|128,0600);if(fd<0)finish(75);}
 spin(60000000);
 if(files && call4(1,fd,(long)&byte,1,0)!=1) finish(76);
 spin(60000000);
 if(files && call4(1,fd,(long)&byte,1,0)!=1) finish(77);
 if(files && call4(3,fd,0,0,0)) finish(78);
 finish(0);
}
static void check_file(const char *path,char expected) {
 long fd=call4(257,-100,(long)path,0,0); if(fd<0)finish(79);
 char b[3]={0}; if(call4(0,fd,(long)b,3,0)!=2||b[0]!=expected||b[1]!=expected)finish(80);
 if(call4(0,fd,(long)b,1,0)!=0||call4(3,fd,0,0,0))finish(81);
}
__attribute__((used,noreturn)) static void run(long *stack) {
 long argc=stack[0];char **argv=(char **)(stack+1);char **env=argv+argc+1;
 if(argc==2&&argv[1][0]=='c')finish(0); if(argc!=4)finish(65);
 int files=argv[1][0]=='w'; long children[3];
 for(int i=0;i<3;i++) {children[i]=call4(57,0,0,0,0);if(children[i]<0)finish(66);
  if(!children[i]) {if(i)writer(argv[i+1],i==1?'a':'b',files);
   spin(10000000);char *next[]={argv[0],"child",NULL};wait_child(vfork_exec(argv[0],next,env));finish(0);}
 }
 for(int i=0;i<3;i++)wait_child(children[i]);
 if(files){check_file(argv[2],'a');check_file(argv[3],'b');}
 static const char out[]="mixed lifecycle ok\n";if(call4(1,1,(long)out,sizeof(out)-1,0)!=sizeof(out)-1)finish(82);finish(0);
}
__attribute__((naked,noreturn)) void _start(void){__asm__ volatile("mov %rsp,%rdi\n\tand $-16,%rsp\n\tcall run\n\tud2");}
