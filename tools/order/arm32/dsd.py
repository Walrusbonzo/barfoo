#!/usr/bin/env python3
"""Orders the instructions of a step for a Cortex-A55 and gives them registers. dsd.py <two|one> <seconds> <processes>"""
import random, sys, time, re
from multiprocessing import Pool
DEBUG = False
FIXED = dict(L0='q8', L1='q9', R0='q10', R1='q11', V0='q12', V1='q13', A='q14', U='q15')
POOL = [f'q{i}' for i in range(8)]
G = {(h, l): f'r{4 + 4*h + l}' for h in (0, 1) for l in range(4)}
F1, F2, F3, F4, F5, SL, FA, VA = range(8)
class Op:
    __slots__ = 'text r w pw lat pipe mem_r mem_w cond sec'.split()
    def __init__(s, text, r=(), w=(), pw=(), lat=2, pipe='q', mem_r=None, mem_w=None, cond=None):
        s.text, s.r, s.w, s.pw, s.lat, s.pipe, s.mem_r, s.mem_w, s.cond = text, tuple(r), tuple(w), tuple(pw), lat, pipe, mem_r, mem_w, cond
def coder(ops, B):
    for h in (0, 1):
        P, t, pa, tw, np, x = (f'{n}{h}' for n in ('P', 't', 'pa', 'tw', 'np', 'x')); b = B[h]
        L, R, V = f'L{h}', f'R{h}', f'V{h}'
        for l in range(4):
            g = G[h, l]
            ops.append(Op(f'ldrb {g}, [r0, #\\f+{h*128 + VA*16 + 4*l + 1}]', w=[g], lat=2, pipe='l', mem_r=('f', h, VA)))
            ops.append(Op(f'add {g}, r1, {g}, lsl #5', r=[g], w=[g], lat=1, pipe='i'))
            ops.append(Op(f'vldr {{{P}.s{l}}}, [{g}, #{16*h + 4*l}]', r=[g], pw=[P], lat=3, pipe='l', mem_r=('t', h, l)))
        ops += [Op(f'vshr.u32 {{{t}}}, {{{R}}}, #8', [R], [t]),
                Op(f'vshr.u32 {{{pa}}}, {{{P}}}, #16', [P], [pa]),
                Op(f'vmul.i32 {{{pa}}}, {{{t}}}, {{{pa}}}', [t, pa], [pa], lat=4),
                Op(f'vcge.u32 {{{b}}}, {{{pa}}}, {{{V}}}', [pa, V], [b]),
                Op(f'vmov.i32 {{{tw}}}, #0x10000', [], [tw]),
                Op(f'vbit {{{tw}}}, {{U}}, {{{b}}}', [tw, 'U', b], [tw]),
                Op(f'vsub.i32 {{{tw}}}, {{{tw}}}, {{{P}}}', [tw, P], [tw]),
                Op(f'vsra.s32 {{{P}}}, {{{tw}}}, #8', [tw, P], [P], lat=3)]
        for l in range(4):
            g = G[h, l]
            ops.append(Op(f'vstr {{{P}.s{l}}}, [{g}, #{16*h + 4*l}]', r=[g, P], pipe='s', mem_w=('t', h, l)))
        ops += [Op(f'vmvn {{{np}}}, {{{pa}}}', [pa], [np]),
                Op(f'vbic {{{np}}}, {{{np}}}, {{{b}}}', [np, b], [np]),
                Op(f'vsub.i32 {{{L}}}, {{{L}}}, {{{np}}}', [L, np], [L]),
                Op(f'vadd.i32 {{{V}}}, {{{V}}}, {{{np}}}', [V, np], [V]),
                Op(f'vadd.i32 {{{R}}}, {{{R}}}, {{{np}}}', [R, np], [R]),
                Op(f'vbit {{{R}}}, {{{pa}}}, {{{b}}}', [R, pa, b], [R]),
                Op(f'vadd.i32 {{{x}}}, {{{L}}}, {{{R}}}', [L, R], [x]),
                Op(f'veor {{{x}}}, {{{x}}}, {{{L}}}', [x, L], [x]),
                Op(f'vmovn.i32 {{N.{"lo" if h == 0 else "hi"}}}, {{{b}}}', [b], pw=['N'], pipe='d')]
    ops += [Op('vmin.u32 {x0}, {x0}, {x1}', ['x0', 'x1'], ['x0']),
            Op('vpmin.u32 {x0.lo}, {x0.lo}, {x0.hi}', ['x0'], ['x0'], pipe='d'),
            Op('vpmin.u32 {x0.lo}, {x0.lo}, {x0.lo}', ['x0'], ['x0'], pipe='d'),
            Op('vmov r12, {x0.s0}', ['x0'], ['r12'], lat=3, pipe='i'),
            Op('cmp r12, #0x1000000', ['r12'], ['flags'], lat=1, pipe='i'),
            Op('COLLECT', ['A', 'N'], ['A'])]
