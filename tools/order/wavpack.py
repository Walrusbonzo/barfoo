"""WavPack's predictors: src/wavpack/arm/small.rs."""
import re, race, source
from sched import Op
import os
SRC = os.path.dirname(os.path.abspath(__file__)) + '/../../src/'
# x0 the frame, x1 the end, w2 the delta, w3 w4 the weights, x5 512, w6 w7 the last samples, w8 w9 those before, x10 the frame a
# delay goes back to, w11 w12 the limits. `term` is WavPack's, 2 standing for 2 to 8; two frames of n channels.
def make(term, n):
    ops=[]; o=lambda *a: ops.append(Op(*a)); W=('3','4')
    for f in range(2):
        def rest(c, p, y):
            """p: register or temp of the prediction; the sample goes to register y (a number) or a temp"""
            k=f'{f}{c}'; w=W[c]; P=f'<p{k}:w>' if p.startswith('t_') else 'w'+p; pn=p if p.startswith('t_') else 'r'+p
            o(f'add <e{k}:x>, x5, <x{k}:x>, lsl #10', f't_x{k}+1', f't_e{k}')
            o(f'smaddl <e{k}:x>, {P}, w{w}, <e{k}:x>', f'{pn} r{w} t_e{k}', f't_e{k}', 3, 'M')
            Y=('w'+y, 'x'+y, 'r'+y) if not y.startswith('t_') else (f'<{y[2:]}:w>', f'<{y[2:]}:x>', y)
            o(f'smull <t{k}:x>, <x{k}:w>, {P}', f't_x{k} {pn}', f't_t{k}', 3, 'm')
            o(f'lsr {Y[1]}, <e{k}:x>, #10', f't_e{k}', Y[2], 2)
            o(f'cmp <t{k}:x>, #0', f't_t{k}', 'flags')
            o(f'cneg <u{k}:w>, w2, lt', 'flags', f't_u{k}'); o(f'csel <u{k}:w>, <u{k}:w>, wzr, ne', f'flags t_u{k}', f't_u{k}')
            o(f'add w{w}, w{w}, <u{k}:w>', f'r{w} t_u{k}', f'r{w}')
            if term<0:
                o(f'cmp w{w}, #1024', f'r{w}', 'flags'); o(f'csel w{w}, w{w}, w11, lt', f'flags r{w}', f'r{w}')
                o(f'cmn w{w}, #1024', f'r{w}', 'flags'); o(f'csel w{w}, w{w}, w12, gt', f'flags r{w}', f'r{w}')
        for c in range(n): o(f'ldr <x{f}{c}:w>, [x0, #{8*f+4*c}]','rx0',f't_x{f}{c}',3,'l')
        out=[]
        if term in (17,18,1):
            for c in range(n):
                a,b=(str(6+c),str(8+c)) if f==0 or term==1 else (str(8+c),str(6+c)); k=f'{f}{c}'
                if term==17: o(f'sub <p{k}:w>, w{a}, w{b}', f'r{a} r{b}', f't_p{k}'); o(f'add <p{k}:w>, <p{k}:w>, w{a}', f't_p{k} r{a}', f't_p{k}'); rest(c,f't_p{k}',b); out.append(b)
                elif term==18:
                    o(f'add <p{k}:w>, w{a}, w{a}, lsl #1', f'r{a}+1', f't_p{k}'); o(f'sub <p{k}:w>, <p{k}:w>, w{b}', f't_p{k} r{b}', f't_p{k}'); o(f'asr <p{k}:w>, <p{k}:w>, #1', f't_p{k}', f't_p{k}', 2); rest(c,f't_p{k}',b); out.append(b)
                else: rest(c,a,a); out.append(a)
            regs=[('w'+r,'r'+r) for r in out]
        elif term==2:
            for c in range(n): o(f'ldr <p{f}{c}:w>, [x10, #{8*f+4*c}]','rx10',f't_p{f}{c}',3,'l')
            for c in range(n): rest(c,f't_p{f}{c}',f't_y{f}{c}')
            regs=[(f'<y{f}{c}:w>',f't_y{f}{c}') for c in range(n)]
        else:
            # w6 and w7 are the channels' last samples
            if term==-1: rest(0,'7','6'); rest(1,'6','7')
            elif term==-2: rest(1,'6','7'); rest(0,'7','6')
            else: rest(0,'7',f't_y{f}'); rest(1,'6','7'); o(f'mov w6, <y{f}:w>',f't_y{f}','r6')
            regs=[('w6','r6'),('w7','r7')]
        if n==2: o(f'stp {regs[0][0]}, {regs[1][0]}, [x0, #{8*f}]',f'{regs[0][1]} {regs[1][1]}','',1,'P')
        else: o(f'str {regs[0][0]}, [x0, #{8*f}]',regs[0][1],'',1,'s')
    return ops
BEFORE = ['str x2, [sp, #-16]!','ldp w3, w4, [x2, #4]','ldr w10, [x2, #12]','ldr w2, [x2]','mov w5, #512','ldp w6, w7, [x0, #-8]','ldp w8, w9, [x0, #-16]','sub x10, x0, x10','mov w11, #1024','mov w12, #-1024','.p2align 5','2:']
NAMES = {17: 'twice', 18: 'thrice', 1: 'last', 2: 'far', -1: 'right', -2: 'left', -3: 'crossed'}
class Loop:
    unit = 'a sample'
    def __init__(s, term, n):
        s.term, s.n, s.args, s.make = term, n, (term, n), make
        s.pool = ['x13','x14','x15','x16','x17'] + ['x11','x12']*(term > 0) + ['x10']*(term != 2) + ['x8','x9']*(term < 17) + ['x7']*(n == 1) + ['x6']*(term == 2)
        s.tail = [Op('add x0, x0, #16','rx0','rx0'), Op('cmp','rx0','flags'), Op('b','flags','')] + [Op('add','rx10','rx10')]*(term == 2)
        s.more = ['add x10, x10, #16']*(term == 2)
    def time(s, texts):
        after = s.more + ['add x0, x0, #16','cmp x0, x1','b.lo 2b','ldr x2, [sp], #16','stp w3, w4, [x2, #4]','ret']
        r = race.race(texts, BEFORE, after, 'static int fr[4400];struct S{int d,w[2],b;};', 'for(int i=0;i<4400;i++)fr[i]=(i*7919%4001)-2000;struct S s={2,{300,200},24}', 'FN(fr+32,fr+32+4096,&s)')
        return [(a/2048/s.n, b/2048/s.n) for a, b in r]
    def present(s):
        t = open(SRC + 'wavpack/arm/small.rs').read()
        return '\n'.join(source.literals(re.search(r'run! \{ %s_%d:\n(.*?)\n\}' % (NAMES[s.term], s.n), t, re.S).group(1))[:-1 if s.more else None])
    def rust(s, lines): return ''.join(f'    "{l}"\n' for l in lines + s.more)
LOOPS = {f'{NAMES[t]}_{n}': Loop(t, n) for t, n in ((17,2),(18,2),(1,2),(2,2),(-1,2),(-2,2),(-3,2),(17,1),(18,1),(1,1),(2,1))}
