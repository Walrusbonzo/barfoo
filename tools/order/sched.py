"""Orders of instructions for a Cortex-A55: a list scheduler that gives out registers on the way, tried many times over,
and a climb from its best orders by the times they really take. See README.md."""
import random, re, time
from multiprocessing import Pool
# What can't go together, by measurement on a Cortex-A55: l loads, L loads into a lane, h shifts by a register,
# m multiplications, M those that add too, s stores, P stores of two registers, v whole vectors, S stores of them
CLASH = {p for a, b in (l.split() for l in ('l lL', 'L L', 'h hMP', 'm mMS', 'M MPS', 'P PsS', 's sS', 'S S', 'v vLS', 'L S')) for q in b for p in (a+q, q+a)}
class Op:
    """An instruction: what it reads and writes, by name, `t_x` being a register to be found (`t_V` a vector) and `x+1` one
    that is wanted a cycle early; the cycles to its result; its kind, as in CLASH, or i, or x or y for a cycle to itself.
    In its text a register to be found is <x:w>, the letter being the form it has there."""
    def __init__(s, text, r='', w='', lat=1, pipe='i', pw=''):
        s.text, s.w, s.pw, s.lat, s.pipe = text, w.split(), pw.split(), lat, pipe
        s.early = {v[:-2] for v in r.split() if v.endswith('+1')}; s.r = [v[:-2] if v.endswith('+1') else v for v in r.split()]
def temp(v): return v.startswith('t_')
def preds(ops):
    pred = [dict() for _ in ops]; lastw, readers, partial = {}, {}, {}
    for i, o in enumerate(ops):
        def dep(j, l):
            if j != i: pred[i][j] = max(pred[i].get(j, 0), l)
        for v in o.r:
            for j in partial.get(v, []): dep(j, ops[j].lat + (v in o.early))
            if v in lastw: dep(lastw[v], ops[lastw[v]].lat + (v in o.early))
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
    reg, free = {}, {k: [r for r in pool if (r[0] == 'v') == (k == 'v')] for k in 'xv'}
    kind = lambda v: 'v' if v.startswith('t_V') else 'x'
    pr = [prio[i] + rnd.random()*noise for i in range(n)]
    line = sorted(range(n), key=lambda i: -pr[i]); front = 0; done = [False]*n
    ready = {i: 0 for i in range(n) if not left[i]}; tm = {}; order = []; t = 0
    while len(order) < n:
        slots, used = 2, []
        while slots > 0:
            best = None
            for i, at in ready.items():
                if at > t: continue
                o = ops[i]; p = o.pipe
                if p in 'xy' and slots < 2 or any(p + q in CLASH for q in used): continue
                new = [v for v in o.w + o.pw if temp(v) and v not in reg]
                if new:
                    K = kind(new[0]); room = len(free[K]) + sum(1 for u in set(o.r) if temp(u) and kind(u) == K and uses[u] == 1 and u not in o.pw) - len(new)
                    if room < 0 or pr[i] < pr[line[front]] - window*room: continue
                if best is None or pr[i] > pr[best]: best = i
            if best is None: break
            i = best; o = ops[i]; del ready[i]; inst = dict(reg)
            dead = []
            for v in set(o.r) | set(o.w) | set(o.pw):
                if temp(v):
                    uses[v] -= 1
                    if not uses[v] and v in reg: dead.append(v)
            for v in dead: free[kind(v)].append(reg.pop(v))
            for v in o.w + o.pw:
                if temp(v) and v not in inst: r = free[kind(v)].pop(0); reg[v] = inst[v] = r
            for v in list(reg):
                if not uses[v]: free[kind(v)].append(reg.pop(v))
            order.append((i, inst)); done[i] = True; tm[i] = t
            while front < n and done[line[front]]: front += 1
            for j in succ[i]:
                left[j] -= 1
                if not left[j]: ready[j] = max(tm[k] + l for k, l in pred[j])
            if o.pipe == 'x': slots = 0; t += 1
            elif o.pipe == 'y': slots = 0
            else: slots -= 1
            used.append(o.pipe)
        t += 1
        if t > limit: return None
    return t, order
