# Candidate N order tested for new-build safety

The scope is a single key and serialized operations. Each arrow is a single-store atomic write. **Bold** marks the commit point. Use #590's existing flags only. Old-build interleavings fail the compatibility checks.

## Reads

Keep Candidate N's first-match order. DEL returns absent. SUP consults only K. Migrated reads require both K and F to be readable. With both readable, a differing non-empty F entry overrides K. Untracked reads require readable F; a present F entry wins, otherwise fall back to K's value or absent. Pure keychain mode with K unavailable returns unavailable and refuses mutations.

## Save with F readable

| State | K available | K unavailable, fallback mode |
|---|---|---|
| DEL | K := v → F −entry → **S −deleted +migrated** | F := v → **S −deleted −migrated −superseded** |
| SUP | **K := v** → F −entry → S −superseded +migrated | F := v → **S −superseded −migrated** |
| D | S +superseded → **K := v** → F −entry → S −superseded | S −migrated → **F := v** |
| E | S −migrated → K := v → **S +migrated +superseded** → F −entry → S −superseded | S −migrated → **F := v** |
| A or C without F entry | S +migrated → **K := v** | **F := v** |
| B, C with equal F entry, C′ | K := v → **S +migrated +superseded** → F −entry → S −superseded | **F := v** |

A K refusal before commit may route to fallback, using the durable flags at the cut and requiring readable F. Stops before the commit point report refusal. Cleanup failures after commit report success with any applicable warning. A readable file lacking the entry needs no F removal write. S changes are additive/removal only as shown.

## Save with F unreadable

| State | K available | K unavailable |
|---|---|---|
| DEL | K := v → **S −deleted +migrated +superseded** | Refuse |
| SUP | **K := v** | Refuse |
| Migrated | Refuse | Refuse |
| Untracked | Refuse | Refuse |

DEL's superseded marker suppresses a leftover file entry if F is repaired. SUP already provides that protection.

## Delete and read housekeeping

- Delete with K available: **S +deleted +superseded** → F −entry → K delete. Try native cleanup independently of F cleanup.
- Delete in fallback mode with K unavailable: **S +deleted** → F −entry. An F cleanup refusal leaves the tombstone in force.
- Load with both stores readable: B imports the same value to K then marks migrated. C marks migrated. C′ and E perform no writes. SUP with a K value removes F, then atomically clears superseded and marks migrated. No other load writes.
- Get only performs the SUP cleanup. Read housekeeping runs with K available and F readable. Cleanup can cause loss of availability under a subsequent lock or read fault. No write commit is assigned to a read.

The model checks no wrong token, no failed-save token, and retention of the committed token until replacement or delete. The existing #590 writer can acknowledge a bulk K save with stale F still present, or fail a write after changing the only committed copy. This order makes no compatibility guarantee for that writer.

