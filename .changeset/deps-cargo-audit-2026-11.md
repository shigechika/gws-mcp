---
"@googleworkspace/cli": patch
---

chore(deps): update quinn-proto 0.11.19 and quinn-udp 0.5.16 for the
advisories cargo-audit reports (RUSTSEC-2026-0338/0339/0340/0341/0342/0523/0524
and RUSTSEC-2026-0538), and add `.cargo/audit.toml` ignoring the two rmcp 2.x
client-only advisories that `deny.toml` already ignores.
