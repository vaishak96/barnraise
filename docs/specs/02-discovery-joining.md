# 02 Discovery and joining

## Join flow
1. Pool owner: `barnraise init` creates the pool; `barnraise invite [--own] [--uses N] [--url URL]` prints an invite code
   `br1_<base64url json>` = `{pool urls, one-time secret, pool name}`. Only a hash of the secret is stored. Invites expire
   (default 24 h) and have a use count (default 1).
2. Member: `barnraise join <code> --models a,b` (or `--all-models`) writes `agent.json`. Then `barnraise agent`.
3. On start the agent generates its own **agent token** and `POST /pool/register` with the invite secret, its advertised URL,
   name and token. The pool stores the token (it must present it on every request to that agent) and consumes the invite use.
   Agent retries until the pool answers.
4. The pool polls `GET /barnraise/info` on each agent (every 3 s) for models, loaded models, in-flight count and
   accepting state. That poll is the health check.

`--own` marks machines that belong to the pool owner; the keep-local flag (spec 03) routes only to these.

## LAN auto-discovery (optional `mdns` feature, the `mdns-sd` crate)
- Agents announce `_barnraise._tcp.local.` (TXT: name, version); the pool announces `_barnraise-pool._tcp.local.`
  (TXT: pool name, port). **No secrets in announcements.**
- If an invite has no usable pool URL, `join`/`agent` browse for the pool name on the LAN and use its address.
- `barnraise discover` lists what is visible. The pool dashboard shows visible-but-not-joined agents as "seen on LAN".
  Discovery never grants access: joining always needs an invite secret.
- mDNS does not cross subnets or Tailscale; it is only a convenience.

## Members off the LAN: bring your own Tailscale
The pool owner sets `--url http://<tailscale-ip>:8740` on the invite and binds the pool to that address. The invited member
installs Tailscale, is shared into the owner's tailnet (or the owner's machine is shared to them), and the agent advertises
its tailnet address with `--advertise`. Both directions are plain HTTP inside WireGuard. We do not run a relay: it would be
infrastructure we must secure, and it would see every prompt.

## Leaving
`barnraise leave` on the member (spec 04) or `barnraise members remove NAME` on the pool. Re-joining needs a new invite.
