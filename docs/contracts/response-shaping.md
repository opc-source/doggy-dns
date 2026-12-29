# Response shaping

- `[response] rotate_answers` (default `true`) rotates only the trailing A/AAAA
  run as one tail, one step per rotated response on one process-wide cursor.
  Everything ahead keeps its position (a `CNAME` stays first); a non-address
  tail neither rotates nor advances the cursor. XDP hits replay the order stored
  when the entry was written until its TTL expires. A weighted answer resolves
  to one selected A/AAAA record per response, so `rotate_answers` has nothing
  to rotate on it.
- Middleware: `before_request` runs in configured order; `ShortCircuit` answers
  `REFUSED`. `after_request` receives elapsed time plus the final outcome
  (response code, authority, answer count).
