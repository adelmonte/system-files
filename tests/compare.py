#!/usr/bin/env python3
"""Runs systemd-tmpfiles and etmpfiles on copies of one tree and compares what
they leave behind. As root, and only where the rest of the system can't be
written to; tests/compare.sh sees to that.

  compare.py OLD NEW WORK [SEED COUNT]"""
import os, random, shutil, stat, subprocess, sys, time

OLD, NEW, WORK = sys.argv[1:4]
SEED, COUNT = int(sys.argv[4]), int(sys.argv[5])
DAY = 86400

def look(root):
    seen = {}
    for d, dirs, files in os.walk(root):
        for n in ['.'] + dirs + files if d == root else dirs + files:
            p = os.path.join(d, n)
            s = os.lstat(p)
            what = ''
            if stat.S_ISLNK(s.st_mode): what = os.readlink(p)
            elif stat.S_ISREG(s.st_mode): what = open(p, 'rb').read()
            seen[os.path.relpath(p, root)] = (oct(s.st_mode), s.st_uid, s.st_gid, s.st_rdev, what)
    return seen

def grow(root, rng):
    shutil.rmtree(root, ignore_errors=True)
    os.makedirs(root + '/etc'); os.makedirs(root + '/usr/share/factory/t/fd/sub'); os.makedirs(root + '/t')
    open(root + '/etc/passwd', 'w').write('root:x:0:0::/:/bin/sh\nann:x:700:700::/:/bin/sh\nbob:x:701:701::/:/bin/sh\n')
    open(root + '/etc/group', 'w').write('root:x:0:\nann:x:700:\nbob:x:701:\n')
    for f, m in [('t/ff', 0o640), ('t/fd/one', 0o600), ('t/fd/sub/two', 0o755)]:
        p = f'{root}/usr/share/factory/{f}'; open(p, 'w').write(f); os.chmod(p, m); os.chown(p, 700, 701)
    os.symlink('one', root + '/usr/share/factory/t/fd/ln')
    old = time.time() - 5 * DAY
    paths = ['']
    for _ in range(rng.randint(3, 14)):
        base = rng.choice(paths); n = rng.choice(NAMES); rel = f'{base}/{n}'; p = f'{root}/t{rel}'
        if os.path.lexists(p): continue
        k = rng.random()
        if k < .45: os.mkdir(p); paths.append(rel)
        elif k < .8: open(p, 'w').write(rng.choice(['', 'text', 'longer text\n']))
        elif k < .92: os.symlink(rng.choice(['a', '../b', 'c', 'fd', 'nowhere', '../t', '..'] + ['/t/c', '/etc', '/t'] * (rng.random() < ABS)), p)
        else: os.mkfifo(p)
        if not os.path.islink(p): os.chmod(p, rng.choice([0o755, 0o700, 0o644, 0o600, 0o000, 0o1777, 0o2750, 0o4755, 0o444]))
        if rng.random() < .3: os.lchown(p, rng.choice([700, 701]), rng.choice([700, 701]))
    for d, dirs, files in os.walk(root + '/t', topdown=False):
        for n in dirs + files:
            if rng.random() < .6: os.utime(os.path.join(d, n), (old, old), follow_symlinks=False)

ABS = float(os.environ.get('ABS', 0))
NAMES = ['a', 'b', 'c', '.h', 'ab', 'fd', 'ff']

def lines(rng):
    out = []
    for _ in range(rng.randint(1, 7)):
        p = '/t/' + '/'.join(rng.choice(NAMES) for _ in range(rng.randint(1, 3)))
        if rng.random() < .35: p = p.rsplit('/', 1)[0] + '/' + rng.choice(['*', 'a*', '?', '[ab]', '.*', '{a,fd}'])
        plain = '/t/' + '/'.join(rng.choice(NAMES) for _ in range(rng.randint(1, 3)))
        mode = rng.choice(['-', '-', '0755', '0600', '2750', '~0777', ':0711', '4755', '1777'])
        u, g = (rng.choice(['-', '-', 'ann', 'bob', ':ann', '0', '700']) for _ in 'ug')
        age = rng.choice(['-', '-', '0', '3d', 'mM:3d', 'mM:3d', '~mM:3d', 'aAmM:9d', 'mM:0'])
        t = rng.choice(['f', 'f', 'f+', 'w', 'w+', 'd', 'd', 'd', 'D', 'e', 'q', 'p', 'p+', 'L', 'L+', 'L?', 'c', 'C', 'C', 'C+', 'x', 'X', 'r', 'R', 'z', 'z', 'Z', 'f=', 'd=', 'L=', 'p=', 'c+'])
        k = t[0]
        arg = {'f': rng.choice(['-', 'new', 'n\\x20l\\n']), 'w': rng.choice(['longer than what was there', 'W W W W W W W W']), 'L': rng.choice(['-', 'ff', '/t/a', '/none']), 'c': '1:3',
               'C': rng.choice(['-', '/usr/share/factory/t/fd', '/usr/share/factory/t/ff', '/none'])}.get(k, '-')
        if k not in 'dDeqCxXrR': age = '-'
        if k == 'r': age = age.lstrip('~')
        if k == 'e' and mode == u == g == age == '-': mode = '0755'
        out.append(f'{t} {p if k in "wexXrRzZ" else plain} {mode} {u} {g} {age} {arg}')
    return out

bad = codes = 0
rng0 = random.Random(SEED)
for i in range(COUNT):
    seed = rng0.getrandbits(48); rng = random.Random(seed)
    grow(f'{WORK}/base', rng); conf = lines(rng)
    ops = rng.choice([['--create'], ['--create'], ['--remove'], ['--clean'], ['--clean'], ['--create', '--remove', '--boot']])
    if os.environ.get('OPS'): ops = os.environ['OPS'].split()
    res = []
    # Created times count for cleaning unless a line says otherwise; copies are new.
    for tool, name in (OLD, 'old'), (NEW, 'new'):
        r = f'{WORK}/{name}'; shutil.rmtree(r, ignore_errors=True)
        subprocess.run(['cp', '-a', f'{WORK}/base', r], check=True)
        os.makedirs(r + '/etc/tmpfiles.d'); open(r + '/etc/tmpfiles.d/x.conf', 'w').write('\n'.join(conf) + '\n')
        p = subprocess.run([tool, f'--root={r}', *ops], capture_output=True, text=True)
        res.append((look(r), p.returncode, p.stderr))
    a, b = res
    diff = {k: (a[0].get(k), b[0].get(k)) for k in sorted(a[0].keys() | b[0].keys()) if a[0].get(k) != b[0].get(k)}
    if (a[1] == 0) != (b[1] == 0):
        codes += 1
        if os.environ.get('CODES') and codes <= int(os.environ['CODES']): print('--- exit', a[1], b[1], '\n  old', a[2].strip()[:300], '\n  new', b[2].strip()[:300])
    if diff:
        bad += 1
        if os.environ.get('KEEP') == str(i): subprocess.run(['find', f'{WORK}/base/t', '-printf', '%P %y %m %U:%G %TF %AF -> %l\n'])
        if bad <= int(os.environ.get('SHOW', 6)):
            print(f'--- case {i} {" ".join(ops)}'); print('\n'.join('  ' + l for l in conf))
            for k, (x, y) in diff.items(): print(f'  {k}\n     old {x}\n     new {y}')
            print('  old says:', a[2].strip().replace('\n', ' | ')[:600]); print('  new says:', b[2].strip().replace('\n', ' | ')[:600])
print(f'seed {SEED}: {COUNT} cases, {bad} differ, {codes} with only one of the two failing')
sys.exit(bad > 0)
