"""WavPack's predictors: src/wavpack/arm32.rs."""
import sched
from sched import Op
# r0 the frame, r1 the end, r2 the delta, r3 and r4 the weights; r5 to r8 what terms 17 and 18 look back at.
W = ('r3', 'r4')
def rest(o, c, p, x, off, step=''):
    """From the prediction in p and the residual in x to the sample, which is stored."""
    w = W[c]; t, a = f't_t{off}', f't_a{off}'; T, A = f'<t{off}>', f'<a{off}>'
    P = f'<{p[2:]}>' if p.startswith('t_') else p; X = f'<{x[2:]}>' if x.startswith('t_') else x
    o(f'smmulr {A}, {P}, {w}', f'{p} {w}', a, 3, 'm')
    o(f'eor {T}, {X}, {P}', f'{x} {p}', t)
    u = f't_u{off}'; U = f'<u{off}>'
    o(f'eor {U}, r2, {T}, asr #31', f'{t}', u, 2); o(f'sub {U}, {U}, {T}, asr #31', f'{u} {t}', u, 2)
    o(f'cmp {X}, #0\ncmpne {P}, #0\nqaddne {w}, {w}, {U}', f'{x} {p} {u} {w}', f'{w} flags', 2, 'x')
def make(term, n):
    ops = []; o = lambda *a: ops.append(Op(*a))
    if term in (17, 18):
        hist = [('r5', 'r6'), ('r7', 'r8')]
        for f in range(2):
            for c in range(n):
                a, b = hist[c] if f == 0 else hist[c][::-1]; k = f'{f}{c}'; p, P = f't_p{k}', f'<p{k}>'
                if term == 17: o(f'rsb {P}, {b}, {a}, lsl #1', f'{a} {b}', p, 2)
                else:
                    o(f'add {P}, {a}, {a}, lsl #1', a, p, 2); o(f'sub {P}, {P}, {b}', f'{p} {b}', p); o(f'asr {P}, {P}, #1', p, p); o(f'bic {P}, {P}, #3', p, p)
                o(f'ldr {b}, [r0, #{8*f + 4*c}]', '', b, 3, 'l'); rest(o, c, p, b, k)
                o(f'add {b}, {b}, <a{k}>, lsl #2', f'{b} t_a{k}', b, 2); o(f'str {b}, [r0, #{8*f + 4*c}]', b, '', 1, 's')
    elif term > 0:
        for c in range(n):
            o(f'ldr <p{c}>, [r0, #-8*\\\\term+{4*c}]', '', f't_p{c}', 3, 'l'); o(f'ldr <x{c}>, [r0, #{4*c}]', '', f't_x{c}', 3, 'l'); rest(o, c, f't_p{c}', f't_x{c}', c)
            o(f'add <x{c}>, <x{c}>, <a{c}>, lsl #2', f't_x{c} t_a{c}', f't_x{c}', 2); o(f'str <x{c}>, [r0, #{4*c}]', f't_x{c}', '', 1, 's')
    else:
        # r5 and r6 are the channels' last samples.
        last = ('r5', 'r6')
        def one(c, p):
            o(f'ldr <x{c}>, [r0, #{4*c}]', '', f't_x{c}', 3, 'l'); rest(o, c, p, f't_x{c}', c)
            w = W[c]; o(f'cmp {w}, #0x40000000\nmovgt {w}, #0x40000000\ncmn {w}, #0x40000000\nmovlt {w}, #0xc0000000', w, f'{w} flags', 2, 'x')
            o(f'add <y{c}>, <x{c}>, <a{c}>, lsl #2', f't_x{c} t_a{c}', f't_y{c}', 2); o(f'str <y{c}>, [r0, #{4*c}]', f't_y{c}', '', 1, 's')
        if term == -1: one(0, 'r6'); one(1, 't_y0'); o('mov r6, <y1>', 't_y1', 'r6')
        elif term == -2: one(1, 'r5'); one(0, 't_y1'); o('mov r5, <y0>', 't_y0', 'r5')
        else: one(0, 'r6'); one(1, 'r5'); o('mov r6, <y1>', 't_y1', 'r6'); o('mov r5, <y0>', 't_y0', 'r5')
    return ops
if __name__ == '__main__':
    for term, n in ((17, 2), (18, 2), (1, 2), (-1, 2), (-2, 2), (-3, 2), (17, 1), (18, 1), (1, 1)):
        pool = ['r9', 'r10', 'r11', 'r12', 'lr'] if term > 8 else ['r5', 'r6', 'r7', 'r8', 'r9', 'r10', 'r11', 'r12', 'lr'] if term > 0 else ['r7', 'r8', 'r9', 'r10', 'r11', 'r12', 'lr']
        if n == 1 and term > 8: pool += ['r7', 'r8']
        cycles, text, tries = sched.search(make, (term, n), pool, 3.5, 7)
        frames = 2 if term > 8 else 1
        print(f'\n# term {term}, {n} channels: {cycles/frames/n} cycles a sample foretold, {tries} tries', *text, sep='\n', flush=True)
