# Kitten

Kitten is a self-hosted Kittengrid execution node. It connects to Kittengrid over private WireGuard tunnels, reports its health and tracks CPU and memory reservations. It does **not** create sandboxes or run commands yet.

## Run

Build with a recent stable Rust toolchain. The build fetches `kittengrid-core` and `kittenguard` from a pinned revision of the public agent repository. No local agent checkout is needed.

```sh
cargo build --locked
./target/debug/kitten login
./target/debug/kitten --name my-laptop --cpu 4 --memory 8192
```

This requires a backend that supports `POST /api/v1/kittens/register`, `POST /api/v1/kittens/peers` and `POST /api/v1/kittens/heartbeat`, with at least one configured WireGuard gateway. The default origin is `https://app.kittengrid.com`. Set `KITTENGRID_API_URL` before **both** commands to use a different backend. Use HTTPS except for local development.

- **Personal kitten:** `kitten login` uses the independent `kittengrid-kitten` OAuth client. The backend operator must provision it with `bin/rails oauth:register_kitten`. `login --no-browser` prints the URL and waits for a local callback; `login --manual` accepts a JSON handoff instead.
- **Organization kitten:** supply an organization API key through `KITTENGRID_API_KEY` and run `kitten` without logging in. An explicit key takes priority over saved credentials. Avoid putting secrets in command arguments or version control.

The name is optional. On first startup Rails assigns a persistent `kitten_id` and a name if omitted. On restart Kitten sends the saved ID to obtain a new registration UUID. The UUID stays in memory. A name alone cannot reclaim an existing node.

## Heartbeats and replacement

Kitten sends its kitten ID and registration UUID after local tunnel startup and every 30 seconds thereafter. Each heartbeat checks credentials again, refreshing expiring OAuth tokens and saving the rotated session. If a heartbeat fails, Kitten logs a warning and tries again on the next tick without re-registering. After sleep it skips missed ticks rather than sending a burst.

Kittengrid marks the kitten offline after 90 seconds without a successful registration or heartbeat. A later heartbeat restores online status, which is separate from local readiness and tunnel reachability. If another process registers the same kitten, the backend replies `409 kitten_replaced`. The old process closes its tunnels and HTTP listener and exits successfully without reclaiming the registration. Configure supervisors not to restart it on a clean exit.

## Private connectivity

Keep the HTTP listener on loopback. Kitten initiates outbound UDP to one or two gateways and uses keepalives to maintain NAT mappings. It runs WireGuard and TCP forwarding in userspace: no root privileges, host routes, TUN interface, `wg` executable or inbound port forwarding are needed. Allow outbound HTTPS to the API and UDP to the configured gateways.

After saving its identity, Kitten generates two fresh keypairs in memory. It sends only the public keys, kitten and registration IDs, and the actual bound TCP port. It matches each returned peer to its local key, starts a tunnel and forwards only the HTTP listener. A restart rotates the keys, not the kitten ID.

Each tunnel accepts traffic only from its gateway's tunnel IP (`/32`). **Operators must deploy peer isolation on every gateway before enabling Kitten.** Gateways must reject peer-initiated forwarding before source NAT, including across gateways. Otherwise a forwarded connection can appear to originate from a trusted gateway. WireGuard does not provide application-level authorization.

The local readiness check does not prove a handshake succeeded. The backend checks `/sys/hello` separately over each tunnel. Ctrl-C or SIGTERM shuts down the listener and drops the tunnels.

### Automatic recovery

Kitten refreshes its peer assignments every minute and when a local tunnel stops. It reuses the same registration UUID, ordered public keys and listener port, even after sleep or a network outage. The private keys stay in memory until shutdown. This runs independently of heartbeats.

Rails restores missing peers without resetting surviving health checks. Kitten keeps unchanged tunnels running and rebuilds stopped or changed ones, including when a reaped peer gets the same IP but a new allocation ID. A failed refresh leaves existing tunnels in place. If all local tunnels stop, `/sys/readyz` returns `503` until a tunnel starts again. No recovery attempt calls `/register`.

## Configuration

Precedence is CLI flags, environment variables, local YAML, global YAML, then defaults. See [`kitten.yaml.example`](kitten.yaml.example) and `kitten --help` for flags and environment variables.

