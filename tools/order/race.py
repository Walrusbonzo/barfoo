"""Times pieces of assembly on an ARM device with a small core, over ssh. See README.md for the variables."""
import glob, os, subprocess, tempfile
HOST = os.environ.get('ORDER_HOST'); SMALL = os.environ.get('ORDER_SMALL', '2'); LARGE = os.environ.get('ORDER_LARGE', '6')
NDK = os.environ.get('NDK') or max(glob.glob(os.path.expanduser('~/Android/ndk/*')), default='')
CC = NDK + '/toolchains/llvm/prebuilt/linux-x86_64/bin/aarch64-linux-android26-clang'
HEAD = '''#include <stdio.h>
#include <stdint.h>
#include <string.h>
#include <unistd.h>
#include <sys/syscall.h>
#include <linux/perf_event.h>
static int fd; static uint64_t cy(){uint64_t v; read(fd,&v,8); return v;}
static int counter(){struct perf_event_attr a; memset(&a,0,sizeof a); a.size=sizeof a; a.exclude_kernel=1; a.exclude_hv=1; fd=syscall(SYS_perf_event_open,&a,0,-1,-1,0); if(fd<0) perror("no cycle counter"); return fd<0;}
'''
def run(files):
    """Builds and runs a program: its output on the small core, and on the large one."""
    if not HOST: raise SystemExit('ORDER_HOST: which device to time on, as ssh knows it')
    with tempfile.TemporaryDirectory() as d:
        for name, text in files.items(): open(f'{d}/{name}', 'w').write(text)
        subprocess.run([CC, '-static', '-O1', '-w', *(f'{d}/{f}' for f in files), '-o', d + '/race'], check=True)
        there = f'd=$(mktemp -d) && cat >$d/race && chmod +x $d/race && (taskset -c {SMALL} $d/race >$d/a & taskset -c {LARGE} $d/race >$d/b & wait); cat $d/a; echo =; cat $d/b; rm -r $d'
        out = subprocess.run(['ssh', '-C', HOST, there], check=True, stdin=open(d + '/race', 'rb'), capture_output=True).stdout.decode()
    return out.split('=\n')
def race(texts, before, after, state, setup, call, runs=5):
    """The least cycles of each text, small core and large, as a function between `before` and `after`. `state` is C at the
    top, `setup` C before every run, and `call` the call, of FN."""
    asm = '.text\n' + ''.join(f'.p2align 5\nf{i}:\n' + '\n'.join(before + [t] + after) + '\n' for i, t in enumerate(texts))
    asm += '.data\n.p2align 3\n.globl fs\nfs:\n' + ''.join(f'.quad f{i}\n' for i in range(len(texts)))
    main = HEAD + state + f'''
extern void* fs[];
int main(){{ if(counter()) return 1; uint64_t e=~0ull; for(int i=0;i<50;i++){{uint64_t t=cy(); t=cy()-t; if(t<e) e=t;}}
for(int i=0;i<{len(texts)};i++){{ uint64_t best=~0ull; for(int r=0;r<{runs};r++){{ {setup}; uint64_t t=cy(); {call.replace('FN', '((void(*)())fs[i])')}; t=cy()-t-e; if(t<best) best=t; }} printf("%llu\\n",(unsigned long long)best); }} }}'''
    small, large = run({'m.c': main, 'f.s': asm})
    return list(zip(map(int, small.split()), map(int, large.split())))
