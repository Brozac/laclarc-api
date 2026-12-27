# Property models — the money path, model-checked

The specs behind the unit tests, written for an explicit-state property checker
(45 KB, zero dependencies, from the 100x-engineer-skill methodology — six kinds
of property: state, transitions, preconditions, postconditions, invariants,
liveness). Each run visits **every reachable state**, so a pass is a proof for
the model and its bounds. Run them with node (CI does):

```sh
node tests/property-models/model-wallet-alert.mjs   # exit 0 = proof
node tests/property-models/model-number-walk.mjs    # exit 0 = proof
BUGGY=1 node tests/property-models/model-wallet-alert.mjs   # reproduces the old bug, exit 1
```

## model-wallet-alert.mjs — `wallet.rs::maybe_min_alert`

The wallet-floor alert machine: fires once per under-floor episode, **re-arms
on recovery** (the flag `CJ_WALLET_MIN_ALERT` is cleared when the balance
returns to the floor). The pre-fix production shape — flag set, never cleared —
fails the `RE-ARM-recovered-clears-flag` invariant and the
`flag-must-follow-the-under-floor-decision` postcondition with the stuck
witness `{balance:20, alertFlag:true}`: exactly one alert would ever fire.

## model-number-walk.mjs — `extract_cj_number.rs` + the booking loop

The CJ order-number walk: the first free `STORE-n` candidate books, bumps are
recorded per walk distance, the cap ends the walk honestly (`dead`), and the
walk always terminates. `NUMBER_WALK_CAP` is modeled at 2 instead of 50 — the
shape is the same, the state space is tiny.

## What the models leave out (stated as assumptions in each file)

Non-duplicate CJ errors (they break the loop and the rpc returns the error by
design), concurrent writers (the worker is single-threaded per event), and the
production alerts counter (no property reads it — a boolean stands in).
