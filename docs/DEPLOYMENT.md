# Relay deployment

The relay is a single HTTP service: a WebSocket endpoint at `/ws` and a health
check at `/health` (see [Health and restarts](#health-and-restarts)). It does not terminate TLS
itself; the Compose setup below puts Caddy in front for automatic HTTPS. The
only state it keeps is which token owns each host ID (see
[Configuration](#configuration)).

## Requirements

- a server reachable by the clients (any VPS; amd64 or arm64);
- a DNS name pointing at it, such as `relay.example.com`; and
- ports 80 and 443 open (port 80 serves only the certificate challenge).

Clients need no open ports. Clients try direct UDP between themselves; the
relay fallback and all signaling share the one HTTPS port.

## Docker Compose (recommended)

The repo's `compose.yaml` runs the relay behind Caddy, which obtains and renews a
Let's Encrypt certificate.

```sh
git clone https://github.com/treeot/opendesk.git
cd opendesk
DOMAIN=relay.example.com docker compose up -d
```

Or copy `.env.example` to `.env`, set `DOMAIN`, and run `docker compose up -d`.
Check it with `curl https://relay.example.com/health`, then set each client's
relay to:

```text
wss://relay.example.com/ws
```

Update with `git pull && docker compose up -d --build`. Logs:
`docker compose logs -f relay` (set `RUST_LOG=debug` in `.env` for more).

## Prebuilt image

CI publishes `ghcr.io/treeot/opendesk-relay` (`latest` and version tags from
releases, `edge` from `main`). Run it behind your own TLS proxy:

```sh
docker run -d --restart unless-stopped -p 8080:8080 \
  -v relay_data:/data -e RELAY_STATE_FILE=/data/state.json \
  ghcr.io/treeot/opendesk-relay:latest
```

Forward `wss://` on 443 to the container's port 8080; WebSocket upgrades pass
through unchanged.

## Coolify

1. Create an application from this repository with build pack
   **Dockerfile**, **Base Directory** `/` (the repo root; the build needs the
   whole Cargo workspace), **Dockerfile Location** `/crates/relay/Dockerfile`,
   and **Ports Exposes** `8080`. Putting the Dockerfile path in Base Directory
   fails with `mkdir: can't create directory ... File exists`.
2. Set the domain (e.g. `relay.example.com`). Coolify provisions TLS and
   injects `PORT`, which the relay binds automatically (default 8080).
3. Deploy, then point clients at `wss://relay.example.com/ws`.

## Configuration

All settings are optional environment variables. The relay checks them at
startup: a value it can't use (not a whole number, zero, a malformed proxy
range) stops it with a message that names the variable, rather than quietly
falling back to the default. So does a state file that exists but can't be
read, since starting empty would overwrite the saved IDs at the next save.
Unknown `RELAY_*` variables are logged as a warning, which catches typos.

| Variable | Default | Meaning |
| --- | --- | --- |
| `RELAY_TRUSTED_PROXIES` | loopback, `10.0.0.0/8`, `172.16.0.0/12`, `192.168.0.0/16`, `fc00::/7` | Comma-separated CIDRs of reverse proxies. `none` trusts nothing. |
| `RELAY_STATE_FILE` | unset | JSON file that keeps ID ownership across restarts, and on a private relay the console's last answer. |
| `RELAY_ID_LEASE_SECS` | `2592000` (30 days) | How long an offline host keeps its ID. |
| `RELAY_UNPAIRED_ID_LEASE_SECS` | `86400` (1 day) | How long an ID that has never had a viewer connect keeps its owner. |
| `RELAY_MAX_ID_BINDINGS` | `100000` | Most IDs tracked at once. When full, the oldest offline IDs that never paired make room; if there are none, new IDs are refused. |
| `RELAY_NEW_ID_BURST` / `RELAY_NEW_ID_REFILL_SECS` | `20` / `3600` | New IDs one IP (or IPv6 /64) may claim per window. |
| `RELAY_MAX_RATE_ENTRIES` | `100000` | Most IPs tracked by each rate limiter. |
| `RELAY_HANDSHAKE_TIMEOUT_SECS` | `15` | Time a new connection gets to send its HTTP request, and then its first WebSocket message. |
| `RELAY_PAIR_TIMEOUT_SECS` | `60` | How long a host waits for a viewer before the relay closes it (the host reconnects). |
| `RELAY_IDLE_TIMEOUT_SECS` | `60` | Closes a paired connection after this long without traffic, or when the other end stops reading for this long. |
| `RELAY_SESSION_CONTROL_BURST` / `RELAY_SESSION_CONTROL_PER_SEC` | `64` / `16` | Control messages allowed per paired connection. |
| `RELAY_SWEEP_SECS` | `60` | How often expired IDs and idle rate limits are removed and the state file is saved. |
| `RELAY_SHUTDOWN_GRACE_SECS` | `8` | On SIGTERM or Ctrl-C, how long to wait for open connections to close before exiting. |
| `RELAY_METRICS_ADDR` | unset | Address and port for a Prometheus `/metrics` endpoint, such as `0.0.0.0:9100`. Off when unset. |
| `RELAY_TURN_KEY_ID` / `RELAY_TURN_KEY_API_TOKEN` | unset | Cloudflare TURN key and its API token. Set both or neither; see [TURN](#turn-optional). |
| `RELAY_TURN_TTL_SECS` | `43200` (12 hours) | Lifetime of each session's TURN credentials, at most `172800` (48 hours). |
| `RELAY_TURN_MAX_SESSIONS` | `100` | Most sessions holding TURN credentials at once. Further sessions connect without TURN. |
| `RELAY_CONSOLE_URL` / `RELAY_CONSOLE_TOKEN` / `RELAY_ID` / `RELAY_PASS_KEYS` | unset | Turn on private mode. Set all four or none; see [Private mode](#private-mode-optional). |

**Client addresses behind a proxy.** Per-IP limits and logs use the client's
address. When a connection comes from a trusted proxy, the relay takes the
address from `X-Forwarded-For` (rightmost entry that isn't a trusted proxy),
or `X-Real-IP` if that header is missing. Headers from untrusted peers are
ignored. The defaults suit a relay on a private Docker network behind Caddy,
Traefik or Coolify. If the relay port is reachable directly from a network
you don't control, narrow `RELAY_TRUSTED_PROXIES` to your proxy's address.

**ID ownership.** The first host to register an ID owns it until it has been
offline for the lease period. Another device that tries to register the same
ID gets an `id_taken` error. The owner's token may replace its own live
registration, but if that keeps happening (more than 3 times in 10 minutes,
usually two copies of one machine) the newcomer gets `id_in_use`. Without `RELAY_STATE_FILE` this ownership is lost
when the relay restarts. The file stores a SHA-256 hash of each host token,
not the token itself. The Compose setup stores it in the `relay_data` volume.

## Health and restarts

`/health` answers `200` with `{"status":"ok"}` while the relay is accepting
connections. The state file is loaded before the port opens, so a relay that
answers is ready. Once shutdown starts it answers `503` with
`{"status":"shutting_down"}`. The check reads one flag and nothing else, so
polling it often costs nothing. The Docker image's `HEALTHCHECK` runs
`relay healthcheck`, which calls the same endpoint.

On SIGTERM (what `docker stop` sends) or Ctrl-C the relay stops accepting
connections and sends every open WebSocket a close frame with code 1001
("going away"), so apps reconnect straight away instead of waiting for a
timeout. It then waits up to `RELAY_SHUTDOWN_GRACE_SECS` for the sockets to
close, saves the state file and exits. The default of 8 seconds fits inside
Docker's 10 second stop timeout; if you raise it, raise the container's stop
timeout too (`stop_grace_period` in Compose).

Connections that go quiet are dropped on their own. A connection has
`RELAY_HANDSHAKE_TIMEOUT_SECS` to send its HTTP request and then its first
message, a waiting host is closed after `RELAY_PAIR_TIMEOUT_SECS`, and a
paired connection after `RELAY_IDLE_TIMEOUT_SECS` without traffic. The apps
send keepalives well inside those limits, so only dead or stuck connections
hit them.

## Metrics

Set `RELAY_METRICS_ADDR` to serve Prometheus metrics at `/metrics` on a
second port. It's off by default and never served on the relay port, so the
numbers aren't public just because the relay is. In Compose, add
`RELAY_METRICS_ADDR: 0.0.0.0:9100` to the relay's `environment` and scrape
`relay:9100` from a container on the same network; don't publish the port.
On a bare host, `127.0.0.1:9100` keeps it local.

| Metric | Type | Meaning |
| --- | --- | --- |
| `relay_connections` | gauge | Open WebSocket connections. |
| `relay_sessions` | gauge | Viewers currently paired with a host. |
| `relay_id_bindings` | gauge | Host IDs with an owner, online or within their lease. |
| `relay_connections_accepted_total` | counter | WebSocket connections accepted. |
| `relay_pairings_total` | counter | Viewers paired with a host. |
| `relay_relayed_bytes_total` | counter | Bytes forwarded between paired peers. |
| `relay_rejected_total{stage, reason}` | counter | Connections refused or dropped. `stage` is `connection` (capacity, rate limits, handshake or idle timeouts) or `pairing` (the error code sent to the app, such as `id_taken` or `peer_unavailable`, or `pair_timeout`). On a private relay, `connection` also counts devices cut off as `revoked`. |
| `relay_turn_minted_total` | counter | Pairings given TURN credentials. |
| `relay_turn_failed_total` | counter | Pairings without TURN because Cloudflare's API failed, or had just failed repeatedly. |
| `relay_turn_limited_total` | counter | Pairings without TURN because of `RELAY_TURN_MAX_SESSIONS` or the per-IP limit. |
| `relay_console_syncs_total` / `relay_console_sync_failures_total` | counter | Successful and failed syncs with the console. Private relays only. |

Without the endpoint, the logs carry the same events: one line per
connection event with `event=` and `reason=` fields, and an `event=stats`
line each `RELAY_SWEEP_SECS` when the connection or ID count has changed.

## Clients

In the app's home screen, **Relay regions** takes one WebSocket URL per line,
including `/ws`. Give every device the same list. A host registers on the
first relay in the list that works, and a viewer asks all of them at once, so
they find each other even when one relay is down or only one of them can
reach it. The browser viewer and invite links use a single relay, so put the
main one first. Devices in a company use its relays instead (see
[Private mode](#private-mode-optional)). The default development value is
`ws://127.0.0.1:8080/ws` (`cargo run -p relay`).

## STUN

ICE uses Google Public STUN at `stun:stun.l.google.com:19302` by default to
discover server-reflexive addresses. It's the default because it needs no
extra service and only takes part in candidate discovery. STUN never relays
desktop contents: the encrypted payload still goes over the nominated direct
UDP path or the OpenDesk relay fallback.

To control candidate discovery yourself, substitute a self-hosted STUN URL in
the host-core `AgentConfig.urls` configuration. That setting lives in the
client code, not in a relay environment variable.

## TURN (optional)

When two devices can't reach each other directly, their traffic goes through
the relay over TCP. With a Cloudflare TURN key, the relay also gives each
session a UDP path through Cloudflare's network, which usually has less delay
than the relay when the relay is far away or the connection drops packets.
Only UDP TURN is offered; on a network that blocks UDP, sessions use the relay
as before.

1. In the Cloudflare dashboard, open **Realtime**, then **TURN Server**, and
   create a TURN key. Copy its key ID and API token.
2. Set `RELAY_TURN_KEY_ID` and `RELAY_TURN_KEY_API_TOKEN` on the relay (in
   `.env` for Compose) and restart it. The relay needs outbound HTTPS to
   `rtc.live.cloudflare.com`.

The token stays on the relay. For each pairing the relay requests new
credentials, sends them to both devices, and revokes them when the session
ends. If it can't revoke them, they expire after `RELAY_TURN_TTL_SECS`. A
session that outlasts that time may lose its TURN path. If Cloudflare doesn't
answer within 1.5 seconds the session starts without TURN, and after three
failures in a row the relay stops asking for 30 seconds.

Cloudflare includes 1,000 GB a month at no charge, shared with its Realtime
SFU, then bills $0.05 per GB sent to clients. Anyone who can reach your relay
can pair two devices of their own and use that allowance. The relay gives
credentials to at most `RELAY_TURN_MAX_SESSIONS` sessions at once, and to
about 20 pairings a minute from one viewer address. Neither setting limits how
much data a session sends, so keep the session cap near what you need and set
up billing alerts in Cloudflare.

Cloudflare sees both devices' IP addresses, timing and traffic volume. It
never sees session contents, which are end-to-end encrypted.

## Private mode (optional)

A private relay serves only devices enrolled in a company through an OpenDesk
management console. Without these settings the relay is open to everyone, as
described above, and ignores any pass it is sent.

| Variable | Meaning |
| --- | --- |
| `RELAY_CONSOLE_URL` | The console's address, such as `https://console.example.com`. Plain `http://` is accepted only for `localhost`, `127.0.0.1` and `[::1]`. |
| `RELAY_CONSOLE_TOKEN` | This relay's token from the console. Keep it secret. |
| `RELAY_ID` | This relay's UUID from the console. |
| `RELAY_PASS_KEYS` | The console's public keys, separated by commas (at most 8). List the old and the new one while changing keys. |

The console shows all four when you add the relay to it. The relay refuses to
start if only some are set. The bundled `compose.yaml` passes them on from
`.env`.

Each device shows a pass that the console signed for its ID and this relay. It
can reach only hosts of its own company; other hosts look offline. An ID belongs
to the device that registered it as well as to its token, so another device can't
take it over while the first one's pass is valid. A device that moves to a new ID
can't go on using passes for the old one.

A company's device waits on all of its company's relays, so each of them holds
one idle connection per device. The relay measures its round trip to every
waiting device and tells viewers of the same company, who add their own and
connect through the relay with the shortest total. For people and computers on
two continents, add a relay near each and, if the direct route between them is
poor, one with good connections to both. The relays don't talk to each other.

The browser viewer works with a private relay only when it is opened from the
console, which hands it passes that last 5 minutes and can't register a host.
Its page must be served over `https://`, and the relays must be reachable at
`wss://` addresses.

Once a minute, and when it shuts down, the relay reports each company's
sessions, connected time and bytes, and learns which devices or companies to
refuse, how many sessions a company may have open on this relay, and whether it
gets [TURN](#turn-optional). Devices that lose access are disconnected at the
next sync, so within about a minute. Lower limits apply to new sessions only. A
waiting host is disconnected when its pass expires and comes back with a new
one. A session that has already started continues after its pass expires.

If the console can't be reached, the relay keeps serving with what it last
heard and keeps counting; it logs `event=console_sync_failed` at the start of
an outage and every 10 minutes after that. With `RELAY_STATE_FILE` set, the
console's answer is saved whenever it changes, and a restarted relay goes by the
saved one until the first sync. It is ignored after a change of `RELAY_ID` or
`RELAY_CONSOLE_URL`. A relay with no saved answer that has not reached the console
yet accepts every valid pass, sets no session limits and offers no TURN. Usage is kept in memory, so a crash loses what was not yet
reported. The last report at shutdown uses what is left of
`RELAY_SHUTDOWN_GRACE_SECS`, or one second if that is less.

Many devices often share one office address, so in private mode the per-IP
defaults are higher: 1000 for `RELAY_MAX_CONNECTIONS_PER_IP` and
`RELAY_NEW_ID_BURST`, and 200 for `RELAY_CONNECTION_ATTEMPT_BURST`. Values you set
still win. The clock must be right to within two minutes, or valid passes are
refused.

## Operations and security

Keep the relay up to date, restrict access to the server, and monitor the
connection logs. Don't expect session contents in those logs: the relay sees
routing and network metadata, but it has no session decryption keys.

### Use `wss://` for remote relays

Session payloads are end-to-end encrypted on any transport, so the relay never
sees plaintext. A plain `ws://` relay still exposes connection metadata (IP
addresses, timing, message sizes, the 9-digit IDs being paired) to anyone on
the network path. For a relay reachable over the network, use a `wss://` URL
(TLS). Coolify or your reverse proxy terminates TLS in front of the relay's
single HTTP port, so point clients at `wss://your-relay-host` while the relay
itself listens on plain HTTP behind the proxy. Use plain `ws://` only for
`127.0.0.1`/LAN development or an already-protected network.
