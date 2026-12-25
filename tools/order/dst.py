"""DST's bit loop, two bits and half of a channel's sums: src/dst/arm/small.rs."""
import re, race, source
from sched import Op
import os
SRC = os.path.dirname(os.path.abspath(__file__)) + '/../../src/'
# {H0} {N0} {N1}: the newest bits of the first bit's channel, the second one's, the one's after that; {T0} {T1}: tables of the
# second one's and the one's after; {K0} {K1} their sums; {S*}: the additions' channel. x7 x8 its row and sums, x14 x17 8 further, x0 16
def make(kind):
    ops=[]; o=lambda *a: ops.append(Op(*a))
    if kind[0]=='a':
        o('ubfx w7, {SN}, #{SB}, #4','ha hb hc','x7',2); o('ldr x8, [sp, #{SR}]','','x8',3,'l'); o('add x7, x8, x7, lsl #8','x8 x7+1','x7')
        o('add x8, x13, #{SL}','x13','x8'); o('add x8, x8, #{SH}, lsl #12','x8','x8',1); lane=16 if kind[1]=='o' else 8; o(f'add x14, x7, #{lane}','x7','x14'); o(f'add x17, x8, #{lane}','x8','x17')
        o('ldr <r:x>, [x12]','x12','t_r',3,'l'); o('eor <s:x>, x11, #63','x11','t_s'); o('add x12, x12, <s:x>, lsr #3','x12 t_s+1','x12')
        o('rev <r:x>, <r:x>','t_r','t_r'); o('lsr <r:x>, <r:x>, x11','t_r x11','t_r',1,'h'); o('orr x11, x11, #56','x11','x11'); o('orr x10, x10, <r:x>','x10 t_r','x10')
    for i in range(2):
        H,N=('ha','hb') if i==0 else ('hb','hc'); h='{H0}' if i==0 else '{N0}'; n='{N%d}'%i; T='{T%d}'%i; g=lambda x,k='x': f'<{x}{i}:{k}>'; t=lambda x: f't_{x}{i}'
        o(f'ubfx {g("a")}, x9, #59, #1','x9',t('a'),2); o(f'orr {g("a")}, {g("a")}, x9, lsr #60',f'{t("a")} x9+1',t('a')); o(f'lsl {g("a","w")}, {g("a","w")}, #28',t('a'),t('a'),2)
        o(f'umsubl {g("a")}, {g("a","w")}, w4, x9',f'{t("a")} w4 x9',t('a'),3,'M')
        o(f'orr {g("b","w")}, {n}, #0xffffff00',N,t('b')); o(f'ubfx {g("c","w")}, {n}, #8, #8',N,t('c'),2)
        o(f'ldrsh {g("d","w")}, [x13, #{{K{i}}}]','x13',t('d'),3,'l'); o(f'ldrsh {g("b","w")}, [{T}, {g("b","w")}, sxtw #1]',t('b'),t('b'),3,'l'); o(f'ldrsh {g("c","w")}, [{T}, {g("c","w")}, uxtw #1]',t('c'),t('c'),3,'l')
        o(f'add {g("d","w")}, {g("d","w")}, {g("b","w")}',f'{t("d")} {t("b")}',t('d')); o(f'add {g("d","w")}, {g("d","w")}, {g("c","w")}',f'{t("d")} {t("c")}',t('d')); o(f'sxth {g("d","w")}, {g("d","w")}',t('d'),t('d'),2)
        o(f'eor {g("e","w")}, {h}, #1',H,t('e'))
        o(f'subs {g("f")}, x10, {g("a")}',f'x10 {t("a")}',f'{t("f")} flags'); o(f'sub x9, x9, {g("a")}',f'x9 {t("a")}','x9')
        o(f'csel x10, x10, {g("f")}, lo',f'x10 {t("f")} flags','x10'); o(f'csel x9, {g("a")}, x9, lo',f'{t("a")} x9 flags','x9'); o(f'csel {h}, {g("e","w")}, {h}, lo',f'{t("e")} {H} flags',H)
        o(f'clz {g("a")}, x9','x9',t('a')); o(f'lsl x9, x9, {g("a")}',f'x9 {t("a")}','x9',1,'h'); o(f'lsl x10, x10, {g("a")}',f'x10 {t("a")}','x10',1,'h'); o(f'sub x11, x11, {g("a")}',f'x11 {t("a")}','x11')
        # the prediction's sign becomes the newest bit, and its size gives the probability that it is wrong
        o(f'extr {n}, {n}, {g("d","w")}, #31',f'{N} {t("d")}',N,2)
        o(f'cmp {g("d","w")}, #0',t('d'),'flags'); o(f'cneg {g("d","w")}, {g("d","w")}, mi',f'{t("d")} flags',t('d'))
        o(f'cmp {g("d","w")}, w15',t('d'),'flags'); o(f'csel {g("d","w")}, {g("d","w")}, w15, lo',f'{t("d")} flags',t('d'))
        o(f'orr {g("d","w")}, w16, {g("d","w")}, lsr #3',f'{t("d")}+1',t('d')); o(f'ldr w4, [{T}, {g("d","w")}, uxtw #2]',t('d'),'w4',3,'l')
    k=len(ops)
    # by eight bytes: one, two that a store takes together, or one or two that are only copied
    odd=kind[1]=='o'; P=(['1']+['2']*13+['3','c'] if odd else ['2']*14+['cc']); cut=7
    P=list(enumerate(P)); at=0; where=[]
    for q,p in P: where.append(at); at+=1 if p in '1c' and p!='cc' else 2
    for q,p in (P[:cut] if kind[0]=='a' else P[cut:]):
        j=q if kind[0]=='a' else q-cut; r=f'v{j}' if j<8 else f'v{j+16}'; s=f'v{16+j}'; n=8*where[q]; R,Z=r[1:],s[1:]
        if p=='cc': o(f'ldr q{R}, [x7, #{n}]','x7',r,3,'l'); o(f'str q{R}, [x8, #{n}]',f'x8 {r}','',1,'S'); continue
        o(f'ldr d{R}, [x7, #{n}]','x7',r,3,'l')
        if p=='c': o(f'str d{R}, [x8, #{n}]',f'x8 {r}','',1,'S'); continue
        if p in '23': o(f'ld1 {{{{{r}.d}}}}[1], [x14], x0',f'x14 {r} x0',f'{r} x14',3,'L')
        o(f'ldr d{Z}, [x8, #{n}]','x8',s,3,'l')
        if p=='2': o(f'ld1 {{{{{s}.d}}}}[1], [x17], x0',f'x17 {s} x0',f'{s} x17',3,'L')
        if p=='1': o(f'add {r}.4h, {r}.4h, {s}.4h',f'{r} {s}',r,2,'i'); o(f'str d{R}, [x8, #{n}]',f'x8 {r}','',1,'S')
        else: o(f'add {r}.8h, {r}.8h, {s}.8h',f'{r} {s}',r,2,'v'); o(f'{"stur" if n%16 else "str"} q{R}, [x8, #{n}]',f'x8 {r}','',1,'S')
    return ops
