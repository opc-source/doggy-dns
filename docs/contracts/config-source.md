# Configuration source, LKG and local reload

- A local file is either the complete runtime document or a fixed Nacos
  bootstrap selected by `[config] source`. Changing the source or bootstrap
  requires a restart. Unknown fields are rejected at every level; each plugin
  kind accepts only its own fields. `${ENV_VAR}` expansion runs before
  deserialization everywhere, including disabled sections; a missing variable
  is fatal. Require an enabled plugin and validate ACL, RRL and XDP settings
  even when disabled. MCP `get_config` returns normalized, redacted TOML from
  the unexpanded source.
- A Nacos bootstrap allows only top-level `config`, `server`, `control`,
  `observability` and `xdp`; the Nacos runtime document owns only `response`,
  `middleware`, `acl`, `rrl`, `views` and `plugins`. Cross-boundary fields fail
  even set to defaults. SIGHUP reads the startup source and never modifies the
  bootstrap.
- Nacos Config uses only the SDK `ConfigService`: read before subscribing and
  share one service for both operations. Use SDK environment precedence, let
  the SDK parse `server_addr` and resolve its own overrides, and load its disk
  cache by default. The runtime document is limited to 8 MiB. The LKG directory
  is keyed by the exact expanded bootstrap `server_addr`, namespace, group and
  data ID; changing SDK overrides that select another source or tenant leaves
  that key unchanged. Recheck the SDK snapshot after registration, on
  notification and before publication.
- At cold start validate the SDK document even on a disk hit. On any read
  failure, timeout, empty or oversized document, TOML parse error, failed
  environment expansion or validation error, revalidate a same-source LKG of
  any age against the current bootstrap; fail startup only when no valid LKG
  exists or plugin construction fails. Persist accepted unexpanded documents
  asynchronously after DNS bind or successful publication. A live failure
  preserves memory and the running bootstrap; omitted runtime fields return to
  defaults and a rejected candidate preserves the running version and LKG.
- SIGHUP reads the startup source, expands and validates the entire candidate,
  then publishes one snapshot for new requests and query-facing MCP calls.
  Reject the whole candidate on validation, construction or unsupported
  changes, preserving unaffected plugin resources, ACL/RRL overrides, rotation
  cursor and XDP cache. ACL, RRL and view changes publish through a coordinated
  kernel bypass. Reschedule SQL polls from the last completion without
  interrupting the current round. There is no automatic file watcher.
- The [local reload matrix](../configuration.md#local-reload) lists the online
  field updates. MCP reload controls, generations and status fields are
  specified in [control.md](control.md#control-and-observability); view reload
  rules are in [views.md](views.md).
