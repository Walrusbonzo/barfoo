#!/usr/bin/env python3
"""What instructions cost on the small core: the cycles of pairs that don't wait for each other (1 where the two start together),
and of chains in which each waits for the one before. This is where CLASH in sched.py and the latencies come from."""
import race
ONE = {
    'add': 'add {d}, x4, x5',
    'addsh': 'add {d}, x4, x5, lsl #10',
    'lsri': 'lsr {d}, x4, #10',
    'lslv': 'lsl {d}, x4, x5',
    'smaddl': 'smaddl {d}, w4, w5, x4',
    'smull': 'smull {d}, w4, w5',
    'cmp': 'cmp x4, #0',
    'csel': 'csel {d}, x4, x5, lt',
    'clz': 'clz {d}, x4',
    'ldpw': 'ldp {w}, {w2}, [x8]',
    'ldr': 'ldr {d}, [x8]',
    'ldrsh': 'ldrsh {w}, [x8, x9, lsl #1]',
    'stpw': 'stp w4, w5, [x8, #64]',
    'strx': 'str x4, [x8, #64]',
    'ldrd': 'ldr {v}, [x8]',
    'ld1': 'ld1 {{{l}.d}}[1], [x8]',
    'ld1p': 'ld1 {{{l}.d}}[1], [x7], x9',
    'add8h': 'add {l}.8h, v4.8h, v5.8h',
    'strq': 'str q4, [x8, #64]',
    'strqo': 'stur q4, [x8, #72]',
    'sxth': 'sxth {w}, w4',
    'rev': 'rev {d}, x4',
    'mov': 'mov {d}, x4',
    'bcc': 'b.vs 9f',
    'adcs': 'adc {d}, x4, x5',
    'ldrdu': 'ldr {v}, [x8, #56]',
    'add4h': 'add {l}.4h, v4.4h, v5.4h',
    'strd': 'str d4, [x8, #64]',
    'stpd': 'stp d4, d5, [x8, #64]',
    'stpdu': 'stp d4, d5, [x8, #72]',
    'stpdl': 'stp d4, d5, [x8, #56]',
    'strqu': 'stur q4, [x8, #72]',
    'umsubl': 'umsubl {d}, w4, w5, x4',
    'extr': 'extr {d}, x4, x5, #31',
}
CHAINS = {
    'ldr>add>ldr': 'ldr x3, [x8, x3]\nadd x3, x3, #0',
    'ldr>addsh': 'ldr x3, [x8, x3]\nadd x3, xzr, x3, lsl #1',
    'ldr>smaddl': 'ldr x3, [x8, x3]\nsmaddl x3, w3, w5, x5',
    'ldpw1>add': 'add x7, x8, x3\nldp w3, w6, [x7]\nadd x3, x3, #0',
    'ldpw2>add': 'add x7, x8, x3\nldp w6, w3, [x7]\nadd x3, x3, #0',
    'add>ldr base': 'add x3, x8, x3\nldr x3, [x3]',
    'smaddl>lsr>add': 'smaddl x3, w3, w5, x5\nlsr x3, x3, #10\nadd x3, x3, x5',
    'smaddl>lsr>addsh': 'smaddl x3, w3, w5, x5\nlsr x3, x3, #10\nadd x3, x5, x3, lsl #1',
    'smaddl>add': 'smaddl x3, w3, w5, x5\nadd x3, x3, x5',
    'add>smaddl acc': 'smaddl x3, w5, w5, x3\nadd x3, x3, x5',
    'lsr>lsr': 'lsr x3, x3, #1\nlsr x3, x3, #1',
    'lsr>add': 'lsr x3, x3, #1\nadd x3, x3, x5',
    'lsr>lslv': 'lsr x3, x3, #1\nlsl x3, x3, x5',
    'lslv amount': 'lsl x3, x5, x3',
    'lsr>smull': 'lsr x3, x3, #1\nsmull x3, w3, w5',
    'add>smull': 'add x3, x3, x5\nsmull x3, w3, w5',
    'smull>cmp>csel>add': 'smull x3, w3, w5\ncmp x3, #0\ncsel x3, x5, x4, lt\nadd x3, x3, x5',
    'add>addsh': 'add x3, x3, x5\nadd x3, x5, x3, lsl #2',
    'sxth': 'sxth w3, w3',
    'sxth>add': 'sxth w3, w3\nadd w3, w3, w5',
    'store fwd w': 'ldr w3, [x8]\nadd w3, w3, w5\nstr w3, [x8]',
    'store fwd pair': 'ldp w3, w6, [x8]\nadd w3, w3, w5\nstp w3, w6, [x8]',
    'store fwd gap4': 'ldp w3, w6, [x8]\nadd w3, w3, w5\nadd x4, x4, x5\nadd x4, x4, x5\nadd x4, x4, x5\nadd x4, x4, x5\nstp w3, w6, [x8]',
    'ldrd>add4h>strd>': 'ldr d0, [x8]\nadd v0.4h, v0.4h, v1.4h\nstr d0, [x8]',
    'add4h chain': 'add v0.4h, v0.4h, v1.4h',
    'ldrd>add4h>fmov>x': 'ldr d0, [x8, x3]\nadd v0.4h, v0.4h, v1.4h\nfmov x3, d0',
    'fmov>ldrd': 'ldr d0, [x8, x3]\nfmov x3, d0',
    'ld1>fmov': 'add x7, x8, x3\nld1 {v0.d}[1], [x7]\nfmov x3, d0',
    'add4h+fmov': 'add v0.4h, v0.4h, v1.4h\nfmov x3, d0\nfmov d0, x3',
    'fmovs': 'fmov x3, d0\nfmov d0, x3',
    'extr': 'extr w3, w3, w3, #31',
    'extr>add': 'extr w3, w3, w3, #31\nadd w3, w3, w5',
    'csel flags same cycle': 'subs x3, x3, x5\ncsel x3, x3, x4, eq',
}
FORMS = [dict(d='x3', w='w3', w2='w10', v='d0', l='v0'), dict(d='x6', w='w6', w2='w11', v='d2', l='v2')]
def program(texts):
    out = race.HEAD + 'static uint64_t buf[64] __attribute__((aligned(64)));\nint main(){if(counter())return 1;\n'
    for t in texts:
        t = t.replace('\n', '\\n')
        out += '{uint64_t best=~0ull;for(int r=0;r<5;r++){memset(buf,0,sizeof buf);uint64_t t=cy();asm volatile("mov x7,%0\\nmov x8,%0\\nmov x9,#0\\nmov x4,#3\\nmov x5,#0\\nmov x3,#0\\nmovi v0.16b,#0\\nmovi v1.16b,#0\\nmovi v4.16b,#0\\nmovi v5.16b,#0\\nmov x12,#100\\ncmp x4,#1\\n1:\\n.rept 60\\n' + t + '\\n.endr\\nsub x12,x12,#1\\ncbz x12,9f\\nb 1b\\n9:\\n"::"r"(buf):"x3","x4","x5","x6","x7","x8","x9","x10","x11","x12","v0","v1","v2","v3","v4","v5","memory","cc");t=cy()-t;if(t<best)best=t;}printf("%.2f\\n",best/6000.0);}\n'
    return out + '}\n'
if __name__ == '__main__':
    texts = [ONE[a].format(**FORMS[0]) + '\n' + ONE[b].format(**FORMS[1]) for a in ONE for b in ONE] + list(CHAINS.values())
    r = race.run({'m.c': program(texts)})[0].split(); n = len(ONE)
    print(' '*8 + ''.join(f'{b[:6]:>7}' for b in ONE))
    for i, a in enumerate(ONE): print(f'{a:8}' + ''.join(f'{x:>7}' for x in r[i*n:(i+1)*n]))
    print(*(f'{t:>6}  {c}' for t, c in zip(r[n*n:], CHAINS)), sep='\n')
