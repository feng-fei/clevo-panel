import hashlib, os
script_dir = os.path.dirname(os.path.abspath(__file__))
base_rom = os.path.join(script_dir, "base_205176_125w_86.04.67.00.18.rom")
outdir = os.path.join(script_dir, "roms")
os.makedirs(outdir, exist_ok=True)
pat = bytes.fromhex("000000000100E8030000")
orig = open(base_rom, "rb").read()
old_sum = sum(orig) & 0xffffffff
for watts in [60,65,70,75,80,85,90,95,100,105,110,115,120,125]:
    data = bytearray(orig)
    j = data.find(pat)
    assert j >= 0
    target = watts * 1000
    for off in (10, 14):
        data[j+off:j+off+4] = target.to_bytes(4, "little")
    p = data.find(b"PLEASE"); cs = p + 6
    rest = (sum(data) & 0xffffffff) - old_sum
    for i in range(cs, cs+70):
        cur = data[i]
        if rest >= cur:
            rest -= cur; data[i] = 0
        elif rest > 0 and rest < cur:
            data[i] = cur - rest; rest = 0
        elif rest < 0:
            spare = 255 - cur
            if -rest >= spare:
                rest += spare; data[i] = 255
            else:
                data[i] = cur + (-rest); rest = 0
        if rest == 0: break
    assert rest == 0 and (sum(data) & 0xffffffff) == old_sum
    out = os.path.join(outdir, f"205176_mod_{watts}w.rom")
    open(out, "wb").write(data)
    print(f"{watts}W", len(data), hashlib.sha256(data).hexdigest()[:16], "base", int.from_bytes(data[j+10:j+14],"little"), "max", int.from_bytes(data[j+14:j+18],"little"))
