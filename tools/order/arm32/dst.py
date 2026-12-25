#!/usr/bin/env python3
"""Orders two bits of DST's loop and half of a channel's additions. dst.py <a|b> <seconds> <processes>"""
import dsd, random, sys, time
from dsd import Op
from multiprocessing import Pool
dsd.is_temp = lambda v: v.startswith('t_')
dsd.FIXED = {}
def unit(kind):
    ops = []
    def o(text, r='', w='', **k):
        ops.append(Op(text, r.split(), w.split(), **{'lat': 1, 'pipe': 'i', **k}))
    # The additions: r11 is the row, r12 the sums.
    adds = []
    def a(text, r='', w='', **k): adds.append(Op(text, r.split(), w.split(), **k))
    if kind == 'a':
        a('ldr r11, [sp, #\\s]', 'newest', 'r11', lat=3, pipe='l')
        a('ubfx r11, r11, #\\back, #4', 'r11', 'r11', lat=1, pipe='i')
        a('ldr r12, [sp, #\\s+24]', '', 'r12', lat=3, pipe='l')
        a('add r11, r12, r11, lsl #8', 'r11 r12', 'r11', lat=2, pipe='i')
        a('ldr r12, [sp, #48]', '', 'r12', lat=3, pipe='l')
        a('add r12, r12, #\\sums', 'r12', 'r12', lat=1, pipe='i')
    for q in range(*((0, 7) if kind == 'a' else (7, 15))):
        for part, at in (('lo', 0), ('hi', 8)):
            adds.append(Op(f'vldr {{t_r{q}.{part}}}, [r11, #{16*q + at}]', ['r11'], [], [f't_r{q}'], lat=3, pipe='l'))
        if q < 14:
            for part, at in (('lo', 0), ('hi', 8)):
                adds.append(Op(f'vldr {{t_s{q}.{part}}}, [r12, #{24 + 16*q + at}]', ['r12'], [], [f't_s{q}'], lat=3, pipe='l'))
            adds.append(Op(f'vadd.i16 {{t_r{q}}}, {{t_r{q}}}, {{t_s{q}}}', [f't_r{q}', f't_s{q}'], [f't_r{q}'], lat=2, pipe='q'))
        for part, at in (('lo', 0), ('hi', 8)):
            adds.append(Op(f'vstr {{t_r{q}.{part}}}, [r12, #{24 + 16*q + at}]', ['r12', f't_r{q}'], pipe='s', lat=1))
    # Fill the code up to 24 bits or more: a bit takes eight at most and looks at twelve.
    o('ldr r9, [r5]', 'r5', 'r9', lat=3, pipe='l'); o('rev r9, r9', 'r9', 'r9')
    o('eor r10, r4, #31', 'r4', 'r10'); o('add r5, r5, r10, lsr #3', 'r5 r10', 'r5', lat=2)
    o('lsr r9, r9, r4', 'r9 r4', 'r9'); o('orr r4, r4, #24', 'r4', 'r4'); o('orr r3, r3, r9', 'r3 r9', 'r3')
    for i, (H, N) in enumerate((('r7', 'r8'), ('r8', 'r7'))):
        o('ubfx r9, r2, #27, #1', 'r2', 'r9'); o('orr r9, r9, r2, lsr #28', 'r9 r2', 'r9', lat=2)
        o('mul r9, r9, r6', 'r9 r6', 'r9', lat=3, pipe='m')
        o(f'ldr {N}, [sp, #\\n{i}]', 'newest', N, lat=3, pipe='l')
        o(f'orn r10, {N}, #255', N, 'r10'); o(f'ubfx lr, {N}, #8, #8', N, 'lr')
        o('ldrsh r10, [r0, r10, lsl #1]', 'r0 r10', 'r10', lat=3, pipe='l'); o('ldrsh lr, [r0, lr, lsl #1]', 'r0 lr', 'lr', lat=3, pipe='l')
        o('add r10, r10, lr', 'r10 lr', 'r10'); o(f'ldrsh lr, [r1, #\\k{i}]', 'r1', 'lr', lat=3, pipe='l')
        o('add r10, r10, lr', 'r10 lr', 'r10')
        o('sub r2, r2, r9', 'r2 r9', 'r2')
        # 1 where the code is below the split. The interval and the code are what is on its side.
        o(f'cmp r3, r2\nitte hs\nsubhs r3, r3, r2\nmovhs r2, r9\neorlo {H}, {H}, #1', f'r3 r2 r9 {H}', f'r3 r2 {H} flags', pipe='x', lat=1)
        o(f'str {H}, [sp, #\\c{i}]', H, 'newest', pipe='s')
        o('clz r9, r2', 'r2', 'r9'); o('lsl r2, r2, r9', 'r2 r9', 'r2'); o('lsl r3, r3, r9', 'r3 r9', 'r3'); o('sub r4, r4, r9', 'r4 r9', 'r4')
        o('sxth r10, r10', 'r10', 'r10')
        o(f'cmn r10, r10\nadc {N}, {N}, {N}\nit hs\nrsbhs r10, r10, #0', f'r10 {N}', f'r10 {N} flags', pipe='x', lat=1)
        o('usat r10, #6, r10, asr #3', 'r10', 'r10', lat=2); o('orr r10, r10, #128', 'r10', 'r10')
        o('ldr r6, [r0, r10, lsl #2]', 'r0 r10', 'r6', lat=3, pipe='l')
        # Of the next channel.
        o(f'add r0, r0, #\\t{i}', 'r0', 'r0'); o(f'add r1, r1, #\\u{i}', 'r1', 'r1')
    # The newest bits are read before new ones come.
    return adds, ops
