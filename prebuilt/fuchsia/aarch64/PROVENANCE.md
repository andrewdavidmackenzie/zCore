# Fuchsia userspace artifacts (aarch64)

Imported by `make fuchsia-import` (tools/scripts/fuchsia-import.sh)
from a Fuchsia build output. Do not edit by hand.

- Fuchsia revision: 435449a18c798d7a86cc0da53ea375cca656a129 (2026-12-06 [ci] Remove the batched build and watchdog workflows)
- Build directory: `/Users/amackenz/workspace/zCore-aarch64/../fuchsia/out/bringup.qemu-arm64-balanced`
- Boot image: `fuchsia.zbi` (kernel item unused by zCore; userboot
  and the vDSO are carved from its kernel package)

| File | Source (kernel package bootfs) | Size | sha256 |
|------|-------------------------------|------|--------|
| `userboot.elf` | `zircon/userboot` | 818464 | `74d46d40e078cac320b91aab04245afd7fa690dbfdafa2087cd6229c04d63be2` |
| `userboot-test-rust.elf` | `zircon/userboot-test-rust` | 843040 | `59d4fc3f44438d07c709b8b5f44f4805e4a166efd27e46478191eae6fb1f188e` |
| `vdso.elf` | `zircon/vdso` | 61440 | `2230b8413c46dad12e37e1818ddea8467c50ec31ec629d2eff2a290f0e82d280` |
| `fuchsia.zbi` | `copied from images.json zircon-a` | 25066208 | `02aeb9ec5614621208a27732ef5515e0b0aff3d5f6f4cc2e8131bbf93cc8e8ca` |
