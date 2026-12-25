"""A list scheduler for a Cortex-A55 with registers given on the way, tried many times in many orders."""
import random, re, time
from multiprocessing import Pool
class Op:
    def __init__(s, text, r='', w='', lat=1, pipe='i', pw=''):
        s.text, s.r, s.w, s.pw, s.lat, s.pipe = text, r.split(), w.split(), pw.split(), lat, pipe
def temp(v): return v.startswith('t_')
def preds(ops):
    pred = [dict() for _ in ops]; lastw, readers, partial = {}, {}, {}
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
    return [list(p.items()) for p in pred]
def schedule(ops, pred, pool, prio, rnd, noise, limit, window):
    n = len(ops); succ = [[] for _ in ops]; left = [len(p) for p in pred]
    for i, p in enumerate(pred):
        for j, l in p: succ[j].append(i)
    uses = {}
    for o in ops:
        for v in set(o.r) | set(o.w) | set(o.pw):
            if temp(v): uses[v] = uses.get(v, 0) + 1
    reg, free = {}, list(pool)
    pr = [prio[i] + rnd.random()*noise for i in range(n)]
    line = sorted(range(n), key=lambda i: -pr[i]); front = 0; done = [False]*n
    ready = {i: 0 for i in range(n) if not left[i]}; tm = {}; order = []; t = 0
    while len(order) < n:
        slots, qd, used = 2, 2, set()
        while slots > 0:
            best = None
            for i, at in ready.items():
                if at > t: continue
                o = ops[i]; p = o.pipe
                if p == 'q' and qd < 2 or p == 'd' and qd < 1 or p in 'lsm' and p in used or p in 'xy' and slots < 2: continue
                new = [v for v in o.w + o.pw if temp(v) and v not in reg]
                if new:
                    dying = sum(1 for u in set(o.r) if temp(u) and uses[u] == 1 and u not in o.pw)
                    if len(free) + dying < len(new) or pr[i] < pr[line[front]] - window*max(0, len(free) + dying - len(new)): continue
                if best is None or pr[i] > pr[best]: best = i
            if best is None: break
            i = best; o = ops[i]; del ready[i]; inst = dict(reg)
            dead = []
            for v in set(o.r) | set(o.w) | set(o.pw):
                if temp(v):
                    uses[v] -= 1
                    if not uses[v] and v in reg: dead.append(v)
            for v in dead: free.append(reg.pop(v))
            for v in o.w + o.pw:
                if temp(v) and v not in inst: r = free.pop(0); reg[v] = inst[v] = r
            for v in list(reg):
                if not uses[v]: free.append(reg.pop(v))
            order.append((i, inst)); done[i] = True; tm[i] = t
            while front < n and done[line[front]]: front += 1
            for j in succ[i]:
                left[j] -= 1
                if not left[j]: ready[j] = max(tm[k] + l for k, l in pred[j])
            if o.pipe == 'x': slots = 0; t += 1
            elif o.pipe == 'y': slots = 0
            else: slots -= 1
            if o.pipe == 'q': qd = 0
            elif o.pipe == 'd': qd -= 1
            elif o.pipe in 'lsm': used.add(o.pipe)
        t += 1
        if t > limit: return None
    return t, order
def work(a):
    make, args, pool, seed, secs = a; rnd = random.Random(seed*13 + 5); ops = make(*args); pred = preds(ops); n = len(ops)
    height = [0]*n; succ = [[] for _ in ops]
    for i, p in enumerate(pred):
        for j, l in p: succ[j].append((i, l))
    for i in reversed(range(n)): height[i] = max([height[j] + max(l, 1) for j, l in succ[i]] or [0])
    best = None; end = time.time() + secs; tries = 0
    while time.time() < end:
        tries += 1
        if best is None or rnd.random() < .2: c = (rnd.uniform(0, 1.5), rnd.uniform(1, 12), [0.0]*n)
        else:
            f, w, x = best[2]; c = (max(0, f + rnd.gauss(0, .1)), max(.3, w + rnd.gauss(0, 1)), [v + rnd.gauss(0, 4)*(rnd.random() < .08) for v in x])
        prio = [height[i] - i*c[0] + c[2][i] for i in range(n)]
        r = schedule(ops, pred, pool, prio, rnd, rnd.choice([0, 0, 1, 4]), best[0] if best else 2000, c[1])
        if r and (best is None or r[0] <= best[0]): best = (r[0], r[1], c)
    return (best[0], best[1], tries) if best else (10**6, None, tries)
def text(ops, order):
    out = []
    for i, inst in order:
        def reg(m):
            v, _, part = m.group(1).partition('.'); v = 't_' + v; q = inst[v]
            if not part: return q
            k = int(q[1:]); return f'd{2*k + (part == "hi")}' if part in ('lo', 'hi') else f's{4*k + int(part[1])}'
        out += re.sub(r'<([A-Za-z0-9_.]+)>', reg, ops[i].text).split('\n')
    return out
def search(make, args, pool, secs, procs):
    with Pool(procs) as p: res = sorted(p.map(work, [(make, args, pool, s, secs) for s in range(procs)]), key=lambda r: r[0])
    return res[0][0], text(make(*args), res[0][1]), sum(r[2] for r in res)
