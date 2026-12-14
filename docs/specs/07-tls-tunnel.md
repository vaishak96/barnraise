# 07 TLS, pinning and the outbound tunnel

## Goals
Protect prompts on the wire, authenticate both ends without a public CA, and let a machine behind a home router join
without opening a port.

## Identities and pinning
- Each pool and each agent has a self-signed certificate (rcgen, ECDSA P-256) stored as `*-cert.pem` / `*-key.pem`
  (mode 600). `barnraise init` and `join` create them. TLS is 1.3 only (rustls, ring provider).
- A **fingerprint** is the SHA-256 of the certificate's DER bytes, 64 hex characters. The pool's fingerprint is inside
  every invite (`f`). The agent stores it as `pool_fp` and will talk to no other certificate, as a client or a server.
- The agent's fingerprint is sent when it registers; the pool pins it (`members.fp`). Name checks are skipped on
  purpose: the fingerprint is the identity, so the certificate may carry any address.
- A client library can pin the pool too: `serve` prints a `curl --pinnedpubkey` line.
- `rotate-cert` makes a new certificate. The other side needs a new invite to re-pin: a member that already exists with the
  same token but a new fingerprint is refused without a valid invite.

## Listen mode (pool dials the agent)
Mutual TLS, ALPN `h2`. The agent's server config requires a client certificate whose fingerprint is the pool's (or an
approved standby's, spec 11). The pool's client config requires the agent's pinned fingerprint.

## Tunnel mode (agent dials the pool)
1. The agent connects to the pool URL with TLS (ALPN `barnraise-tunnel/1`), presenting its certificate, pinning the pool.
2. It writes one line: `BARNRAISE-TUNNEL/1 <member name> <agent token>\n`.
3. The pool checks the name, the token and that the client certificate's fingerprint matches the pinned one. Any mismatch
   closes the connection with no detail.
4. The roles then reverse: the pool is the HTTP/2 **client** on that stream and the agent serves its normal router.
   Requests, `/barnraise/info` polling and shard bridging all travel on it. The agent reconnects with jittered backoff.
A tunnel agent still binds loopback so its owner can control it; nothing on the network can reach it.

## Pool API
HTTPS by default on `--bind`. Client certificates are *offered* (optional) so that members and standbys can use mutual TLS
on `/pool/*`; ordinary API clients just use a key. `serve` refuses `--plain-http-loopback` off loopback.

## Hardening (all on by default)
Per-address rate limit (100 req/s, `--rate-limit`), lockout after 10 failures in 60 s for 300 s, connection cap
(`--max-connections`, 512), 10 s header timeout, 5 s handshake timeout, 30 s body timeout, 8 MB body cap, generic error
messages (no certificate or token detail), `#![forbid(unsafe_code)]`. Dashboard and app have their own limits.
As built (fix-04): failed TLS handshakes from a loopback address do not count towards the lockout (wrong API keys from loopback still do), and a refused request carries `Retry-After` with the seconds that are really left (the rest of the one-second rate window, or of the lockout).

## Honest trade-offs
- **No CA means no revocation list.** Trust is the fingerprint you were given. Compare it by another channel; the app and
  CLI show it in groups of eight characters.
- A self-signed pool certificate cannot be pinned by a stock browser, so the pool API is for programs and `curl`, not
  for end users in a browser.
- **The member still decrypts prompts.** TLS stops the network, not the machine that does the work.
- Public-internet joining needs the pool port reachable: a forwarded port or a host with a public address. barnraise does
  not run a relay or do NAT traversal. Tailscale/WireGuard also still work.
- Local tests cover a LAN address (not loopback), reconnect, a wrong pool certificate, a wrong member certificate, a stolen
  token, a machine-in-the-middle on each hop and invite replay. They cannot cover a real NAT, an ISP, or internet latency.
