"""FLAC's and DTS's Rice codes: src/flac/rice32.rs."""
import sched
from sched import Op
# r0 where the values go, r1 how many groups, r2 the data, r3 the next bit, r4 k, r5 k + 1, r6 32 - k, r7 the most zeros
def make():
    ops = []; o = lambda *a: ops.append(Op(*a))
    for i in range(4):
        w, z = f't_w{i}', f't_z{i}'; W, Z = f'<w{i}>', f'<z{i}>'
        o(f'lsr {W}, r3, #3', 'r3', w); o(f'ldr {W}, [r2, {W}]', w, w, 3, 'l'); o(f'and {Z}, r3, #7', 'r3', z)
        o(f'rev {W}, {W}', w, w); o(f'lsl {W}, {W}, {Z}', f'{w} {z}', w); o(f'clz {Z}, {W}', w, z)
        o(f'cmp {Z}, r7\nbhi 3f', z, 'flags', 1, 'x')
        o('add r3, r3, r5', 'r3', 'r3'); o(f'add r3, r3, {Z}', f'r3 {z}', 'r3')
        # The number after the stop bit, and the zeros above it.
        o(f'lsl {W}, {W}, {Z}', f'{w} {z}', w); o(f'lsl {W}, {W}, #1', w, w); o(f'lsr {W}, {W}, r6', w, w)
        o(f'orr {W}, {W}, {Z}, lsl r4', f'{w} {z}', w, 2)
        o(f'lsrs {W}, {W}, #1\nmvncs {W}, {W}', w, f'{w} flags', 1, 'x'); o(f'str {W}, [r0, #{4*i}]', w, '', 1, 's')
    return ops
if __name__ == '__main__':
    c, t, n = sched.search(make, (), ['r8', 'r10', 'r11', 'r12', 'lr'], 20, 7)
    print(f'# {c/4} cycles a code foretold, {n} tries', *t, sep='\n')
