# Optional Codex quota card

Build with `cargo build --release --features codex-quota`. The default feature
set is empty. Only `plugins/mod.rs` registers this provider; the application
creates `config.d/85-codex-quota.toml` if no `codex-weekly` card exists. The main
card reuses the standard MetricCard renderer, preserving configured
background SVG, thresholds, transitions, sizing and normal/compact layouts. Core
configurations use the existing opaque card `plugin` table. No provider-specific
actions, command protocols or core model fields are required.

See [config.example.toml](config.example.toml). Runtime accounts, credentials,
proxy and executable locations belong in user configuration, never in source.
Normal quota collection needs no Node, shell, curl or Codex subprocess. Optional
keyring reads use libsecret's `secret-tool`; it is not used for collection. Adding
and renewing an authorization uses the official Codex app-server device flow;
set `codex_binary` if the CLI is not available on the service's PATH. Reopening
authorization for an existing account verifies its identity before replacing
credentials. Cancelling removes the isolated temporary CODEX_HOME and terminates
its app-server process group.

## Request lifecycle

- One reused reqwest client per card: fixed HTTPS endpoints, no redirects,
  bounded response size, 3 second connect timeout and configurable overall
  request timeout (default 15 seconds).
- At most four accounts update concurrently. Automatic batches coalesce;
  simultaneous explicit refreshes share one forced update generation.
- The system Codex home is owned by Codex: due/401 recovery invokes only
  `account/read { refreshToken: true }` through a bounded official app-server
  process, validates the returned file identity, and preserves the latest live
  credentials into the matching saved profile. It never starts login or a model
  request. Plugin-managed inactive profiles renew natively; external profiles
  must be renewed by their owner. Plugin renewal and account mutations share a
  cross-process gate, plus per-file in-process single-flight. Cancellation of a
  page does not abandon an in-flight token exchange before persistence.
- The main card refreshes only its default account. Opening the dialog refreshes
  all accounts with bounded concurrency, retaining independent sibling snapshots.
- Success TTL is 60/30/15/5 seconds at less than 75%, at least 75%, 90%, and 99%
  used respectively. Exhausted Codex windows wait until their declared reset
  (or five minutes if unknown), rather than polling every five seconds. A declared
  reset boundary can shorten the TTL. Explicit
  refresh bypasses success TTL, preserving failure and rate-limit backoff.
- Transient network/server/decoding failures use exponential backoff with
  jitter (30 seconds initially, up to about 18 minutes). Invalid or revoked
  authentication requires a new grant, with a 10 minute cooldown. HTTP 400
  renewal failures inspect the OAuth error code rather than assuming all are
  revoked grants. HTTP 429 honors Retry-After up to one hour, including on manual
  refresh/switch. Credential rotation clears only authentication cooldown;
  successful data remains visible on failures with its age and retry countdown.
  Account identity must match before a retained snapshot can be displayed.
- Reset-credit expiry details update only while the account dialog is open,
  normally at most every five minutes; explicit refresh requests fresh details.
  Usage is fetched before optional detail requests so 401 recovery cannot
  leave the detail request using a stale token.
- A shared watch snapshot updates the quota card and open account dialog.
  Local countdown projection never requests remote data. Hidden cards/dialogs
  and a paused runtime stop scheduling new automatic requests. Existing bounded
  requests can finish; explicit user actions remain available.

## Account storage and switching

The default mapping is `XDG_CONFIG_HOME/pulsedeck/codex-accounts.json` and the
credential vault is `XDG_STATE_HOME/pulsedeck/codex-accounts`. The legacy mapping
format (`id`, `label`, `auth_file` or `codex_home`, `default`) is supported.
Without a mapping, an existing `CODEX_HOME/auth.json` is offered. An empty
installation can add its first account from the dialog.

Legacy mappings pointing at live CLI credentials are detached into independent
profiles before normal use. Switching preserves current live tokens, archives
an unregistered active ChatGPT account when space permits, validates file-store
and workspace constraints, and updates CLI credentials and the card default.
Switching first validates/renews target credentials and reads its usage without
changing the current login. A private durable `.switch.json` intent in the vault
is written before replacing the live file. Startup recovers a matching interrupted
transition; unexpected external changes stop recovery without overwriting login.
Credentials and mapping are read back after writes. External Codex processes do
not participate in PulseDeck's lock, so external writes remain observationally
checked rather than guaranteed atomic across applications. Already running Codex
windows must be reopened to read the new login. API-key/keyring logins are not
silently converted. Removing an account offers either forgetting the mapping or
also deleting its
plugin-managed credential. External/shared references and the current login are
protected. The mapping is published before deleting credentials: a cleanup failure
retains the file and is reported, rather than leaving a selectable broken record.
The active login cannot be removed until another account is selected.