def update(ops, B, base):
    for h in (0, 1):
        b = B[h]; n = lambda s: f'{s}_{h}'
        def load(v, i):
            for part, o in (('lo', 0), ('hi', 8)):
                ops.append(Op(f'vldr {{{n(v)}.{part}}}, [r0, #\\{base}+{h*128 + i*16 + o}]', pw=[n(v)], lat=3, pipe='l', mem_r=(base, h, i)))
        def store(v, i):
            for part, o in (('lo', 0), ('hi', 8)):
                ops.append(Op(f'vstr {{{n(v)}.{part}}}, [r0, #\\{base}+{h*128 + i*16 + o}]', r=[n(v)], pipe='s', mem_w=(base, h, i)))
        def q(text, r, w, **k):
            m = lambda v: v if v == b else n(v)
            for v in sorted(set(r) | set(w), key=len, reverse=True): text = text.replace(f'<{v}>', '{' + m(v) + '}')
            ops.append(Op(text, [m(v) for v in r], [m(v) for v in w], **k))
        load('sl', SL); load('va', VA); load('fa', FA)
        q('vshl.i32 <st>, <sl>, #3', ['sl'], ['st']); q('vadd.i32 <ab>, <va>, <st>', ['va', 'st'], ['ab'])
        q('vsub.i32 <va>, <va>, <st>', ['va', 'st'], ['va']); q('veor <va>, <va>, <ab>', ['va', 'ab'], ['va'])
        q(f'veor <ab>, <ab>, <{b}>', ['ab', b], ['ab']); q('vshr.s32 <va>, <va>, #31', ['va'], ['va'])
        q('vshr.s32 <ab>, <ab>, #31', ['ab'], ['ab']); q('vorr.i32 <ab>, #1', ['ab'], ['ab'])
        q('vand <ab>, <ab>, <va>', ['ab', 'va'], ['ab']); q('vadd.i32 <fa>, <fa>, <ab>', ['fa', 'ab'], ['fa'])
        q('vrshr.s32 <fd>, <fa>, #10', ['fa'], ['fd'], lat=3, cond='fade'); q('vsub.i32 <fa>, <fa>, <fd>', ['fa', 'fd'], ['fa'], cond='fade')
        store('fa', FA)
        q(f'vshr.u32 <{b}>, <{b}>, #31', [b], [b]); q(f'vshl.i32 <{b}>, <{b}>, #20', [b], [b])
        for f, i, s, sh in (('f1', F1, b, 6), ('f2', F2, b, 4), ('f3', F3, 'f2', 4), ('f4', F4, 'f3', 4)):
            load(f, i); d = 'd' + f
            q(f'vsub.i32 <{d}>, <{s}>, <{f}>', [s, f], [d]); q(f'vsra.s32 <{f}>, <{d}>, #{sh}', [f, d], [f], lat=3); store(f, i)
        load('f5', F5)
        q('vsub.i32 <dq>, <f4>, <f5>', ['f4', 'f5'], ['dq']); q('vshr.s32 <dq>, <dq>, #4', ['dq'], ['dq'])
        q('vadd.i32 <f5>, <f5>, <dq>', ['f5', 'dq'], ['f5']); store('f5', F5)
        q('vsub.i32 <dq>, <dq>, <sl>', ['dq', 'sl'], ['dq']); q('vsra.s32 <sl>, <dq>, #3', ['sl', 'dq'], ['sl'], lat=3); store('sl', SL)
        load('g1', F1); q('vsub.i32 <nv>, <g1>, <f5>', ['g1', 'f5'], ['nv']); load('fb', FA); q('vmul.i32 <mu>, <sl>, <fb>', ['sl', 'fb'], ['mu'], lat=4)
        q('vsra.s32 <nv>, <mu>, #2', ['nv', 'mu'], ['nv'], lat=3); store('nv', VA)
