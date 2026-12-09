# Fuchsia userspace artifacts (x86_64)

Imported by `make fuchsia-import` (tools/scripts/fuchsia-import.sh)
from a Fuchsia build output. Do not edit by hand.

- Fuchsia revision: 88baec2761938285ea936596b9faae6b5889fab7 (2026-12-09 build: keep --drop-internal separate from the minimal profile)
- Build directory: `/home/amackenz/RustroverProjects/zCore/../fuchsia/out/bringup.x64-release`
- Boot image: `fuchsia.zbi` (kernel item unused by zCore; userboot
  and the vDSO are carved from its kernel package)

| File | Source (kernel package bootfs) | Size | sha256 |
|------|-------------------------------|------|--------|
| `userboot.elf` | `zircon/userboot` | 789800 | `c032a122e869f484d9f2a1178b2ebf3fca54aa0be2b2739966ba56ab4bb0f438` |
| `userboot-test-rust.elf` | `zircon/userboot-test-rust` | 789800 | `36c47476bfcae264ef771a609f2700c7f6466eb4414dfb8e4ad2f9fcacd4c695` |
| `vdso.elf` | `zircon/vdso` | 57344 | `2140f2f6f487abd8ea4bdd112200eae0dea5b18e546c0ef28641186088d45773` |
| `fuchsia.zbi` | `copied from images.json zircon-a` | 25551328 | `d949fd01a0e0be46000a68fd6c21a8591c3bdef2650067147bfc7fb5727602e8` |
