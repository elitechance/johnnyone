# Operations — build, run, debug, deploy

Practical, hard-won notes for a fresh agent/contributor. The [README](../README.md)
is the overview; this file is the "things that bite you" companion.

## Toolchain that must actually be present (Linux / Ubuntu 26.04)

```bash
# Rust (the binary compiles native code)
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
# Tauri build deps + pkg-config (the Rust build fails without the -dev headers)
sudo apt-get install -y pkg-config libwebkit2gtk-4.1-dev libgtk-3-dev \
  libayatana-appindicator3-dev librsvg2-dev
```

- **`tmux` must be installed AND on the binary's `PATH`.** Provider TUIs run in
  tmux panes; if `tmux` (or the provider CLI like `claude` / `grok`) isn't
  found, terminal sessions fail with `Failed to run tmux [...]: No such file or
  directory (os error 2)` and the web UI stays stuck on **ATTACHING / DETACHED**.
  That error surfaces in the **browser console** ("Terminal command was
  rejected: …"), not just the desktop log.

## Building the binary

### Recurring gotcha: blank Tauri window — "Could not connect to localhost"

**Symptom:** JohnnyOne window is blank; webview shows
`Could not connect to localhost: Connection refused`. The desktop log may still
look healthy (`Embedded host GraphQL listener up addr=127.0.0.1:7788`, relay
registering) — backend and webview are separate; a working `:7788` does **not**
mean the UI loaded.

**Root cause:** The binary was built in Tauri **dev webview mode**. The webview
tries to load `http://localhost:4201` (Angular dev server per `devUrl` in
`desktop/src-tauri/tauri.conf.json`) instead of embedded assets at
`tauri://localhost`. This happens when `cargo build --release` runs **without**
enabling the `tauri/custom-protocol` feature on the `tauri` crate.

**Correct builds (pick one):**

All default build paths **delete `dist/host-app` first** so orphaned hashed
chunks and stale `index.html` references cannot linger. The cargo step also
`touch`es `build.rs` so the binary re-embeds the fresh dist.

```bash
# Default — wipes dist, rebuilds host-app, embeds into release binary
npm run build:desktop
# (runs scripts/build-desktop.sh)

# Full Tauri pipeline — beforeBuildCommand in tauri.conf.json also wipes dist
cd desktop/src-tauri
npx tauri build --no-bundle

# Manual equivalent when `npx tauri build` fails (e.g. inotify limit below)
rm -rf dist/host-app
npx nx build host-app
cd desktop/src-tauri
touch build.rs
cargo build --release --bin johnnyone-desktop --features tauri/custom-protocol
```

**Wrong — produces the blank window:**

```bash
cargo build --release --bin johnnyone-desktop          # missing tauri/custom-protocol
touch build.rs && cargo build --release --bin ...      # same trap
```

**Run after a good build:**

```bash
./scripts/run-desktop.sh
```

`run-desktop.sh` sets `JOHNNYONE_WORKER_URL` to the live hub
(`https://johnnyone.ethan-353.workers.dev`) and starts the binary with
`DISPLAY=:0`.

**Verify the binary before launching:**

```bash
# Production webview — should print dev=false and custom_protocol
grep -E 'dev=|custom_protocol' desktop/src-tauri/target/release/build/tauri-*/output

# Embedded UI URL (dev binary also contains the devUrl string in config metadata)
strings desktop/src-tauri/target/release/johnnyone-desktop | grep -o 'tauri://localhost' | head -1
```

If `cargo:dev=true` appears in the active `tauri-*/output` and there is no
`cargo:rustc-cfg=custom_protocol`, rebuild with one of the correct commands above.

**Dev mode (intentional):** `cargo tauri dev` / `nx run desktop:tauri-dev` —
spawns `nx serve host-app --port 4201`; webview loads from `:4201` with HMR.
Requires the dev server running alongside the binary. Dev mode does **not**
wipe `dist/host-app` (no production embed).

### Stale embedded UI after a "successful" build

If the window still shows old UI after `npm run build:desktop`:

1. Confirm dist was wiped — `dist/host-app` should only contain files from the
   latest build (one `main-*.js`, matching hashes in `index.html`).
2. Force Nx to ignore cache: `rm -rf dist/host-app && npx nx build host-app --skip-nx-cache`
   then rerun `npm run build:desktop` or the manual cargo step above.
3. Nuclear — corrupt/moved `target/` cache (see below): `cargo clean` in
   `desktop/src-tauri`, then `npm run build:desktop`.

What each clean step removes:

| Step | Removes |
|------|---------|
| `rm -rf dist/host-app` (default in all production builds) | Orphaned JS chunks, stale `index.html` |
| `touch build.rs` (default in `build-desktop.sh`) | Forces Tauri codegen to re-read dist |
| `npx nx build host-app --skip-nx-cache` | Nx-restored dist from an old cache entry |
| `cargo clean` in `desktop/src-tauri` | Rust `target/` including old embedded assets |

### `npx tauri build` blocked by inotify watch limit

On Linux, `npx tauri build --no-bundle` may fail with:

```
failed to watch .../Cargo.toml: OS file watch limit reached
```

Workarounds:

1. Raise the limit (needs sudo): `sudo sysctl -w fs.inotify.max_user_watches=524288`
2. Stop other file-watching dev servers (wrangler, `ng serve`, etc.) to free watches
3. Use the manual cargo fallback above with `--features tauri/custom-protocol`

### Moving the project directory corrupts the Tauri build cache

`tauri-build` bakes absolute `OUT_DIR` paths into `target/`. If the repo is
moved/renamed (e.g. `personal/johnnyone` → `personal/apps/johnnyone`), the next
build fails with:

```
failed to read plugin permissions: ... /target/release/build/tauri-*/out/permissions/app/.../app_hide.toml: No such file or directory
```

Fix: `cargo clean` in `desktop/src-tauri`, then `npx tauri build --no-bundle`
again (full recompile, ~2 min).

## Local-dev launch identity

`lokal.yaml` defines the seeded dev IDs the binary expects when run against the
**deployed** dev worker:

```bash
JOHNNYONE_TENANT_ID=00000000-0000-0000-0000-000000000001
JOHNNYONE_USER_ID=00000000-0000-0000-0000-000000000002
```

For the web relay to actually route to a running binary, the logged-in user's
JWT subject must match `JOHNNYONE_USER_ID` — otherwise the worker resolves a
different (or no) `desktop_node` and RPC/terminal calls never reach it.

After initiative 4 (fail-closed GraphQL auth), `registerDesktopNode` and
other worker GraphQL calls require `Authorization: Bearer`. Rebuild the
desktop **before or with** that worker. **Do not deploy** the auth
worker from an agent. Full L1–L7 / D12 procedure:
`/home/creepy/Documents/Workspace/.johnnyone/initiatives/a53df1e5-4dd6-4226-9506-83698bcbd643/plan/phases/03-acceptance/artifacts/human-cutover.md`.

### `JOHNNYONE_HOST_ADDR`: keep it on loopback

The engine binds its host API on `JOHNNYONE_HOST_ADDR` (default `127.0.0.1:7788`). Keep it on
loopback. Do not bind `0.0.0.0` or a LAN IP: the GraphQL surface trusts any caller that sends no
`Origin` (that is how the agents' `curl`s work), including `setSetting` and `mintActionLink`.

Three guards sit in front of it. They do different jobs:

- **Peer address** (`host/origin_guard.rs`, `reject_non_loopback_peer`). This is the outermost layer
  over GraphQL, its websocket and `/mcp`. A TCP peer that is not loopback (`127.0.0.0/8`, `::1`,
  `::ffff:127.x`) gets **HTTP 403 "non-loopback peer refused"**, whatever headers it sends. This is
  the only guard that stops another machine, if the host is ever bound off loopback. It has no
  opt-out.
- **Host header** (`host_header_allowed`). A `Host` that is not `127.0.0.1`, `localhost` or `[::1]`
  on the bound port gets 403 "unexpected Host header". `/mcp` accepts only `127.0.0.1` and
  `localhost`. The client writes this header, so it is a **DNS-rebinding defence only**: a non-browser
  client can send `Host: 127.0.0.1:7788` from anywhere.
- **Origin** (`allow_request_with`). This refuses cross-site browser pages. It is a **browser
  defence only**: a request with no `Origin` is allowed.

Treat the peer guard as defence in depth, not as permission to bind off loopback. The only supported
way to reach the host API (:7788) from another machine is an SSH tunnel to the loopback address,
`ssh -L 7788:127.0.0.1:7788 <host>`, so the engine sees a loopback peer and a loopback `Host`. The
web UI's remote path is the relay (`docs/host-transport.md`).

## Providers (CLI TUIs)

Terminal-mode providers run the CLI in a tmux pane (`desktop/src-tauri/src/
terminal.rs::provider_command`). Currently: `claude_code`, `codex`, `cline`,
`ollama`, `grok`, `shell`. Adding one touches: `providers/mod.rs` (the
`CliProvider` enum + `as_str`/`from_str`/`default_command`),
`services/providers.rs` (detection list), `terminal.rs::provider_command`
(launch args), the chat-mode matches in `commands/chat.rs`, `services/
chat_host.rs`, `agent/mod.rs` (reject or implement), and the frontend dropdowns
(`web/.../terminal.page.html`, `ui/.../provider-selector.component.ts`).

- **Grok** supports both modes: terminal TUI (`grok --always-approve` in a tmux
  pane) and chat/planner headless (`grok --output-format streaming-json --single`
  with `-r` for session resume).

## Terminal backend: tmux (default) or dtach (opt-in)

Agent sessions run in `tmux` by default. Launch the desktop with
`JOHNNYONE_TERMINAL_BACKEND=dtach` and NEW owned sessions run under **dtach** instead
(`desktop/src-tauri/src/dtach.rs`): input is written to the session as raw bytes, and output is
logged byte-for-byte by `script`, whether or not anything is watching. Needs `dtach` and
util-linux `script` on PATH; Linux only.

- Files per session, in `$XDG_RUNTIME_DIR/johnnyone-dtach/` (override: `JOHNNYONE_DTACH_DIR`):
  `johnnyone_<sessionId>.sock` (input + resize), `.log` (raw output, kept after the session
  ends), `.pid`, `.size`, and `.done` for a held session whose program has exited.
- Watch one by hand: `dtach -a <dir>/johnnyone_<sessionId>.sock` (detach by closing the terminal —
  the detach key is disabled so every byte reaches the agent), or `tail -f` the `.log`.
- The backend is per SESSION, carried by its pane id (`dtach:<name>` vs tmux's `%N`), so tmux
  sessions, attached external tmux sessions and dtach sessions coexist on one host.
- **Plan-chat agents always run on dtach**, whatever the setting (`plan_agent_pane.rs`,
  `DtachPanes`). Each agent has one HELD session (kept after a turn exits so the last reply stays
  readable, like tmux's `remain-on-exit`); a later turn replaces the program and APPENDS to the same
  log, so earlier turns stay on screen. `dtach` must be installed on every host.
- **The question watcher reads dtach sessions** through the dtach screen model
  (`dtach::screen_text`), and still reads any tmux panes left from before the move.

## Terminal attach path (debugging "stuck attaching")

The terminal does NOT use the GraphQL relay-RPC path. The browser (and
partner clients) opens a **separate** WebSocket to the worker
(`/api/relay/ws?clientType=mobile`). The JWT (or `?token=` fallback) is sent on
upgrade; the worker validates it, resolves the caller's `desktop_node`
**server-side** from the token (tenant+user), never from a client-supplied
`nodeId`, and routes to the matching `ChatRelayDO`. A session-ownership gate
rejects foreign `sessionId` (returns `forbidden_session` ack). The DO forwards
`terminal_*` envelopes to the desktop (`clientType=desktop`) and streams
`terminal_screen` frames back. Desktop logs `terminal_command received from
relay` and `terminal_command failed error=…` (in `agent/mod.rs`) to localize
failures. (See also `docs/api-partner/` for the partner WSS contract.)

### `forbidden_session` does NOT only mean "foreign session"

The gate calls `verifySessionOwnership` → `relayRpc` → `requireIdentity`. That context carries no
`request`, so `requireIdentity` uses its already-verified-socket branch (D13), which trusts
`ctx.auth` ids **only when `isAuthenticated === true`**. If the flag is missing, it throws
`UNAUTHENTICATED` — which is not one of the transport messages `verifySessionOwnership` re-throws,
so it is swallowed into `owned = false` and the client just sees `forbidden_session`. Every
client→desktop control (`visual_subscribe`/`visual_refresh`/`stream_subscribe`/terminal input) rides
this gate, so one bad ctx silently kills all live terminal streaming for remote clients while
GraphQL keeps working.

**Triage:** if the desktop log shows **no** `terminal_command received from relay` line for the
attempt, the deny happened worker-side, not on the host. Split the two deny branches by whether a
`get_session` RPC reached the host at all (the auth-context guard replies without one) — and note
that the initiative console masks a dead stream with its `capturePrimaryScreen` poll, so check the
plain shell surface's RAW view (`/shells/:id/raw`), which has no poll and fails visibly. The URL must
carry `/raw`: bare `/shells/:id` now renders the transcript, which is fed by the *stream* lane, so a
populated transcript says nothing about whether visual streaming is alive.

## TWO GraphQL surfaces — the console picks one, with no fallback

There are two independent schemas, and **a field the console selects must exist on BOTH**:

| Surface | Schema source | Reached when |
|---|---|---|
| Worker | `worker/schema/*.graphql` + `worker/resolvers/**` | remote browser (`johnnyone.pages.dev`) |
| Desktop host | `desktop/src-tauri/src/host/mod.rs` (`QueryRoot`/`MutationRoot`, async-graphql) | page served on `localhost` — i.e. the desktop app |

`GraphQLClient.queryPreferLocalHost()` (`ui/src/services/graphql-client.ts`) routes to
`127.0.0.1:7788` whenever `window.location.hostname` is `localhost`/`127.0.0.1`, and **falls back to
nothing** — if the host schema lacks the field, the query hard-errors
(`Unknown field "X" on type "QueryRoot"`) and the calling page shows a load error.

**Symptom to recognise:** a feature works in a remote browser but is broken *only in the desktop app*
(or vice-versa). That asymmetry almost always means schema drift, not a logic bug.

Adding a field used by the console is therefore a **two-file change minimum** — the worker schema AND
`host/mod.rs`. Real incident: tmux attach shipped worker-only, so `listTmuxSessions`, `attachedTmux`
on `AiSession`, and `tmuxSessionName` on `CreateAiSessionInput` were all missing on the host; the
Shells page issued both calls in one `Promise.all`, so the desktop app showed an empty, errored list.

Check parity by introspecting the running host directly:

```bash
curl -s -X POST http://127.0.0.1:7788/graphql -H 'content-type: application/json' \
  -d '{"query":"{ __type(name:\"AiSession\"){ fields{ name } } }"}'
# and the exact query the client sends — probe with the SAME field set, or the gap hides
```

## Deploying — use the `lokal` CLI

Deploy with the **`lokal` CLI** (preferred — wraps build + Cloudflare deploy).
**Live production uses `--env prod`**, not `dev`.

```bash
# From personal/apps/johnnyone/
npm run deploy:web                      # web/Pages: fresh build + lokal cf pages deploy --env prod
npm run deploy:worker                   # worker only → lokal cf worker deploy --env prod
lokal cf deploy --env prod              # worker + Pages, both
lokal cf db migrate --env prod          # apply D1 migrations (remote)
lokal cf db status --env prod           # see applied vs pending migrations
lokal cf worker secrets list --env prod # verify JWT_SECRET is set
```

`npm run deploy:web` is the D12-safe wrapper: it runs
`nx build web --skip-nx-cache && lokal cf worker deploy --env prod && lokal cf pages deploy --env prod`
(`package.json` `deploy:web`). Worker-only is `npm run deploy:worker`.
Related build-only scripts: `npm run build:web` (fast, cached) and
`npm run build:web:fresh` (clean, no cache). The raw
`PATH="$PWD/node_modules/.bin:$PATH" lokal cf pages deploy --env prod` still works
if you want to deploy an already-built `dist/web` without rebuilding.

### Resource names (lokal CLI convention)

Lokal names Cloudflare resources from `lokal.yaml` `project.slug` + `--env`:

| Env | Worker script | D1 database | Example URL |
|---|---|---|---|
| **prod** | `johnnyone` | `johnnyone-db` | `https://johnnyone.ethan-353.workers.dev` |
| **dev** | `johnnyone-dev` | `johnnyone-dev-db` | `https://johnnyone-dev.ethan-353.workers.dev` |
| **qa** | `johnnyone-qa` | `johnnyone-qa-db` | `https://johnnyone-qa.ethan-353.workers.dev` |

Notes:

- `worker/worker.yaml` `name: hub` is **legacy** — it is **not** part of the
  deployed worker name anymore (old names like `johnnyone-hub` /
  `johnnyone-dev-hub` are obsolete).
- The middle segment in `*.workers.dev` URLs (here `ethan-353`) is assigned by
  Cloudflare per account — not something we configure in the repo. Record the
  full hostname from deploy output.
- Pages project name is always `johnnyone` (slug from `lokal.yaml`), regardless
  of worker env → `https://johnnyone.pages.dev`.

### Staging: `oxen` (not production)

`--env oxen` is the staging environment for the oxen work. It lives in the **`static`** Cloudflare
account, not the production one, so it cannot touch the live J1.

```bash
lokal cf deploy --env oxen --cf-account static   # worker + web, one deploy
```

- One worker, `johnnyone-oxen`, serves the web build and the API at **https://oxen.lokalbase.app**
  (single-domain mode: `environments.oxen.domain` with no `worker_domain`). D1: `johnnyone-oxen-db`.
- The hostname is attached with a zone **route**, `oxen.lokalbase.app/*` → `johnnyone-oxen`, added
  once by hand. `lokal` skips its own custom-domain step here because `~/.lokal/cf.yaml` names no
  zone for `static`; the zone's wildcard record already brings the hostname to Cloudflare. Always
  write the hostname in full in a route — a `*` in the host part would catch every app in the zone.
- Seeds do not run for this env (`lokal` seeds only dev/qa). The tenant and admin were inserted
  once with a password that is NOT the dev-seed one; it is kept outside the repo.
- Staging desktop: run a second engine with its own port and database, e.g.
  `JOHNNYONE_HOST_ADDR=127.0.0.1:7799 JOHNNYONE_DB_PATH=~/.local/share/johnnyone-oxen/johnnyone.db
  JOHNNYONE_WORKER_URL=https://oxen.lokalbase.app JOHNNYONE_TERMINAL_BACKEND=dtach`.

### Post-deploy smoke check

```bash
curl -s https://johnnyone.ethan-353.workers.dev/graphql \
  -H 'content-type: application/json' \
  -d '{"query":"{ __typename }"}'
# expect: {"data":{"__typename":"Query"}}
```

If you get `error code: 1101` or a worker exception, see **JWT_SECRET** below.

### Deploy gotchas

**1. JWT_SECRET on a new worker name**

`JWT_SECRET` is required in production. Cloudflare stores it as a **write-only**
secret — you cannot read it back from the API.

- **First deploy** to a *new* worker script name: lokal skips the pre-deploy
  secrets check (worker did not exist yet). The upload succeeds even when
  `JWT_SECRET` is missing.
- **Symptom:** deploy prints `✓ Worker: johnnyone` but GraphQL returns
  `error code: 1101`.
- **Fix:** set the secret on the **new** script name before calling the worker
  live:

  ```bash
  # Use the SAME value as the old worker if you want existing logins to keep working
  lokal cf worker secrets set --env prod --name JWT_SECRET --value '<secret>'

  # Or generate a fresh one (all users must log in again):
  echo -n "$(openssl rand -base64 48)" | \
    lokal cf worker secrets set --env prod --name JWT_SECRET
  ```

  When migrating from a legacy name (`johnnyone-hub`), list secrets on the old
  script to confirm `JWT_SECRET` exists, then **re-set the same value** on
  `johnnyone`. Only a human with the original value can do this — CF will not
  export it.

  ```bash
  lokal cf worker secrets list --env prod   # target: johnnyone
  # legacy script (manual wrangler / dashboard): johnnyone-hub
  ```

**2. D1 migrations on an existing prod database**

`lokal cf worker deploy` runs pending migrations before uploading the worker.
If the prod D1 already has tables from a legacy deploy, a migration that uses
bare `ALTER TABLE … ADD COLUMN` can fail with `duplicate column name`.

- Check state: `lokal cf db status --env prod`
- Prefer **idempotent** migrations (`CREATE TABLE IF NOT EXISTS` with all
  columns inline; avoid redundant `ALTER`s on re-runnable paths).
- Do **not** assume a fresh database — `johnnyone-db` may already contain
  tenants, `desktop_nodes`, etc.

**3. Nx build cache (stale Pages bundle)**

If `lokal cf pages deploy` / `nx build web` reports cache hits after you changed
`web/` or `ui/`, force a rebuild before deploying:

```bash
rm -rf .nx/cache dist/web dist/ui
npx nx build web --skip-nx-cache
```

**4. `lokal cf pages deploy` needs `nx` on PATH**

The pages deploy runs `nx build web` in a subshell. If you see `nx: not found`,
prefix PATH:

```bash
PATH="$PWD/node_modules/.bin:$PATH" lokal cf pages deploy --env prod
```

**5. Lokal CLI changes require a rebuild**

If you change resource naming or deploy logic in `lokal/apps/lokal-infra/`,
rebuild and relink the CLI before deploying:

```bash
cd lokal/apps/lokal-infra
npm run -w @lokal/cli build
```

**6. Discord action links: the secret, migration 0005 and the base URL**

Action links (`worker/lib/action-links/`, host side `desktop/src-tauri/src/services/action_links.rs`)
need three things on the worker before they work:

- **`ACTION_LINK_SECRET`**: the HS256 key that signs every link, at least 32 characters. It is a
  wrangler secret listed under `secrets:` in `lokal.yaml`, and it never goes in git. Set it once per
  environment (`wrangler secret put ACTION_LINK_SECRET`, against the generated config under
  `~/.lokal/simulators/johnnyone/<env>/`). While it is unset, minting and redeeming **fail closed**:
  `mintActionLink` errors and every `/act` link is refused. Rotating it voids every outstanding link,
  which is harmless because a link lives 120 s.
- **D1 migration `0005_action_links.sql`**: creates `action_link_redemptions` (the single-use
  ledger), `action_link_events` (the audit) and `action_link_mints`. `lokal cf worker deploy`
  applies it with the other pending migrations. Check with `lokal cf db status --env prod` first.
  It was edited in place before its first deploy, so if any D1 already shows 0005 as applied from
  an earlier build, compare its tables with the file before relying on it.
- **`ACTION_LINK_BASE_URL`** (optional var): the web origin that serves `/act`, which is the origin
  every minted URL points at. It defaults to `https://johnnyone.pages.dev`. Set it only for a
  staging or local worker whose console is served elsewhere, or the links will open production.

The host keeps the minted-link registry in memory, so restarting the engine within 2 minutes of a
mint makes those links answer "J1 restarted, so ask for a new link". This is expected.

### Setting up the `lokal` CLI (not installed by default)

The CLI source lives at **`lokal/apps/lokal-infra/`**. Build + link it once:

```bash
cd lokal/apps/lokal-infra
npm install --legacy-peer-deps   # AWS-CDK deps have a peer conflict; plain install ERESOLVE-fails
npm run -w @lokal/cli build
npm link -w @lokal/cli            # exposes `lokal` on PATH
lokal --help                     # verify; `lokal cf --help` for Cloudflare ops
```

> The lokal-infra `README.md` is stale — it documents the older AWS/CDK modules
> (`api/db/auth/spa/dns`) and does **not** mention the Cloudflare `cf` module,
> but the CLI does implement `lokal cf …` (see
> `packages/cli/cloudformation/cdk/bin/cli.ts`).

### Cloudflare credentials (required by `lokal cf`)

`lokal cf` resolves credentials from **either** (see
`packages/cli/cloudflare/config.ts`):

- env: `CLOUDFLARE_API_TOKEN` + `CLOUDFLARE_ACCOUNT_ID`, **or**
- `~/.lokal/cf.yaml` with `api_token` + `account_id` for the account (johnnyone
  uses account `elitechance`, per `lokal.yaml`).

These are the **maintainer's secrets** for the `elitechance` account. An agent
can build the web bundle and the binary, and set up the lokal CLI, but **cannot
authenticate to Cloudflare without those credentials** — the human must provide
them (env vars for the session, or a populated `~/.lokal/cf.yaml`).

### Last-resort fallback (no lokal)

```bash
rm -rf .nx/cache dist/web dist/ui && npx nx build web --skip-nx-cache
npx wrangler pages deploy dist/web/browser --project-name johnnyone   # needs `wrangler login` / CLOUDFLARE_API_TOKEN
# Worker: use lokal cf worker deploy --env prod — wrangler.toml is generated under ~/.lokal/simulators/johnnyone/prod/
```