def graph(kind):
    adds, bits = unit(kind); ops = adds + bits; n = len(ops); pred = [dict() for _ in ops]
    lastw, readers, partial = {}, {}, {}
    for i, o in enumerate(ops):
        def dep(j, l):
            if j != i: pred[i][j] = max(pred[i].get(j, 0), l)
        for v in o.r:
            for j in partial.get(v, []): dep(j, ops[j].lat)
            if v in lastw: dep(lastw[v], ops[lastw[v]].lat)
        for v in o.w:
            for j in readers.get(v, []): dep(j, 0)
            for j in partial.get(v, []): dep(j, 1)
            if v in lastw: dep(lastw[v], 1)
        for v in o.pw:
            if v in lastw: dep(lastw[v], 1)
        for v in o.r: readers.setdefault(v, []).append(i)
        for v in o.w: lastw[v] = i; readers[v] = []; partial[v] = []
        for v in o.pw: partial.setdefault(v, []).append(i)
    return ops, [list(p.items()) for p in pred]
def schedule(ops, pred, rnd, noise, prio, limit, window):
    n = len(ops); succ = [[] for _ in ops]; left = [len(p) for p in pred]
    for i, p in enumerate(pred):
        for j, l in p: succ[j].append(i)
    uses = {}
    for o in ops:
        for v in set(o.r) | set(o.w) | set(o.pw):
            if dsd.is_temp(v): uses[v] = uses.get(v, 0) + 1
    reg, free = {}, {f'q{i}' for i in range(8)} | {f'q{i}' for i in range(8, 16)}
    pr = [prio[i] + rnd.random()*noise for i in range(n)]
    line = sorted(range(n), key=lambda i: -pr[i]); front = 0; done = [False]*n
    ready = {i: 0 for i in range(n) if not left[i]}; tm = {}; order = []; t = busy = 0
    while len(order) < n:
        slots, qd, used = 2, True, set()
        while slots:
            best = None
            for i, at in ready.items():
                if at > t: continue
                o = ops[i]; p = o.pipe
                if p == 'q' and not qd or p in 'lsm' and p in used or p == 'x' and slots < 2: continue
                new = [v for v in o.w + o.pw if dsd.is_temp(v) and v not in reg]
                if new and (not free or pr[i] < pr[line[front]] - window*max(1, len(free))): continue
                if best is None or pr[i] > pr[best]: best = i
            if best is None: break
            i = best; o = ops[i]; del ready[i]
            for v in o.w + o.pw:
                if dsd.is_temp(v) and v not in reg: r = min(free, key=lambda r: int(r[1:])); free.discard(r); reg[v] = r
            inst = dict(reg)
            for v in set(o.r) | set(o.w) | set(o.pw):
                if dsd.is_temp(v):
                    uses[v] -= 1
                    if not uses[v]: free.add(reg.pop(v))
            order.append((i, t, inst)); done[i] = True; tm[i] = t
            while front < n and done[line[front]]: front += 1
            for j in succ[i]:
                left[j] -= 1
                if not left[j]: ready[j] = max(tm[k] + l for k, l in pred[j])
            if o.pipe == 'x': slots = 0; t += 1
            else: slots -= 1
            if o.pipe == 'q': qd = False
            elif o.pipe in 'lsm': used.add(o.pipe)
        t += 1
        if t > limit: return None
    return t, order
def work(a):
    kind, seed, secs = a; rnd = random.Random(seed*13 + 5); ops, pred = graph(kind); n = len(ops)
    height = [0]*n; succ = [[] for _ in ops]
    for i, p in enumerate(pred):
        for j, l in p: succ[j].append((i, l))
    for i in reversed(range(n)): height[i] = max([height[j] + max(l, 1) for j, l in succ[i]] or [0])
    na = len(unit(kind)[0]); best = None; end = time.time() + secs; tries = 0
    while time.time() < end:
        tries += 1
        if best is None or rnd.random() < .2: c = (rnd.uniform(.2, 2), rnd.uniform(-20, 40), rnd.uniform(1, 12), [0.0]*n)
        else:
            f, g, w, x = best[2]; c = (max(.05, f + rnd.gauss(0, .1)), g + rnd.gauss(0, 4), max(.5, w + rnd.gauss(0, 1)), [v + rnd.gauss(0, 4)*(rnd.random() < .06) for v in x])
        prio = [(-i*c[0] + c[1] if i < na else height[i]) + c[3][i] for i in range(n)]
        r = schedule(ops, pred, rnd, rnd.choice([0, 0, 1, 4]), prio, best[0] if best else 400, c[2])
        if r and (best is None or r[0] <= best[0]): best = (r[0], r[1], c)
    return best[0], best[1], tries
def text(kind, order):
    import re
    ops, _ = graph(kind); out = []
    for i, t, inst in order:
        def reg(m):
            v, _, part = m.group(1).partition('.'); k = int(inst[v][1:])
            return inst[v] if not part else f'd{2*k + (part == "hi")}'
        out += re.sub(r'\{([A-Za-z0-9_.]+)\}', reg, ops[i].text).split('\n')
    return out
if __name__ == '__main__':
    kind, secs, procs = sys.argv[1], float(sys.argv[2]), int(sys.argv[3])
    with Pool(procs) as p: res = sorted(p.map(work, [(kind, s, secs) for s in range(procs)]), key=lambda r: r[0])
    print(kind, len(graph(kind)[0]), 'instructions for two bits, cycles:', [r[0] for r in res], 'tries', sum(r[2] for r in res), file=sys.stderr)
    print('\n'.join(text(kind, res[0][1])))