def graph(kind):
    ops = []
    if kind == 'last': update(ops, ('E0', 'E1'), 'g')
    elif kind == 'two':
        update(ops, ('E0', 'E1'), 'g'); coder(ops, ('B0', 'B1'))
    else:
        coder(ops, ('B0', 'B1')); update(ops, ('B0', 'B1'), 'f')
    for o in ops: o.sec = None
    seq = (['u0', 'u1', 'c0', 'c1'] if kind == 'two' else ['c0', 'c1', 'u0', 'u1'])
    marks = {}
    cur = seq[0]
    for o in ops:
        tag = re.search(r'_(\d)', ' '.join(o.r + o.w + o.pw))
        if tag: cur = 'u' + tag.group(1)
        elif o.r and o.r[0] in ('B0', 'B1', 'E0', 'E1') and o.w == (o.r[0],): cur = 'u' + o.r[0][1]
        else:
            regs = o.r + o.w + o.pw
            h = next((v[-1] for v in regs if re.fullmatch(r'(P|t|pa|tw|np|x|L|R|V|B)[01]', v)), None)
            g = next((v for v in regs if re.fullmatch(r'r\d+', v) and v != 'r12'), None)
            cur = 'c' + (h if h else str((int(g[1:]) - 4)//4) if g else '1')
        o.sec = cur
    n = len(ops); pred = [[] for _ in ops]
    lastw, readers, partial = {}, {}, {}
    memw, memr = {}, {}
    for i, o in enumerate(ops):
        d = {}
        def dep(j, l):
            if j != i: d[j] = max(d.get(j, 0), l)
        for v in o.r:
            for j in partial.get(v, []): dep(j, ops[j].lat)
            if v in lastw: dep(lastw[v], ops[lastw[v]].lat)
        for v in o.w:
            for j in readers.get(v, []): dep(j, 0)
            for j in partial.get(v, []): dep(j, 1)
            if v in lastw: dep(lastw[v], 1)
        for v in o.pw:
            for j in readers.get(v, []): dep(j, 0)
            if v in lastw: dep(lastw[v], 1)
        for v in o.r: readers.setdefault(v, []).append(i)
        for v in o.w: lastw[v] = i; readers[v] = []; partial[v] = []
        for v in o.pw: partial.setdefault(v, []).append(i)
        if o.mem_r:
            for j in memw.get(o.mem_r, []): dep(j, 3)
            memr.setdefault(o.mem_r, []).append(i)
        if o.mem_w:
            for j in memr.get(o.mem_w, []): dep(j, 0)
            memw.setdefault(o.mem_w, []).append(i)
        pred[i] = list(d.items())
    return ops, pred
def is_temp(v): return v not in FIXED and not v.startswith('r') and v != 'flags'
def schedule(kind, ops, pred, rnd, noise, prio, limit, window=6):
    n = len(ops); succ = [[] for _ in ops]; left = [0]*n
    for i, p in enumerate(pred):
        left[i] = len(p)
        for j, l in p: succ[j].append((i, l))
    uses = {}
    for o in ops:
        for v in set(o.r) | set(o.w) | set(o.pw):
            if is_temp(v): uses[v] = uses.get(v, 0) + 1
    reg, free, group = {}, set(POOL), {}
    if kind != 'one':
        reg['E0'], reg['E1'] = 'q6', 'q7'; free -= {'q6', 'q7'}
    ready = {i: 0 for i in range(n) if left[i] == 0}
    pr = [prio[i] + rnd.random()*noise for i in range(n)]
    order, t, stuck = [], 0, 0
    line = sorted(range(n), key=lambda i: -pr[i]); front = 0; done = [False]*n
    while len(order) < n:
        slots, qd, used = 2, 2, set(); any_ = False
        while slots:
            best = None
            for i, at in ready.items():
                if at > t: continue
                o = ops[i]; p = o.pipe
                if p == 'q' and qd < 2 or p == 'd' and qd < 1 or p in 'ls' and p in used: continue
                new = [v for v in o.w + o.pw if is_temp(v) and v not in reg]
                if new:
                    v = new[0]; dying = [reg[u] for u in set(o.r) if is_temp(u) and uses[u] == 1]
                    if kind == 'two' and v in ('B0', 'B1'):
                        want = 'q6' if v == 'B0' else 'q7'
                        if want not in free and want not in dying: continue
                    elif not free and (not dying or o.pw): continue
                    # The last places are for what comes first.
                    if pr[i] < pr[line[front]] - window*max(0, len(free) + len(dying) - 1): continue
                if best is None or pr[i] > pr[best]: best = i
            if best is None: break
            i = best; o = ops[i]; del ready[i]
            new = [v for v in o.w + o.pw if is_temp(v) and v not in reg]
            inst = dict(reg)
            for v in set(o.r) | set(o.w) | set(o.pw):
                if is_temp(v):
                    uses[v] -= 1
                    if uses[v] == 0 and v in reg and not (kind == 'two' and v in ('B0', 'B1')):
                        free.add(reg.pop(v))
            for v in new:
                if kind == 'two' and v in ('B0', 'B1'): r = 'q6' if v == 'B0' else 'q7'
                else:
                    c = [r for r in free if not (kind == 'two' and r in ('q6', 'q7'))] or list(free)
                    r = rnd.choice(sorted(c))
                free.discard(r); reg[v] = inst[v] = r
            order.append((i, t, inst)); any_ = True; done[i] = True
            while front < n and done[line[front]]: front += 1
            tm[i] = t
            for j, l in succ[i]: left[j] -= 1
            for j, l in succ[i]:
                if left[j] == 0: ready[j] = max(tm[k] + l_ for k, l_ in pred[j])
            slots -= 1
            if o.pipe == 'q': qd = 0
            elif o.pipe == 'd': qd -= 1
            elif o.pipe in 'ls': used.add(o.pipe)
        t += 1; stuck = 0 if any_ else stuck + 1
        if stuck > 12 or t > limit:
            if DEBUG: print(len(order), 'of', n, 't', t, 'reg', reg, 'free', free, 'ready', [(ops[i].text, a) for i, a in ready.items()][:12])
            return None
    return t, order
def work(a):
    global tm
    kind, seed, secs = a; rnd = random.Random(seed*7 + 1); ops, pred = graph(kind); n = len(ops)
    succ = [[] for _ in ops]
    for i, p in enumerate(pred):
        for j, l in p: succ[j].append((i, l))
    height = [0]*n
    for i in reversed(range(n)): height[i] = max([height[j] + max(l, 1) for j, l in succ[i]] or [0])
    rank, count = [], {}
    for o in ops: count[o.sec] = count.get(o.sec, 0) + 1; rank.append(count[o.sec])
    best, end, tries = None, time.time() + secs, 0
    def params():
        first = {'u0': 0, 'u1': rnd.uniform(0, 45), 'c0': rnd.uniform(-10, 50), 'c1': rnd.uniform(0, 80)}
        if kind == 'one': first = {'c0': 0, 'c1': rnd.uniform(0, 30), 'u0': rnd.uniform(10, 45), 'u1': rnd.uniform(30, 90)}
        return first, rnd.uniform(0, .3), [0.0]*n, rnd.uniform(1, 15)
    while time.time() < end:
        tries += 1; tm = {}
        if best is None or rnd.random() < .25: c = params()
        else:
            f, w, x, d = best[2]
            c = ({k: v + rnd.gauss(0, 5)*(rnd.random() < .5) for k, v in f.items()}, max(0, w + rnd.gauss(0, .05)), [v + rnd.gauss(0, 5)*(rnd.random() < .06) for v in x], max(.5, d + rnd.gauss(0, 1)))
        prio = [-(c[0][o.sec] + rank[i]) + c[1]*height[i] + c[2][i] for i, o in enumerate(ops)]
        r = schedule(kind, ops, pred, rnd, rnd.choice([0, 0, 1, 4]), prio, best[0] if best else 400, c[3])
        if r and (best is None or r[0] <= best[0]): best = (r[0], r[1], c)
    return (best[0], best[1], tries) if best else (10**6, None, tries)
def text(kind, order):
    ops, _ = graph(kind); out = []
    for i, t, inst in order:
        o = ops[i]
        def reg(m):
            v, _, part = m.group(1).partition('.'); q = FIXED.get(v) or inst[v]; k = int(q[1:])
            if not part: return q
            if part in ('lo', 'hi'): return f'd{2*k + (part == "hi")}'
            return f's{4*k + int(part[1])}' if not o.text.startswith('vmov r12') else f'd{2*k}[0]'
        if o.text == 'COLLECT':
            out += ['.if \\nth', f'vsri.16 q14, {inst["N"]}, #\\nth', '.else', f'vmov q14, {inst["N"]}', '.endif']; continue
        s = re.sub(r'\{([A-Za-z0-9_.]+)\}', reg, o.text)
        out += ['.if \\fade', s, '.endif'] if o.cond else [s]
    return out
if __name__ == '__main__':
    kind, secs, procs = sys.argv[1], float(sys.argv[2]), int(sys.argv[3])
    ops, _ = graph(kind)
    with Pool(procs) as p: res = p.map(work, [(kind, s, secs) for s in range(procs)])
    res.sort(key=lambda r: r[0]); print(kind, len(ops), 'instructions, cycles:', [r[0] for r in res], 'tries', sum(r[2] for r in res), file=sys.stderr)
    print('\n'.join(text(kind, res[0][1])))