```yaml
name: builder-01
cpu: 4
memory: 8192
bind_address: 127.0.0.1
bind_port: 8080
log_level: info
```

- `--cpu` / `KITTENGRID_CPU` sets a budget in logical cores. `--memory` / `KITTENGRID_MEMORY` sets a budget in **MiB**. Each defaults independently to the capacity detected at startup. Zero and values above that capacity are rejected before registration. Budgets are for accounting, not OS-enforced limits.
- `--config PATH` replaces discovery of `./kitten.yml` then `./kitten.yaml`. An automatically discovered file cannot redirect credentials to a different backend. Select a trusted file explicitly with `--config` or set `--api-url` to change the origin.
- `--global-config PATH` overrides the global settings file. `--no-global-config` skips it but does not disable saved credentials. `--no-auth-file` disables those separately.
- `--bind-port 0` selects an ephemeral port. The bound address is logged at startup. The HTTP endpoints are **unauthenticated**; keep the default loopback binding unless you have a trusted network.

Each user has a Kitten directory in the platform configuration directory (`$XDG_CONFIG_HOME/kittengrid-kitten` or `~/.config/kittengrid-kitten` on Linux, `~/Library/Application Support/kittengrid-kitten` on macOS):

| File | Purpose | Override |
| --- | --- | --- |
| `config.yaml` | Global settings | `--global-config` |
| `authn.json` | Kitten credentials, separate from the agent; private file (0600 on Unix) | `--auth-file` |
| `identity.json` | Backend origin, public kitten ID, name and scope | `--identity-file` |

Use separate credentials and identity files for different backends or owners. Only one process can hold a given identity lock. The initial registration is not automatically retried: it may have created a node even if the response was lost. On `404` check the backend, organization and owner before selecting a fresh identity file. On `409` check the name and original identity file.

For **peer requests** only, transient network failures and HTTP 5xx responses are retried twice with the same keys, after one and two seconds. If initial setup fails, Kitten exits and keeps the saved identity for a deliberate restart. After startup, a failed refresh is retried on the next cycle. `409 kitten_replaced` always stops the process without taking ownership back.

## Management authentication

Upgrade Rails **before** upgrading Kitten. Registration must return `management_public_key` (standard Base64 of a raw 32-byte Ed25519 public key). Missing or invalid keys fail startup. Trust the registration channel: use HTTPS outside local development. The public key and replay cache remain in memory across peer refreshes; neither goes into the identity file. Restart Kitten after a backend signing key rotation.

Rails can send a signed `POST /sys/verify` as a no-op management check (`204`). The shared `kittengrid-core` middleware verifies the recipient type, kitten ID, current registration UUID, HTTP method, original path and query, exact request body digest, timestamp and nonce. Keep clocks synchronized (±30 seconds). A nonce accepted on one tunnel cannot be reused on another. Missing, invalid, stale or replayed signatures return `401`; bodies over 1 MiB return `413`. A full replay cache refuses new requests rather than evicting live entries.

The three GET probes below remain unsigned. Keep the listener private. Management signatures authenticate the caller, not the response; they do not encrypt traffic or replace WireGuard.

## HTTP probes

| GET | Response |
| --- | --- |
| `/sys/hello` | `200` with plain text `kitty`, including while registration is pending. |
| `/sys/readyz` | `200` with JSON `true` after registration and identity persistence, while at least one local tunnel is running and both resources remain available. Otherwise `503` with `false`. Not a continuous backend connectivity check. |
| `/sys/node` | `200` with node identity, architecture, version and capacity. Identity fields are `null` until local startup completes. |

For example, on a machine with 8 logical cores and 16 GiB of RAM, a 4-core/8 GiB budget and no reservations:

```json
{
  "kitten_id": "7ia79uwdfc4j",
  "name": "builder-01",
  "scope": "organization",
  "architecture": "x86_64",
  "version": "0.1.0",
  "cpu": { "total": 8, "allocatable": 4, "available": 4 },
  "memory": { "total": 16384, "allocatable": 8192, "available": 8192 }
}
```

`total` is detected capacity, `allocatable` is the configured budget, and `available` is the budget minus reservations. These are not live utilization measurements. Reservations are in memory and there is no public reservation API.

## Development

```sh
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```

Integration tests launch the binary against a local mock backend and loopback UDP sockets. No Kittengrid account or external service is required.
