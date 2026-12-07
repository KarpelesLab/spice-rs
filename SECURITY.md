# Security policy

## Reporting a vulnerability

Please report security issues **privately**, not via public issues or pull
requests.

- Preferred: GitHub **private vulnerability reporting** — open the repository's
  **Security** tab → **Report a vulnerability**. This opens a private advisory
  visible only to the maintainers.

Please include enough to reproduce (affected version/commit, feature flags, and
a minimal test case or input). We aim to acknowledge reports promptly and will
coordinate disclosure with you.

## Supported versions

`spice-rs` is pre-1.0 (`0.x`). Security fixes are released against the
**latest published version** only; please upgrade to the latest `0.x` release
to receive them.

## Scope

This crate parses untrusted input from the network: SPICE framing, image
codecs (QUIC, LZ, GLZ, LZ4, JPEG, zlib — in-crate or via oxideav / compcol), cursors and agent messages. Any panic,
out-of-bounds read, unbounded allocation or hang reachable from server-sent
bytes is a security bug. It has **not** had a third-party audit.

SPICE ticket authentication uses RSA-1024 / OAEP-SHA1 as mandated by the
protocol; it protects only the password, not the session. Use TLS (or a
trusted tunnel) for anything beyond a local socket.