def cyclic(ops, order, tail=(), rounds=6):
    """Cycles a round when the instructions run in this order again and again, with `tail` after each round."""
    seq = [ops[i] for i, _ in order] + list(tail); names = [inst for _, inst in order] + [{}]*len(tail)
    # by register, as they are given
    if not hasattr(seq[0], 'none'):
        rs = []
        for o, inst in zip(seq, names):
            g = lambda v: inst.get(v, v)
            rs.append(([(g(v), v in o.early) for v in o.r], [g(v) for v in o.w], [g(v) for v in o.pw], o.lat, o.pipe))
    ready = {}; t = 0; slots = 2; used = []; marks = []
    for _ in range(rounds):
        for r, w, pw, lat, p in rs:
            at = t
            for v, e in r:
                x = ready.get(v, 0) + e
                if x > at: at = x
            if at > t: t = at; slots = 2; used = []
            while slots < (2 if p in 'xy' else 1) or any(p + q in CLASH for q in used): t += 1; slots = 2; used = []
            for v in w: ready[v] = t + lat
            for v in pw: ready[v] = max(ready.get(v, 0), t + lat)
            used.append(p)
            if p == 'x': t += 1; slots = 1; used = []; 
            elif p == 'y': slots = 0
            else: slots -= 1
        marks.append(t)
    return (marks[-1] - marks[1])/(rounds - 2)
def lines(ops, order):
    """Every instruction with the registers it reads, writes, and writes a part of."""
    g = lambda i, vs: tuple(sorted({i.get(v, v) for v in vs}))
    return tuple((t, g(i, ops[k].r), g(i, ops[k].w)) for t, (k, i) in zip(text(ops, order), order))
KEEP = []
def many(a):
    """The best few orders, all different, that a search came by."""
    make, args, pool, seed, secs, tail, want = a; KEEP.clear(); work(a[:6]); ops = make(*args); out = {}
    for cost, order in sorted(KEEP, key=lambda k: k[0]):
        out.setdefault(lines(ops, order), cost)
        if len(out) == want: break
    return out
def work(a):
    make, args, pool, seed, secs, tail = a; rnd = random.Random(seed*13 + 5); ops = make(*args); pred = preds(ops); n = len(ops)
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
        r = schedule(ops, pred, pool, prio, rnd, rnd.choice([0, 0, 1, 4]), best[3] + 6 if best else 2000, c[1])
        if r:
            cost = cyclic(ops, r[1], tail)
            KEEP.append((cost, r[1]))
            if len(KEEP) > 4000: KEEP.sort(key=lambda k: k[0]); del KEEP[400:]
            if best is None or cost <= best[0]: best = (cost, r[1], c, r[0])
    return (best[0], best[1], tries) if best else (10**6, None, tries)
def text(ops, order):
    out = []
    for i, inst in order:
        def reg(m):
            v, _, kind = m.group(1).partition(':'); return kind + inst['t_' + v][1:]
        out += re.sub(r'<([A-Za-z0-9_:]+)>', reg, ops[i].text).split('\n')
    return out
def legal(seq, i, rnd):
    """Moves instruction i to somewhere its registers let it go."""
    _, r, w = seq[i]; r, w = set(r), set(w)
    ok = lambda o: not (w & set(o[1]) or w & set(o[2]) or r & set(o[2]))
    a = i
    while a > 0 and ok(seq[a-1]): a -= 1
    b = i
    while b < len(seq)-1 and ok(seq[b+1]): b += 1
    to = rnd.randint(max(a, i-12), min(b, i+12)); s = list(seq); s.insert(to, s.pop(i)); return s
def climb(starts, timer, secs, width=300, seed=1):
    rnd = random.Random(seed); end = time.time() + secs; seen = {}
    def measure(cs):
        cs = [c for c in {tuple(c) for c in cs} if c not in seen]
        for c, t in zip(cs, timer(['\n'.join(l[0] for l in c) for c in cs])): seen[c] = t
    measure(starts); first = min(seen.values()); n = 0
    while time.time() < end:
        top = sorted(seen, key=lambda c: seen[c])[:12]; cs = []
        for _ in range(width):
            c = list(rnd.choice(top[:3] if rnd.random() < .5 else top))
            for _ in range(rnd.choice([1, 1, 2, 3, 5])): c = legal(c, rnd.randrange(len(c)), rnd)
            cs.append(c)
        measure(cs); n += 1
    best = min(seen, key=lambda c: seen[c]); return best, seen[best], first, len(seen)
