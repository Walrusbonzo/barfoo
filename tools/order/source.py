"""Lines of assembly to those of a Rust macro and back."""
import re
def quoted(line, names):
    """A line for `concat!`; `names` says what stands for each {name}."""
    parts = []
    for p in re.split(r'(\{\w+\})', line.replace('{{', '\1').replace('}}', '\2')):
        for q in names.get(p, ['"' + p.replace('\1', '{{').replace('\2', '}}') + '"'] if p else []):
            if parts and q[0] == '"' and parts[-1][0] == '"': parts[-1] = parts[-1][:-1] + q[1:]
            else: parts.append(q)
    if parts[-1][0] == '"': parts[-1] = parts[-1][:-1] + '\\n"'
    else: parts.append('"\\n"')
    return ', '.join(parts) + ','
def unquoted(rust, names):
    """The lines of assembly in a `concat!`."""
    flat = lambda s: ''.join(p[1:-1] if p[0] == '"' else '\3' + p for p in re.findall(r'"[^"]*"|[^\s,"][^,"]*(?:\([^)]*\))?', s))
    out = flat(rust).replace('{{', '\1').replace('}}', '\2')
    for name, parts in sorted(names.items(), key=lambda n: -len(''.join(n[1]))): out = out.replace(flat(', '.join(parts)).replace('\3{', '\3{'), name)
    assert '\3' not in out, re.findall('\3[^\\n]*', out)[:3]
    return [l.strip().replace('\1', '{{').replace('\2', '}}') for l in out.split('\\n') if l.strip()]
def literals(rust): return [l for l in re.findall(r'^\s*"(.*)"$', rust, re.M)]