POOL=['x1','x2','x3','x5','x6']
SUB=dict(H0='w20',N0='w21',N1='w22',T0='x27',T1='x28',K0='2',K1='1282',SN='w23',SB='1',SR='8',SL='24',SH='0')
def fill(t,sub):
    for k,v in sub.items(): t=t.replace('{'+k+'}',v)
    return t.replace('{{','{').replace('}}','}')
BEFORE = ['stp x29, x30, [sp, #-112]!','stp x19, x20, [sp, #16]','stp x21, x22, [sp, #32]','stp x23, x24, [sp, #48]','stp x25, x26, [sp, #64]','stp x27, x28, [sp, #80]','sub sp, sp, #32','str x1, [sp, #8]','mov x13, x0','mov x12, x2','mov x27, x3','mov x28, x3','mov x9, #-1','mov x10, #1234','mov x11, #60','mov w4, #0x20000000','mov w15, #504','mov w16, #128','mov w20, #0','mov w21, #5','mov w22, #9','mov w23, #0','mov x7, x1','mov x8, x0','mov x14, x1','mov x17, x0','mov x0, #16','mov x30, #256','.p2align 5','2:']
AFTER = ['subs x30, x30, #1','b.ne 2b','add sp, sp, #32','ldp x19, x20, [sp, #16]','ldp x21, x22, [sp, #32]','ldp x23, x24, [sp, #48]','ldp x25, x26, [sp, #64]','ldp x27, x28, [sp, #80]','ldp x29, x30, [sp], #112','ret']
SUMS = '"{sums} + "', '"*{sums_size} + 2*"'
NAMES = {'{H0}': ['newest!($a)'], '{N0}': ['newest!($b)'], '{N1}': ['newest!($c)'], '{T0}': ['tables!($b)'], '{T1}': ['tables!($c)'], '{SN}': ['newest!($s)'],
  '{K0}': [SUMS[0], '$b', SUMS[1], '$j'], '{K1}': [SUMS[0], '$c', SUMS[1], '$k'], '{SB}': ['$back'], '{SR}': ['"8*"', '$s'],
  '{SL}': ['"(({sums} + "', '$s', '"*{sums_size} + 24) & 0xfff)"'], '{SH}': ['"(({sums} + "', '$s', '"*{sums_size} + 24) >> 12)"']}
class Loop:
    """`kind`: a or b, the first or second half; e or o, whether the sums begin at a multiple of 16 bytes."""
    unit = 'a bit'; pool = POOL; tail = ()
    def __init__(s, name, kind): s.name, s.kind, s.args, s.make = name, kind, (kind,), make
    def time(s, texts):
        names = dict(SUB, SL='0' if s.kind[1] == 'e' else '8'); before = list(BEFORE); more = []
        if s.kind[0] == 'b': before.insert(-2, 'add x8, x8, #%d' % (8*(s.kind[1] == 'o'))); more = ['mov x14, x7', 'mov x17, x8']
        r = race.race([fill('\n'.join([t] + more), names) for t in texts], before, AFTER, 'static char sums[8192] __attribute__((aligned(64))),rows[8192] __attribute__((aligned(64))),code[8192];static int tab[4096];',
            'for(int i=0;i<4096;i++)tab[i]=0x20000000;for(int i=0;i<8192;i++)code[i]=i*77', 'FN(sums,rows,code,(char*)tab+4096)')
        return [(a/512, b/512) for a, b in r]
    def present(s):
        t = open(SRC + 'dst/arm/small.rs').read(); t = t[t.index(f'    ({s.name} $s:tt'):]
        return '\n'.join(source.unquoted(t[t.index('concat!(')+8:t.index('\n        )\n')], NAMES))
    def rust(s, lines): return ''.join('            ' + source.quoted(l, NAMES) + '\n' for l in lines)
LOOPS = {n.replace(' ', '_'): Loop(n, k) for n, k in (('even begin', 'ae'), ('even end', 'be'), ('odd begin', 'ao'), ('odd end', 'bo'))}
