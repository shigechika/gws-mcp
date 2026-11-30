---
"@googleworkspace/cli": patch
---

chore(deps): update rustls 0.23.46, rustls-webpki 0.103.17 and url 2.5.9 for
RUSTSEC-2026-0346/0347/0348/0349, RUSTSEC-2026-0382 and RUSTSEC-2026-0592.
cargo-deny now ignores the chrono/chrono-tz "unmaintained" notices (no safe
upgrade) and two rmcp 2.x advisories that only affect the MCP client features,
which this crate does not enable.
