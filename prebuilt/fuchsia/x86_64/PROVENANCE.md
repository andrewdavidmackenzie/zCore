# Fuchsia userspace artifacts (x86_64)

Imported by `make fuchsia-import` (tools/scripts/fuchsia-import.sh)
from a Fuchsia build output. Do not edit by hand.

- Fuchsia revision: 554f5dbcb29d7902027fe41841dff311bbf0e8f1 (2026-12-27 camellia: pin auto_enums 0.8.10 and fix fx-set breakages on this base)
- Build directory: `/home/amackenz/RustroverProjects/zCore/../fuchsia/out/bringup.x64-release`
- Boot image: `fuchsia.zbi` (kernel item unused by zCore; userboot
  and the vDSO are carved from its kernel package)

| File | Source (kernel package bootfs) | Size | sha256 |
|------|-------------------------------|------|--------|
| `userboot.elf` | `zircon/userboot` | 789800 | `317565ff88ab35827bbabb7d1f6ff11eb46f6bac0abcebeb00393dcbd8e945ef` |
| `userboot-test-rust.elf` | `zircon/userboot-test-rust` | 789800 | `f42d635bd6425a5ab4f4436c92794c7b80b164bba3b90da1d6c879c88d555329` |
| `vdso.elf` | `zircon/vdso` | 57344 | `fcdc4103b3b8046632898a2ceb3856e617eb24d3a16ebf72c2abe42d3b38a656` |
| `fuchsia.zbi` | `copied from images.json zircon-a` | 26278104 | `2fc21bd6ec6bfa788f33f96e14706c030fc4d4a2df2fac0fecff52eb8271171e` |
