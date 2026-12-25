"""WavPack's word reader: `word!` in src/wavpack/arm.rs. What it does is taken from its lines below, one after the other,
each result getting a register of its own."""
import re, race, source
from sched import Op
import os
SRC = os.path.dirname(os.path.abspath(__file__)) + '/../../src/'
# {m}: the medians, {f}: the first class's width, {c}: the channel; w24.. as arm.rs has them
STEPS = '''ldr x8, [x14]
eor w9, w13, #63
lsl x8, x8, x13
add x14, x14, x9, lsr #3
orr x12, x12, x8
orr w13, w13, #56
mvn x8, x12
add w7, w20, w21
rbit x8, x8
clz x8, x8
and w8, w8, w15
cmp w7, #2
ccmp w8, #15, #2, ne
b.hi {out}f
sub w9, w8, w15
lsr w10, w8, #1
lsr x12, x12, x9
add w10, w10, w11
sub w13, w13, w9
and w11, w8, #1
mvn w15, w15
sub w15, w15, w11
ldr x16, [x0, #{class}]
ldr x17, [x0, #{class} + 8]
ldr x9, [x0, #{class} + 16]
cmp w10, #1
csel x16, x17, x16, hs
csel x16, x9, x16, hi
cmp w10, #3
csel w8, w10, w4, lo
add x9, x0, #{low}
sub w10, w10, w8
add x7, x0, x8, lsl #5
ldr w9, [x9, x8, lsl #2]
ldr w17, [x0, #{width} + 8]
ldr q2, [x7]
ldr q3, [x7, #16]
madd w10, w10, w17, w9
lsl x8, x23, x16
lsr x9, x16, #32
bic w8, w12, w8
add v2.4s, v2.4s, {m}.4s
lsr x12, x12, x16
sub w13, w13, w16
adds w9, w9, w8
and w7, w12, #1
ushl v2.4s, v2.4s, v27.4s
add w7, w7, w8
lsr x17, x12, #1
add w7, w7, w9
csel x12, x17, x12, pl
csel w7, w7, w8, pl
cinc w9, w22, pl
mla {m}.4s, v2.4s, v3.4s
sbfx w8, w12, #0, #1
sub w13, w13, w9
add w10, w10, w7
lsr x12, x12, #1
eor w10, w10, w8
str w10, [x1, #4*{c}]
ushr v2.4s, {m}.4s, #4
add v3.4s, v2.4s, v28.4s
orr v5.16b, v2.16b, v28.16b
ext v4.16b, v31.16b, v3.16b, #12
clz v5.4s, v5.4s
fmov {f}, s3
ext v6.16b, v31.16b, v4.16b, #12
sub v5.4s, v30.4s, v5.4s
ext v7.16b, v31.16b, v4.16b, #8
add v4.4s, v4.4s, v6.4s
ushl v6.4s, v29.4s, v5.4s
add v4.4s, v4.4s, v7.4s
sub v6.4s, v3.4s, v6.4s
str q4, [x0, #{low}]
str q3, [x0, #{width}]
zip1 v7.4s, v5.4s, v6.4s
zip2 v5.4s, v5.4s, v6.4s
str q7, [x0, #{class}]
str q5, [x0, #{class} + 16]'''
FIXED={f'x{i}' for i in (0,1,4,11,12,13,14,15,20,21,22,23)}|{f'v{i}' for i in (0,1,27,28,29,30,31)}
def make():
    now={}; count={}; ops=[]
    R=re.compile(r'\{m\}|\{f\}|\b[xwvqs]\d+\b')
    canon=lambda t: 'M' if t=='{m}' else 'F' if t=='{f}' else ('v' if t[0] in 'vqs' else 'x')+t[1:]
    for l in STEPS.split('\n'):
        m,_,a=l.partition(' '); parts=[p for p in re.split(r',\s*(?![^\[]*\])',a)]
        toks=[canon(t) for t in R.findall(a)]; store=m=='str'; none=m in('cmp','ccmp','b.hi') or store
        dst=[] if none else toks[:1]; src=toks if none else toks[1:]+(toks[:1] if m=='mla' else [])
        fl_r=m in('csel','cinc','ccmp','b.hi'); fl_w=m in('cmp','ccmp','adds')
        # the shifted last operand is wanted a cycle early
        early=None
        if re.search(r'(lsl|lsr|asr) #\d+$',a) and '[' not in a: early=src[-1]
        rn=lambda t: t if t in FIXED or t in 'MF' else now.get(t,t)
        reads=[rn(t) for t in src]; er=rn(early) if early else None
        names={}
        def sub(mm,first=[True]):
            t=mm.group(0); c=canon(t)
            if t in('{m}','{f}') or c in FIXED: return t
            return None
        txt=''; pos=0; k=0; writes=[]
        for mm in R.finditer(a):
            t=mm.group(0); c=canon(t); txt+=a[pos:mm.start()]; pos=mm.end(); isd=(k==0 and dst); k+=1
            if c in 'MF' or c in FIXED:
                txt+=t
                if isd: writes.append(c)
            elif isd:
                count[c]=count.get(c,0)+1; new=('t_V' if c[0]=='v' else 't_')+f'{c}n{count[c]}'; writes.append(new); names[c]=new; txt+=f'<{new[2:]}:{t[0]}>'
            else: txt+=f'<{now[c][2:]}:{t[0]}>'
        txt+=a[pos:]; now.update(names)
        if m in('add',) and 'w20, w21' in a: reads=['F','F2']
        q='.4s' in a or '.16b' in a
        # the state in memory: what this channel's classes, lowest values and widths are
        if '[x0' in a or 'x9' in toks and m=='ldr' and 'lsl' in a:
            area='class' if '{class}' in a else 'low' if '{width}' not in a else 'width'
            if store: writes.append('mem'+area)
            else: reads.append('mem'+area)
        if m=='b.hi': reads+=['x12','x13','x14','x11','x15','M','F','memclass','memlow','memwidth']
        r=[f'{x}+1' if x==er else x for x in reads]+(['flags'] if fl_r else [])
        pipe='S' if store and 'q' in a[:1] else 's' if store else 'l' if m=='ldr' else 'M' if m=='madd' else 'v' if q else 'h' if m in('lsl','lsr') and '#' not in a else 'i'
        lat=3 if m in('ldr','madd') else 4 if m in('mla','fmov') else 2 if q or m in('sbfx',) or m in('lsr','lsl') and '#' in a else 1
        ops.append(Op(f'{m} {txt}',' '.join(r),' '.join(writes+(['flags'] if fl_w else [])),lat,pipe))
    return ops
