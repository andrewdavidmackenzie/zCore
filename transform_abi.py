#!/usr/bin/env python3
"""Transform zircon-abi's unsafe syscall wrappers into safe, typed ones.

Every wrapper has the uniform shape:
    pub unsafe fn zx_foo(params) -> ZxStatus {
        syscallN(crate::consts::SYS_FOO, p1 as u64, p2 as u64, ...)
    }

We parse params + the call args, apply the typed-signature rules, and
REGENERATE the whole function deterministically:

    pub fn zx_foo(typed_params) -> ZxStatus {
        // SAFETY: all pointer arguments are derived from live references
        // or slices; the kernel accesses only within their extents.
        unsafe {
            syscallN(crate::consts::SYS_FOO, <mapped args>)
        }
    }
"""
import re

SRC = 'zCore/zircon-abi/src/syscall.rs'

NULLABLE = {
    ('zx_channel_read', 'actual_bytes'),
    ('zx_channel_read', 'actual_handles'),
    ('zx_channel_read_etc', 'actual_bytes'),
    ('zx_channel_read_etc', 'actual_handles'),
    ('zx_socket_read', 'actual'),
    ('zx_fifo_read', 'actual'),
    ('zx_object_wait_one', 'observed'),
}

SIZE_HINT = re.compile(r'^(num_\w+|\w*_size|\w*_len|len|size)$')
SCALAR_PTR = re.compile(r'^\*(mut|const) +(.+)$')

def parse_params(params_s):
    out, depth, cur = [], 0, ''
    for ch in params_s:
        if ch in '<([': depth += 1
        elif ch in '>)]': depth -= 1
        if ch == ',' and depth == 0:
            out.append(cur.strip()); cur = ''
        else:
            cur += ch
    if cur.strip(): out.append(cur.strip())
    pairs = []
    for p in out:
        if not p: continue
        if ':' in p:
            name, ty = p.split(':', 1)
            pairs.append((name.strip(), ty.strip()))
        else:
            pairs.append((p, ''))
    return pairs

def main():
    src = open(SRC).read()
    fn_pat = re.compile(
        r'((?:///[^\n]*\n|\s)*)pub unsafe fn (zx_\w+)\((.*?)\) -> ZxStatus \{\n(.*?)\n\}',
        re.S)
    count, skipped = 0, []

    def repl(m):
        nonlocal count
        ws, name, params_s, body = m.group(1), m.group(2), m.group(3), m.group(4)
        params = parse_params(params_s)

        # find the single syscallN call
        cm = re.search(r'(syscall\w+)\((.*)\)$', body.strip(), re.S)
        if not cm:
            skipped.append(name)
            return m.group(0)
        callee, args_s = cm.group(1), cm.group(2)
        # split args at top level
        args, depth, cur = [], 0, ''
        for ch in args_s:
            if ch in '<([': depth += 1
            elif ch in '>)]': depth -= 1
            if ch == ',' and depth == 0:
                args.append(cur.strip()); cur = ''
            else:
                cur += ch
        if cur.strip(): args.append(cur.strip())

        # classify params
        ptypes = dict(params)
        buf_pair = {}   # ptr param -> (mut, size param)
        claimed = set()  # size params already bound to a pointer
        for i, (pn, pt) in enumerate(params):
            mm = SCALAR_PTR.match(pt)
            if not mm:
                continue
            base = mm.group(2)
            for j in range(i + 1, len(params)):
                qn, qt = params[j]
                if qn in claimed:
                    continue
                if qt in ('usize', 'u32') and SIZE_HINT.match(qn):
                    buf_pair[pn] = (mm.group(1), base, qn)
                    claimed.add(qn)
                    break

        new_params, arg_map, dropped = [], {}, set()
        for pn, pt in params:
            if pn in {v[2] for v in buf_pair.values()}:
                dropped.add(pn); continue
            if pn in buf_pair:
                mut, base, size = buf_pair[pn]
                if mut == 'const':
                    new_params.append(f'{pn}: &[{base}]')
                    arg_map[pn] = f'{pn}.as_ptr() as u64'
                else:
                    new_params.append(f'{pn}: &mut [{base}]')
                    arg_map[pn] = f'{pn}.as_mut_ptr() as u64'
                arg_map[size] = f'{pn}.len() as u64'
                continue
            mm = SCALAR_PTR.match(pt)
            if mm:
                mut, ty = mm.group(1), mm.group(2)
                if (name, pn) in NULLABLE:
                    new_params.append(f'{pn}: Option<&mut {ty}>')
                    arg_map[pn] = (f'{pn}.map_or(core::ptr::null_mut(), '
                                   f'|p| p as *mut {ty}) as u64')
                else:
                    new_params.append(f'{pn}: &{"mut " if mut == "mut" else ""}{ty}')
                    arg_map[pn] = f'{pn} as *{mut} {ty} as u64'
            else:
                new_params.append(f'{pn}: {pt}' if pt else pn)
                if pt == 'u64':
                    arg_map[pn] = pn
                else:
                    arg_map[pn] = f'{pn} as u64'

        # map the call args
        new_args = [args[0]]  # the SYS const
        for a in args[1:]:
            am = re.match(r'^(\w+) as u64$', a)
            if am and am.group(1) in arg_map:
                new_args.append(arg_map[am.group(1)])
            elif a in arg_map:
                new_args.append(arg_map[a])
            else:
                new_args.append(a)  # e.g. raw literals

        sig = ', '.join(new_params)
        flat_args = ',\n            '.join(new_args)
        # drop `# Safety` doc sections — the fn is safe now
        ws2 = re.sub(r'\s*/// # Safety\n(?:[^/]*/[^\n]*\n)*', '\n', ws)
        count += 1
        return (f'{ws2}pub fn {name}({sig}) -> ZxStatus {{\n'
                f'    // SAFETY: every pointer argument is derived from a live\n'
                f'    // reference or slice; the kernel accesses only within its\n'
                f'    // extent per the syscall contract.\n'
                f'    unsafe {{\n        {callee}(\n            {flat_args},\n        )\n    }}\n}}')

    new_src = fn_pat.sub(repl, src)
    open(SRC, 'w').write(new_src)
    print(f'transformed: {count}, skipped: {skipped}')

main()
