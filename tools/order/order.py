#!/usr/bin/env python3
"""order.py list | time [loops] | find <loop> [seconds]. See README.md."""
import multiprocessing, os, sys
import dst, rice, sched, wavpack, words
LOOPS = {**wavpack.LOOPS, **words.LOOPS, **rice.LOOPS, **dst.LOOPS}
def report(name, what, t): print(f'{name}: {what}, {t[0]:.2f} cycles {LOOPS[name].unit} on the small core, {t[1]:.2f} on the large', file=sys.stderr, flush=True)
def find(name, secs):
    loop = LOOPS[name]; n = max(1, (os.cpu_count() or 2) - 1)
    with multiprocessing.Pool(n) as p: found = p.map(sched.many, [(loop.make, loop.args, loop.pool, s, secs*.3, loop.tail, max(20, 240//n)) for s in range(n)], 1)
    best, _, first, tried = sched.climb([c for r in found for c in r], lambda ts: [t[0] for t in loop.time(ts)], secs*.7)
    lines = [l[0] for l in best]; now, new = loop.time([loop.present(), '\n'.join(lines)])
    report(name, 'at present', now); report(name, f'best of {tried}', new); print(loop.rust(lines), end='')
if __name__ == '__main__':
    a = sys.argv[1:]
    if a[:1] == ['time']:
        for name in a[1:] or LOOPS: report(name, 'at present', LOOPS[name].time([LOOPS[name].present()])[0])
    elif a[:1] == ['find'] and len(a) > 1 and a[1] in LOOPS: find(a[1], float(a[2]) if len(a) > 2 else 60)
    else: print(__doc__, *LOOPS, sep='\n')