POOL=['x6','x7','x8','x9','x10','x16','x17']+[f'v{i}' for i in range(2,8)]+[f'v{i}' for i in range(16,27)]
def fill(t, c):
    at = 128 + 96*c
    for k, v in dict(m=f'v{c}', f=f'w{20+c}', c=str(c), out=str(3+c)).items(): t = t.replace('{'+k+'}', v)
    return t.replace('{class}', str(at)).replace('{low}', str(at+32)).replace('{width}', str(at+48))
BEFORE = 'stp x19, x20, [sp, #-48]!|stp x21, x22, [sp, #16]|str x23, [sp, #32]|mov x14, x2|add x3, x1, #4096|add x2, x2, x4|ldp q0, q1, [x5]|ldr q27, [x6]|movi v28.4s, #1|movi v29.4s, #2|movi v30.4s, #31|movi v31.4s, #0|mov x12, #0|mov x13, #0|mov w15, #-1|mov w11, #0|mov w4, #3|mov w20, #17|mov w21, #17|mov w22, #1|mov x23, #-1|.p2align 5|2:|cmp x14, x2|b.hi 3f'.split('|')
AFTER = 'add x1, x1, #8|cmp x1, x3|b.lo 2b|3:|4:|mov x0, x1|ldr x23, [sp, #32]|ldp x21, x22, [sp, #16]|ldp x19, x20, [sp], #48|ret'.split('|')
STATE, SETUP = '''static unsigned char bits[40000] __attribute__((aligned(16)));static int o[4096] __attribute__((aligned(16)));static int med[8] __attribute__((aligned(16)))={256,256,256,0,256,256,256,0};static int sh[4]={-7,-6,-5,0};
static struct{unsigned moves[4][2][4];struct{unsigned c[4][2],low[4],w[4];char pad[32];}ch[2];} st __attribute__((aligned(32)));static unsigned long used;
''','''unsigned x=5;for(int i=0;i<40000;i++){x=x*1664525u+1013904223u;bits[i]=(x>>9)&0x7f;}
{unsigned mv[4][2][4]={{{128-0-2,0,0,0},{-2,0,0,0}},{{128,64-2,0,0},{5,-2,0,0}},{{128,64,32-2,0},{5,5,-2,0}},{{128,64,32,0},{5,5,5,0}}};memcpy(st.moves,mv,sizeof mv);}
for(int c=0;c<2;c++){for(int k=0;k<4;k++){st.ch[c].c[k][0]=4;st.ch[c].c[k][1]=17-32;st.ch[c].low[k]=17*k;st.ch[c].w[k]=17;}}for(int i=0;i<8;i++)med[i]=i%4<3?256:0;'''
PLACE = lambda more: ['"{chan} + "', '$c', '"*{size}%s"' % more]
NAMES = {'{m}': ['$m'], '{f}': ['$first'], '{c}': ['$c'], '{out}': ['$out'], '{class}': PLACE(''), '{low}': PLACE(' + {low}'), '{width}': PLACE(' + {width}')}
class Loop:
    unit = 'a sample'; args = (); pool = POOL; tail = ()
    def __init__(s): s.make = make
    def time(s, texts):
        r = race.race([fill(t, 0) + '\n' + fill(t, 1) for t in texts], BEFORE, AFTER, STATE, SETUP, 'used=((unsigned long(*)())fs[i])(&st,o,bits,0,39000l,med,sh)')
        return [(a/1024, b/1024) for a, b in r]
    def present(s):
        t = open(SRC + 'wavpack/arm.rs').read(); t = t[t.index('macro_rules! word {'):]
        return '\n'.join(source.unquoted(t[t.index('concat!(')+8:t.index('\n        )\n')], NAMES))
    def rust(s, lines): return ''.join('            ' + source.quoted(l, NAMES) + '\n' for l in lines)
LOOPS = {'word': Loop()}
