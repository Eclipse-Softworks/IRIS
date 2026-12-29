"""Writes src/runtime/iris_case.inc: Unicode case mappings as ranges."""
import sys, unicodedata
def runs(pairs):
    # (code, delta) pairs, ascending, to (first, last, step, delta) ranges.
    out=[]
    for c,d in pairs:
        if out:
            lo,hi,step,delta=out[-1]
            if d==delta and ((step==0 and c-hi in (1,2)) or (step and c-hi==step)):
                out[-1]=(lo,c,c-hi,delta); continue
        out.append((c,c,0,d))
    return [(lo,hi,step or 1,d) for lo,hi,step,d in out]
def table(fn):
    one=[];long=[]
    for c in range(0x80,0x110000):
        if 0xD800<=c<0xE000: continue
        t=fn(chr(c))
        if t==chr(c): continue
        if len(t)==1: one.append((c,ord(t)-c))
        else: long.append((c,[ord(x) for x in t]+[0]*(3-len(t))))
    return runs(one),long
up,upl=table(str.upper); lo,lol=table(str.lower)
L=[f"/* Case mappings of Unicode {unicodedata.unidata_version} beyond ASCII, for the C runtime and the",
" * interpreter (`src/interp/text.rs`). Written by scripts/gen_case_table.py.",
" * IRIS_UPPER/IRIS_LOWER(first, last, step, difference);",
" * IRIS_UPPER_LONG/IRIS_LOWER_LONG(character, the up to three it becomes). */"]
for name,rs,ls in (("UPPER",up,upl),("LOWER",lo,lol)):
    for a,b,s,d in rs: L.append(f"IRIS_{name}(0x{a:X}, 0x{b:X}, {s}, {d})")
    for c,t in ls: L.append(f"IRIS_{name}_LONG(0x{c:X}, "+", ".join(f"0x{x:X}" if x else "0" for x in t)+")")
with open(sys.argv[1],'w',newline='\n') as table_file: table_file.write("\n".join(L)+"\n")
print(unicodedata.unidata_version,len(up),len(upl),len(lo),len(lol))
# check
def back(rs,ls):
    m={}
    for a,b,s,d in rs:
        for c in range(a,b+1,s): m[c]=chr(c+d)
    for c,t in ls: m[c]="".join(chr(x) for x in t if x)
    return m
for fn,rs,ls in ((str.upper,up,upl),(str.lower,lo,lol)):
    m=back(rs,ls)
    assert all(m.get(c,chr(c))==fn(chr(c)) for c in range(0x80,0x110000) if not 0xD800<=c<0xE000)
