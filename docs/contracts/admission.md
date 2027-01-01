# Admission and response flags

- Select the source view once at dispatch, then run ACL → EDNS version →
  opcode → `before_request` → parse → class/transfer gate → authority chain →
  RRL (client UDP) → `after_request`.
- Listener ACL precedence is deny → allow → default. Drop silently or return
  `REFUSED` with AA=RA=0. XDP enforces UDP ACL before cache lookup, including
  plain non-QUERY refusals. EDNS, TSIG, malformed UDP and claims over 271
  bytes go to userspace for refusal. Without an ACL both families can
  still serve cache hits.
- EDNS versions above 0 get `BADVERS`. Echo supported OPT with version 0,
  advertised size and DO. Non-QUERY opcodes get `NOTIMP` with opcode echoed.
  TSIG-signed queries get `REFUSED` before middleware. Refuse non-IN and
  AXFR/IXFR after middleware but before any authority.
- Except ACL refusals, early replies (including short-circuit, `FORMERR` and
  empty-chain `REFUSED`) set RA only if the chain contains a
  `native`, `forward` or `recursive` resolver.

## Response rate limiting

- [RRL](../configuration.md#response-rate-limiting-rrl) is opt-in. Charge
  every handler or XDP client UDP reply by masked prefix and category
  (positive, NODATA, NXDOMAIN, referral, error), including overlay and resolver
  replies. Normalize IPv4-mapped clients in both limiters. Exempt clients,
  ACL drops, streams and internal refresh spend nothing. Hickory can send
  decode `FORMERR` before dispatch.
- Slip every Nth excess category reply as TC preserving flags, RCODE and OPT.
  Zero slip, errors and exhausted aggregate byte or response budgets drop.
  Never cache drops or slips. A failed UDP send retains the verdict, reports
  `SERVFAIL` locally and to middleware, and neither caches nor retries.
- `log_only` sends and caches normally. Simulated drops spend no aggregate
  budget and simulated slips reserve the full reply size.
- Userspace evicts the oldest admitted prefix at capacity. Newly enabled
  budgets start full and active balances survive rate changes. A window change
  or re-enable resets every userspace budget. XDP charges hits and plain ACL
  refusals separately per CPU. An effective aggregate rate change resets that
  budget. A window change or re-enable resets both. The
  kernel rounds a configured byte rate up per CPU, and a per-CPU response
  budget keeps a minimum burst of one reply with fractional refill. Configure
  a byte window that fits at least one expected answer per active CPU.
- Reload updates the configured ACL/RRL baseline while any runtime override
  stays effective; reset restores the latest baseline, not the startup one.
  MCP writes and reload commits serialize through the policy writer, and
  effective policies are re-read under that lock before kernel publication.
  During kernel sync and after failure, pass affected queries to userspace
  until success. The switch applies to packets that begin after it is written;
  a packet already past that read can still observe a table mid-rebuild. A
  failed map rebuild (override or reload) keeps the bypass active and retries
  the latest effective policies in the background; an
  override's initial bypass failure still leaves the previous kernel policy
  active until a retry succeeds. For a reload, an initial bypass failure
  rejects the whole candidate. Log failures.
- A poisoned RRL admission or policy-writer lock is recovered, so limiting and
  later policy changes keep working instead of failing permanently.
