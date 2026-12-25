"""FLAC's Rice codes: src/flac/rice64.rs."""
import re, race, source
from sched import Op
import os
SRC = os.path.dirname(os.path.abspath(__file__)) + '/../../src/'
# x0 where to, x1 codes left, x2 the data, x3 the next bit, w4 k + 1, w5 63 - k, w6 1 << k, w7 the group's k + 1s, x8 where not to
# begin any more, w17 57
def make(G, units):
    ops=[]; o=lambda *a: ops.append(Op(*a)); n=0; one=G==1
    if not one: o('mov <save:x>, x3','at','t_save')
    for u in range(units):
        w=f't_w{u}'; W=f'<w{u}:x>'; s=f't_s{u}'; T=f't_l{u}'; TL=f'<l{u}:w>'
        o(f'lsr <s{u}:x>, x3, #3','at',s,2); o(f'ldr {W}, [x2, <s{u}:x>]',s,w,3,'l'); o(f'rev {W}, {W}',w,w)
        o(f'and <b{u}:w>, w3, #7','at',f't_b{u}'); o(f'lsl {W}, {W}, <b{u}:x>',f'{w} t_b{u}',w,1,'h')
        for g in range(G):
            k=f'{u}{g}'; z=f't_z{k}'; Z=f'<z{k}'; v=f't_v{k}'; V=f'<v{k}'
            o(f'clz {Z}:x>, {W}',w,z); o(f'lsl {W}, {W}, {Z}:x>',f'{w} {z}',w,1,'h'); o(f'lsr {V}:x>, {W}, x5',w,v,1,'h')
            if g<G-1: o(f'lsl {W}, {W}, x4',w,w,1,'h')
            if g==0: o(f'add {TL}, w7, {Z}:w>',z,T)
            else: o(f'add {TL}, {TL}, {Z}:w>',f'{T} {z}',T)
            o(f'madd {V}:w>, {Z}:w>, w6, {V}:w>',f'{z} {v}',v,3,'M'); o(f'sub {V}:w>, {V}:w>, w6',v,v)
            o(f'sbfx <g{k}:w>, {V}:w>, #0, #1',v,f't_g{k}',2); o(f'eor {V}:w>, <g{k}:w>, {V}:w>, lsr #1',f't_g{k} {v}+1',v)
            if n%2: o(f'stp <v{prev}:w>, {V}:w>, [x0, #{4*(n-1)}]',f't_v{prev} {v}','',1,'P')
            elif g==G-1 and u==units-1: o(f'str {V}:w>, [x0, #{4*n}]',v,'',1,'s')
            prev=k; n+=1
        if one: o(f'cmp {TL}, #57',T,'flags'); o('b.hi 9f','flags','br'); o(f'add x3, x3, {TL.replace(":w",":x")}',f'at {T} br','at')
        else:
            o(f'add x3, x3, {TL.replace(":w",":x")}',f'at {T}','at')
            if u==0: o(f'cmp {TL}, #57',T,'flags')
            else: o(f'ccmp {TL}, w17, #2, ls',f'{T} flags','flags')
    if not one: o('b.hi 3f','flags t_save','')
    return ops
# One code by itself.
SINGLE = 'lsr x9, x3, #3|and w10, w3, #7|ldr x11, [x2, x9]|rev x11, x11|lsl x11, x11, x10|clz x12, x11|lsl x11, x11, x12|add w9, w7, w12|lsr x10, x11, x5|cmp w9, #57|madd w10, w12, w6, w10|b.hi 9f|add x3, x3, x9|sub w10, w10, w6|sbfx w11, w10, #0, #1|eor w10, w11, w10, lsr #1|str w10, [x0, #0]'.split('|')
def frame(G,U,single):
    n=G*U
    head=['mov x8, x5','mov w17, #57','mov w9, #1','mov w10, #63','lsl w6, w9, w4','sub w5, w10, w4','add w4, w4, #1',f'mov w7, #{G}','mul w7, w4, w7','.p2align 4','2:',f'subs x1, x1, #{n}','ccmp x3, x8, #2, hs','b.hs 5f']
    tail=[f'add x0, x0, #{4*n}','b 2b',
      # a long code among them: these are read one by one
      '3:','mov x3, <SAVE>',f'add x1, x1, #{n}',f'mov w13, #{n}','b 6f',
      # few are left, or little data
      '5:',f'add x1, x1, #{n}','mov x13, x1','cbz x1, 9f','6:','mov w7, w4','4:','cmp x3, x8','b.hs 9f']+single+['add x0, x0, #4','sub x1, x1, #1','subs x13, x13, #1','b.ne 4b',f'mov w7, #{G}','mul w7, w4, w7','cbnz x1, 2b','9:','mov x0, x1','mov x1, x3','ret']
    return head,tail
CODES = '''static unsigned char bits[40000];static int o[8192];static unsigned seed=1;static unsigned rnd(){seed=seed*1664525u+1013904223u;return seed>>8;}
static long p;static void put(unsigned long v,int n){while(n--){if(v>>n&1)bits[p>>3]|=128>>(p&7);p++;}}
__attribute__((constructor)) static void mk(){for(int i=0;i<8000;i++){int z=0;while(rnd()&1&&z<9)z++;put(1,z+1);put(rnd()&((1u<<K)-1),K);}}'''
class Loop:
    unit = 'a code'; pool = ['x9','x10','x11','x12','x13','x14','x15','x16']
    tail = [Op('add','x0','x0'), Op('subs','x1','x1 flags'), Op('ccmp','at flags x1','flags'), Op('b','flags','')]
    def __init__(s, name, group, k): s.name, s.group, s.k, s.args, s.make = name, group, k, (group, 2), make
    def time(s, texts):
        head, tail = frame(s.group, 2, SINGLE); full = []
        for t in texts: kept = re.search(r'mov (x\d+), x3', t).group(1); full.append('\n'.join(head + [t] + [l.replace('<SAVE>', kept) for l in tail]))
        r = race.race(full, [], [], CODES.replace('K)', f'{s.k})').replace(',K', f',{s.k}').replace('<<K', f'<<{s.k}'), '', f'FN(o,4096l,bits,0l,{s.k}l,(long)(sizeof bits-64)*8)')
        return [(a/4096, b/4096) for a, b in r]
    def present(s): return '\n'.join(source.literals(re.search(r'reader! \{ %s, .*?:\n(.*?)\n\}' % s.name, open(SRC + 'flac/rice64.rs').read(), re.S).group(1)))
    def rust(s, lines):
        kept = next(m.group(1) for m in (re.match(r'mov (x\d+), x3', l) for l in lines) if m)
        return f'reader! {{ {s.name}, {s.group}, {2*s.group}, {8*s.group}, "{kept}":\n' + ''.join(f'    "{l}"\n' for l in lines) + '}\n'
LOOPS = {n: Loop(n, g, k) for n, g, k in (('fours', 4, 5), ('threes', 3, 10), ('twos', 2, 16))}