Credentials use private directories (0700), files (0600), temporary-file writes,
fsync and atomic rename. Short storage mutations use a cross-process file lock.
Tokens, OAuth responses, account ids and proxy credentials are never displayed
or logged. JWT timestamps are metadata for renewal; they do not establish
subscription expiry. Subscription end uses its separate subscription claim and
can change on renewal. Login renewal cannot extend a paid subscription.

The scheduling and account-isolation approach is informed by
[WSL043/dsh-codex-subscription](https://github.com/WSL043/dsh-codex-subscription).
PulseDeck uses its own Rust implementation; it does not load that plugin or its
JavaScript runtime. Authentication follows the official
[Codex app-server documentation](https://learn.chatgpt.com/docs/app-server).

## Optional keyring and diagnostics

`credential_store = "file"` is the default. Set `credential_store = "keyring"`
to migrate only plugin-owned profiles into the desktop Secret Service. This
requires libsecret's `secret-tool` and an unlocked keyring. Commands use fixed
arguments, bounded execution and private stdin; tokens are never arguments or
stderr output. Managed auth files retain only an opaque item reference. Each
write uses a new item, verifies it before publishing the reference, and then
removes the old item. Switching materializes the selected credentials in the
system Codex file store, as required by Codex; staging device login also briefly
uses its isolated private file. Existing rollback backups are not migrated or
erased. Switching the setting back to `file` does not silently export existing
keyring secrets; their references remain readable.

The account dialog's **Copy diagnostics** action includes numbered account states,
cache ages, cooldowns and runtime flags, without names, emails, token hashes,
workspace/account ids, proxy URLs or private paths. All of these features remain
inside this optional plugin; configured backgrounds and display rules are unchanged.

## Earned reset actions

Expand the existing subscription/reset-credit summary in an account row. The
collapsed row retains its four-line layout. The expanded list shows every
returned available Codex reset credit, with its full local grant/expiry date and
a separate **Use** button. Rows are sorted by earliest known expiry, then oldest
grant time; undated credits sort last. The action confirms the exact selected
account and credit and never substitutes the first available credit.

Opening the expander reads current credit details through
`account/rateLimits/read`; ordinary automatic collection still uses native HTTP.
`reset_below_percent` defaults to **5.0**. Use buttons are disabled when the weekly
remaining percentage is unknown or greater than or equal to that threshold.
Immediately before submitting any consumption request, including retries, the
app-server's fresh weekly window is checked against the same strict threshold.
A rejected live check updates the visible quota/inventory without consuming a
credit. Unknown prior attempts stay unresolved if the quota gate prevents a
retry; refreshing the list is always read-only.

The action runs an isolated, bounded app-server with ephemeral external-token
authentication. Only that account's current access token is sent over private
stdin; no refresh token is copied and no current Codex login is switched. This
uses the documented experimental external-token authentication surface and needs
a compatible CLI. API errors never silently select another credit.

Each confirmed attempt writes a private `reset-<account-id>.json` operation record
next to the quota cache before sending a consuming request. A random UUID and
explicit credit ID are reused after timeouts or application restarts. Unknown
results expose **Retry previous reset**, and block a new attempt or account
removal until resolved. Known outcomes impose a short cooldown. Duplicate
responses are treated as success for the original operation, never a new card.
Pre-submission failures can be retried as a new confirmed selection; ambiguous
submitted requests always retain their original identity and key.

After a result, fresh limits and credit inventory are read from the server.
If that read fails, the native collector makes a forced follow-up query, preserving
failure cooldowns. A pending refresh flag prevents an exhausted cached window
from postponing this recovery until its old reset date. Startup also reconciles
completed operation timestamps against saved quota ages to recover a crash
between recording success and saving its fresh snapshot. Counts and percentages
are not guessed from the consume response. Installing or opening the account
dialog never consumes a reset; only its explicit confirmation can submit one.

### CLI 常驻后端

账号切换只保存配置的 CODEX_HOME 下的凭据，不自动停止或重启后端。“CLI 凭据 / 已选择”表示磁盘凭据，不代表运行中的后端已重新加载。

账号弹窗提供“重启 Codex 后端”和“停止 Codex 后端”两个按钮，确认会中断任务后，核对目录对应的进程、所有者和控制 socket，通过配置的 codex_binary 执行官方 `app-server daemon restart` 或 `stop`，随后只读检查状态。重启要求新进程 PID 与旧进程不同，并已在控制 socket 上就绪；后端未运行时两者都不会启动它。不直接发送进程信号。

官方 `app-server daemon version` 在后端未运行时以非零状态退出，插件据此再确认控制 socket 无法连接，才判定为“未运行”，不会把正常停止误报为命令失败。等待时间按 `app-server-daemon/settings.json` 的 `shutdownGraceSeconds`（默认 60，最多 300 秒）再加 120 秒；超时不会杀掉官方客户端，避免后端停在半途。已打开的 CLI 窗口需要重新连接。全部实现位于可选 codex-quota feature，不依赖外置脚本或私有路径。
