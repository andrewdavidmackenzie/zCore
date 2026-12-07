# Fuchsia userspace artifacts (aarch64)

Imported by `make fuchsia-import` (tools/scripts/fuchsia-import.sh)
from a Fuchsia build output. Do not edit by hand.

- Fuchsia revision: 00903bb4eb3cd4e43cd836c012120bd02a064452 (2026-12-05 [ci] Preserve build errors in the step summary)
- Build directory: `/Users/amackenz/workspace/zCore-aarch64/../fuchsia/out/bringup.qemu-arm64-balanced`
- Boot image: `fuchsia.zbi` (kernel item unused by zCore; userboot
  and the vDSO are carved from its kernel package)

| File | Source (kernel package bootfs) | Size | sha256 |
|------|-------------------------------|------|--------|
| `userboot.elf` | `zircon/userboot` | 818464 | `74d46d40e078cac320b91aab04245afd7fa690dbfdafa2087cd6229c04d63be2` |
| `userboot-test-rust.elf` | `zircon/userboot-test-rust` | 843040 | `59d4fc3f44438d07c709b8b5f44f4805e4a166efd27e46478191eae6fb1f188e` |
| `vdso.elf` | `zircon/vdso` | 61440 | `2230b8413c46dad12e37e1818ddea8467c50ec31ec629d2eff2a290f0e82d280` |
| `fuchsia.zbi` | `copied from images.json zircon-a` | 25066192 | `85be5e6e3a80a42eb3ea4f2b4d066f362d10d3b3a284da4171f53bf0d4391e62` |
