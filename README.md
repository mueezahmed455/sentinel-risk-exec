# sentinel-risk-exec

[![CI](https://github.com/mueezahmed455/sentinel-risk-exec/actions/workflows/ci.yml/badge.svg)](https://github.com/mueezahmed455/sentinel-risk-exec/actions/workflows/ci.yml)

Pure Rust (`std`-only, `edition = "2024"`) out-of-band pre-trade risk engine, kill-switch state machine, and idempotent exact-integer balance ledger.

## Scope Note

This repository ships:
- Out-of-band pre-trade risk firewall (`RiskFirewall`) with `RiskConfig`
- Exact-integer (`i64` minor units, checked arithmetic, zero floats) balance and FIFO lot ledger with reconciliation
- Kill-switch state machine (`Running -> Halted { reason, watermark, equity }`) requiring explicit operator `reset_kill_switch`
- Per-symbol volatility halt on abrupt mark-price or order-price jumps (`max_price_move_bps`)
- Idempotent order intent and fill handling with conflict detection (`RiskError::IdempotencyConflict`)
- Sliding-window order rate limiting and structured audit log
- Runnable demo (`src/main.rs`) and unit test suite (`src/lib.rs`)

Live Tokio, Postgres, Redis, and broker transports are future adapters and are intentionally not implemented here.

## Run

```bash
cargo test
cargo run
```
