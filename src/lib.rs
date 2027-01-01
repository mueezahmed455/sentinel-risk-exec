use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;

const BPS_DENOMINATOR: i128 = 10_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Buy,
    Sell,
}

/// Pre-trade order intent denominated in exact integer units and minor currency units (e.g. cents).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrderIntent {
    pub client_order_id: String,
    pub symbol: String,
    pub side: Side,
    pub qty: i64,
    pub price: i64,
}

/// Executed fill denominated in exact integer units and minor currency units.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fill {
    pub fill_id: String,
    pub symbol: String,
    pub side: Side,
    pub qty: i64,
    pub price: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FillStatus {
    Applied,
    Duplicate,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RiskConfig {
    pub max_order_notional: i64,
    pub max_symbol_exposure: i64,
    pub max_gross_exposure: i64,
    pub max_orders_per_window: usize,
    pub window_ms: u64,
    pub max_daily_drawdown_bps: i64,
    pub max_price_move_bps: i64,
}

impl RiskConfig {
    pub fn validate(&self) -> Result<(), RiskError> {
        if self.max_order_notional <= 0
            || self.max_symbol_exposure <= 0
            || self.max_gross_exposure <= 0
            || self.max_orders_per_window == 0
            || self.window_ms == 0
            || self.max_daily_drawdown_bps <= 0
            || self.max_daily_drawdown_bps > 10_000
            || self.max_price_move_bps <= 0
            || self.max_price_move_bps > 10_000
        {
            return Err(RiskError::InvalidConfig);
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KillSwitchState {
    Running,
    Halted {
        reason: String,
        watermark: i64,
        equity: i64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RejectReason {
    MaxOrderNotional { notional: i64, limit: i64 },
    MaxSymbolExposure { symbol: String, exposure: i64, limit: i64 },
    MaxGrossExposure { exposure: i64, limit: i64 },
    RateLimitExceeded { count: usize, limit: usize, window_ms: u64 },
    VolatilityHalt { symbol: String, move_bps: Option<i64>, limit_bps: i64 },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Approved,
    Rejected(RejectReason),
    Halted {
        reason: String,
        watermark: i64,
        equity: i64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuditEvent {
    OrderVerdict {
        ts_ms: u64,
        client_order_id: String,
        replayed: bool,
        verdict: Verdict,
    },
    KillSwitchTripped {
        ts_ms: u64,
        reason: String,
        watermark: i64,
        equity: i64,
    },
    KillSwitchReset {
        ts_ms: u64,
        operator: String,
        note: String,
        new_watermark: i64,
    },
    VolatilityHaltTriggered {
        ts_ms: u64,
        symbol: String,
        prev_price: i64,
        new_price: i64,
        move_bps: i64,
    },
    VolatilityHaltCleared {
        ts_ms: u64,
        symbol: String,
        operator: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReconciliationReport {
    pub cash: i64,
    pub realized_pnl: i64,
    pub unrealized_pnl: i64,
    pub equity: i64,
    pub expected_equity: i64,
    pub balanced: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RiskError {
    InvalidConfig,
    InvalidInput(&'static str),
    Overflow,
    IdempotencyConflict { id: String },
    MissingMarkPrice { symbol: String },
    NotHalted,
}

impl fmt::Display for RiskError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidConfig => write!(f, "invalid risk configuration"),
            Self::InvalidInput(msg) => write!(f, "invalid input: {msg}"),
            Self::Overflow => write!(f, "exact integer arithmetic overflow"),
            Self::IdempotencyConflict { id } => {
                write!(f, "idempotency conflict for id '{id}'")
            }
            Self::MissingMarkPrice { symbol } => {
                write!(f, "missing mark price for symbol '{symbol}'")
            }
            Self::NotHalted => write!(f, "kill switch is not halted"),
        }
    }
}

impl std::error::Error for RiskError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Lot {
    qty: i64, // signed: >0 long, <0 short
    price: i64,
}

/// Out-of-band pre-trade risk engine with kill-switch state machine and exact-integer ledger.
pub struct RiskFirewall {
    config: RiskConfig,
    initial_equity: i64,
    cash: i64,
    realized_pnl: i64,
    high_watermark: i64,
    kill_switch: KillSwitchState,
    positions: BTreeMap<String, i64>,
    lots: BTreeMap<String, VecDeque<Lot>>,
    mark_prices: BTreeMap<String, i64>,
    halted_symbols: BTreeSet<String>,
    order_timestamps: VecDeque<u64>,
    order_cache: BTreeMap<String, (OrderIntent, Verdict)>,
    fill_cache: BTreeMap<String, Fill>,
    audit_log: Vec<AuditEvent>,
}

impl RiskFirewall {
    pub fn new(config: RiskConfig, initial_equity: i64) -> Result<Self, RiskError> {
        config.validate()?;
        if initial_equity <= 0 {
            return Err(RiskError::InvalidInput("initial_equity must be positive"));
        }
        Ok(Self {
            config,
            initial_equity,
            cash: initial_equity,
            realized_pnl: 0,
            high_watermark: initial_equity,
            kill_switch: KillSwitchState::Running,
            positions: BTreeMap::new(),
            lots: BTreeMap::new(),
            mark_prices: BTreeMap::new(),
            halted_symbols: BTreeSet::new(),
            order_timestamps: VecDeque::new(),
            order_cache: BTreeMap::new(),
            fill_cache: BTreeMap::new(),
            audit_log: Vec::new(),
        })
    }

    pub fn config(&self) -> &RiskConfig {
        &self.config
    }

    pub fn cash(&self) -> i64 {
        self.cash
    }

    pub fn realized_pnl(&self) -> i64 {
        self.realized_pnl
    }

    pub fn high_watermark(&self) -> i64 {
        self.high_watermark
    }

    pub fn kill_switch(&self) -> &KillSwitchState {
        &self.kill_switch
    }

    pub fn position(&self, symbol: &str) -> i64 {
        self.positions.get(symbol).copied().unwrap_or(0)
    }

    pub fn mark_price(&self, symbol: &str) -> Option<i64> {
        self.mark_prices.get(symbol).copied()
    }

    pub fn audit_log(&self) -> &[AuditEvent] {
        &self.audit_log
    }

    /// Computes exact mark-to-market equity (`cash + sum(pos * mark)`).
    pub fn equity(&self) -> Result<i64, RiskError> {
        let mut total = self.cash;
        for (symbol, &qty) in &self.positions {
            if qty == 0 {
                continue;
            }
            let mark = self
                .mark_prices
                .get(symbol)
                .copied()
                .ok_or_else(|| RiskError::MissingMarkPrice {
                    symbol: symbol.clone(),
                })?;
            let value = qty.checked_mul(mark).ok_or(RiskError::Overflow)?;
            total = total.checked_add(value).ok_or(RiskError::Overflow)?;
        }
        Ok(total)
    }

    /// Computes exact unrealized PnL across all open FIFO lots.
    pub fn unrealized_pnl(&self) -> Result<i64, RiskError> {
        let mut total: i64 = 0;
        for (symbol, lots) in &self.lots {
            if lots.is_empty() {
                continue;
            }
            let mark = self
                .mark_prices
                .get(symbol)
                .copied()
                .ok_or_else(|| RiskError::MissingMarkPrice {
                    symbol: symbol.clone(),
                })?;
            for lot in lots {
                let diff = mark.checked_sub(lot.price).ok_or(RiskError::Overflow)?;
                let pnl = lot.qty.checked_mul(diff).ok_or(RiskError::Overflow)?;
                total = total.checked_add(pnl).ok_or(RiskError::Overflow)?;
            }
        }
        Ok(total)
    }

    /// Verifies exact ledger identity: `equity == initial_equity + realized_pnl + unrealized_pnl`.
    pub fn reconcile(&self) -> Result<ReconciliationReport, RiskError> {
        let unrealized_pnl = self.unrealized_pnl()?;
        let equity = self.equity()?;
        let expected_equity = self
            .initial_equity
            .checked_add(self.realized_pnl)
            .and_then(|v| v.checked_add(unrealized_pnl))
            .ok_or(RiskError::Overflow)?;
        Ok(ReconciliationReport {
            cash: self.cash,
            realized_pnl: self.realized_pnl,
            unrealized_pnl,
            equity,
            expected_equity,
            balanced: equity == expected_equity,
        })
    }

    /// Updates a symbol's mark price, checks volatility halt threshold, and evaluates daily drawdown.
    pub fn update_mark(&mut self, symbol: &str, price: i64, ts_ms: u64) -> Result<(), RiskError> {
        if symbol.trim().is_empty() {
            return Err(RiskError::InvalidInput("symbol must not be empty"));
        }
        if price <= 0 {
            return Err(RiskError::InvalidInput("mark price must be positive"));
        }

        if let Some(&prev) = self.mark_prices.get(symbol) {
            let move_bps = price_move_bps(prev, price)?;
            if move_bps > self.config.max_price_move_bps {
                self.halted_symbols.insert(symbol.to_string());
                self.audit_log.push(AuditEvent::VolatilityHaltTriggered {
                    ts_ms,
                    symbol: symbol.to_string(),
                    prev_price: prev,
                    new_price: price,
                    move_bps,
                });
            }
        }

        self.mark_prices.insert(symbol.to_string(), price);
        self.evaluate_drawdown(ts_ms)?;
        Ok(())
    }

    /// Clears a symbol's volatility halt after operator review.
    pub fn clear_volatility_halt(
        &mut self,
        symbol: &str,
        operator: &str,
        ts_ms: u64,
    ) -> Result<(), RiskError> {
        if operator.trim().is_empty() {
            return Err(RiskError::InvalidInput("operator must not be empty"));
        }
        self.halted_symbols.remove(symbol);
        self.audit_log.push(AuditEvent::VolatilityHaltCleared {
            ts_ms,
            symbol: symbol.to_string(),
            operator: operator.to_string(),
        });
        Ok(())
    }

    /// Evaluates a pre-trade order intent idempotently and records the verdict in the audit log.
    pub fn check_order(&mut self, order: OrderIntent, ts_ms: u64) -> Result<Verdict, RiskError> {
        validate_order(&order)?;

        if let Some((cached_order, cached_verdict)) = self.order_cache.get(&order.client_order_id) {
            if cached_order == &order {
                let verdict = cached_verdict.clone();
                self.audit_log.push(AuditEvent::OrderVerdict {
                    ts_ms,
                    client_order_id: order.client_order_id,
                    replayed: true,
                    verdict: verdict.clone(),
                });
                return Ok(verdict);
            }
            return Err(RiskError::IdempotencyConflict {
                id: order.client_order_id,
            });
        }

        let verdict = self.evaluate_order(&order, ts_ms)?;
        if verdict == Verdict::Approved {
            self.order_timestamps.push_back(ts_ms);
        }

        self.order_cache
            .insert(order.client_order_id.clone(), (order.clone(), verdict.clone()));
        self.audit_log.push(AuditEvent::OrderVerdict {
            ts_ms,
            client_order_id: order.client_order_id,
            replayed: false,
            verdict: verdict.clone(),
        });
        Ok(verdict)
    }

    /// Records an executed fill idempotently using exact-integer cash and FIFO lot accounting.
    pub fn record_fill(&mut self, fill: Fill, ts_ms: u64) -> Result<FillStatus, RiskError> {
        if fill.fill_id.trim().is_empty() {
            return Err(RiskError::InvalidInput("fill_id must not be empty"));
        }
        if fill.symbol.trim().is_empty() {
            return Err(RiskError::InvalidInput("symbol must not be empty"));
        }
        if fill.qty <= 0 || fill.price <= 0 {
            return Err(RiskError::InvalidInput("fill qty and price must be positive"));
        }

        if let Some(prev) = self.fill_cache.get(&fill.fill_id) {
            if prev == &fill {
                return Ok(FillStatus::Duplicate);
            }
            return Err(RiskError::IdempotencyConflict { id: fill.fill_id });
        }

        let notional = fill.qty.checked_mul(fill.price).ok_or(RiskError::Overflow)?;
        let signed_qty = match fill.side {
            Side::Buy => fill.qty,
            Side::Sell => fill.qty.checked_neg().ok_or(RiskError::Overflow)?,
        };
        let next_cash = match fill.side {
            Side::Buy => self.cash.checked_sub(notional).ok_or(RiskError::Overflow)?,
            Side::Sell => self.cash.checked_add(notional).ok_or(RiskError::Overflow)?,
        };
        let current_pos = self.position(&fill.symbol);
        let next_pos = current_pos
            .checked_add(signed_qty)
            .ok_or(RiskError::Overflow)?;

        let mut next_lots = self
            .lots
            .get(&fill.symbol)
            .cloned()
            .unwrap_or_default();
        let pnl_delta = apply_fill_to_lots(&mut next_lots, signed_qty, fill.price)?;
        let next_realized = self
            .realized_pnl
            .checked_add(pnl_delta)
            .ok_or(RiskError::Overflow)?;

        self.cash = next_cash;
        self.realized_pnl = next_realized;
        if next_pos == 0 {
            self.positions.remove(&fill.symbol);
        } else {
            self.positions.insert(fill.symbol.clone(), next_pos);
        }
        if next_lots.is_empty() {
            self.lots.remove(&fill.symbol);
        } else {
            self.lots.insert(fill.symbol.clone(), next_lots);
        }

        // Seed mark only on first sight so fills never mask an abrupt mark jump.
        self.mark_prices
            .entry(fill.symbol.clone())
            .or_insert(fill.price);
        self.fill_cache.insert(fill.fill_id.clone(), fill);
        self.evaluate_drawdown(ts_ms)?;
        Ok(FillStatus::Applied)
    }

    /// Explicitly resets a halted kill switch after operator risk review, rebasing the watermark.
    pub fn reset_kill_switch(
        &mut self,
        operator: &str,
        note: &str,
        ts_ms: u64,
    ) -> Result<(), RiskError> {
        if operator.trim().is_empty() || note.trim().is_empty() {
            return Err(RiskError::InvalidInput(
                "operator and note must not be empty",
            ));
        }
        if !matches!(self.kill_switch, KillSwitchState::Halted { .. }) {
            return Err(RiskError::NotHalted);
        }
        let current_equity = self.equity()?;
        self.high_watermark = current_equity;
        self.kill_switch = KillSwitchState::Running;
        self.audit_log.push(AuditEvent::KillSwitchReset {
            ts_ms,
            operator: operator.to_string(),
            note: note.to_string(),
            new_watermark: current_equity,
        });
        Ok(())
    }

    fn evaluate_order(&mut self, order: &OrderIntent, ts_ms: u64) -> Result<Verdict, RiskError> {
        if let KillSwitchState::Halted {
            reason,
            watermark,
            equity,
        } = &self.kill_switch
        {
            return Ok(Verdict::Halted {
                reason: reason.clone(),
                watermark: *watermark,
                equity: *equity,
            });
        }

        if self.halted_symbols.contains(&order.symbol) {
            return Ok(Verdict::Rejected(RejectReason::VolatilityHalt {
                symbol: order.symbol.clone(),
                move_bps: None,
                limit_bps: self.config.max_price_move_bps,
            }));
        }

        if let Some(&mark) = self.mark_prices.get(&order.symbol) {
            let move_bps = price_move_bps(mark, order.price)?;
            if move_bps > self.config.max_price_move_bps {
                return Ok(Verdict::Rejected(RejectReason::VolatilityHalt {
                    symbol: order.symbol.clone(),
                    move_bps: Some(move_bps),
                    limit_bps: self.config.max_price_move_bps,
                }));
            }
        }

        let notional = order.qty.checked_mul(order.price).ok_or(RiskError::Overflow)?;
        if notional > self.config.max_order_notional {
            return Ok(Verdict::Rejected(RejectReason::MaxOrderNotional {
                notional,
                limit: self.config.max_order_notional,
            }));
        }

        let signed_qty = match order.side {
            Side::Buy => order.qty,
            Side::Sell => order.qty.checked_neg().ok_or(RiskError::Overflow)?,
        };
        let current_pos = self.position(&order.symbol);
        let projected_pos = current_pos
            .checked_add(signed_qty)
            .ok_or(RiskError::Overflow)?;
        let order_ref_price = self
            .mark_prices
            .get(&order.symbol)
            .copied()
            .unwrap_or(order.price);
        let projected_sym_exposure = projected_pos
            .checked_abs()
            .ok_or(RiskError::Overflow)?
            .checked_mul(order_ref_price)
            .ok_or(RiskError::Overflow)?;
        if projected_sym_exposure > self.config.max_symbol_exposure {
            return Ok(Verdict::Rejected(RejectReason::MaxSymbolExposure {
                symbol: order.symbol.clone(),
                exposure: projected_sym_exposure,
                limit: self.config.max_symbol_exposure,
            }));
        }

        let mut projected_gross = projected_sym_exposure;
        for (sym, &qty) in &self.positions {
            if sym == &order.symbol || qty == 0 {
                continue;
            }
            let mark = self
                .mark_prices
                .get(sym)
                .copied()
                .ok_or_else(|| RiskError::MissingMarkPrice {
                    symbol: sym.clone(),
                })?;
            let sym_exp = qty
                .checked_abs()
                .ok_or(RiskError::Overflow)?
                .checked_mul(mark)
                .ok_or(RiskError::Overflow)?;
            projected_gross = projected_gross
                .checked_add(sym_exp)
                .ok_or(RiskError::Overflow)?;
        }
        if projected_gross > self.config.max_gross_exposure {
            return Ok(Verdict::Rejected(RejectReason::MaxGrossExposure {
                exposure: projected_gross,
                limit: self.config.max_gross_exposure,
            }));
        }

        self.prune_order_window(ts_ms);
        if self.order_timestamps.len() >= self.config.max_orders_per_window {
            return Ok(Verdict::Rejected(RejectReason::RateLimitExceeded {
                count: self.order_timestamps.len(),
                limit: self.config.max_orders_per_window,
                window_ms: self.config.window_ms,
            }));
        }

        Ok(Verdict::Approved)
    }

    fn prune_order_window(&mut self, now_ms: u64) {
        while let Some(&front) = self.order_timestamps.front() {
            if now_ms.saturating_sub(front) >= self.config.window_ms {
                self.order_timestamps.pop_front();
            } else {
                break;
            }
        }
    }

    fn evaluate_drawdown(&mut self, ts_ms: u64) -> Result<(), RiskError> {
        let equity = self.equity()?;
        if equity > self.high_watermark {
            self.high_watermark = equity;
        }
        if matches!(self.kill_switch, KillSwitchState::Halted { .. }) {
            return Ok(());
        }
        if self.high_watermark <= 0 {
            return Ok(());
        }
        let drawdown = self
            .high_watermark
            .checked_sub(equity)
            .ok_or(RiskError::Overflow)?;
        if drawdown <= 0 {
            return Ok(());
        }
        let lhs = i128::from(drawdown)
            .checked_mul(BPS_DENOMINATOR)
            .ok_or(RiskError::Overflow)?;
        let rhs = i128::from(self.high_watermark)
            .checked_mul(i128::from(self.config.max_daily_drawdown_bps))
            .ok_or(RiskError::Overflow)?;
        if lhs >= rhs {
            let reason = format!(
                "daily drawdown limit breached (watermark={}, equity={}, limit_bps={})",
                self.high_watermark, equity, self.config.max_daily_drawdown_bps
            );
            self.kill_switch = KillSwitchState::Halted {
                reason: reason.clone(),
                watermark: self.high_watermark,
                equity,
            };
            self.audit_log.push(AuditEvent::KillSwitchTripped {
                ts_ms,
                reason,
                watermark: self.high_watermark,
                equity,
            });
        }
        Ok(())
    }
}

fn validate_order(order: &OrderIntent) -> Result<(), RiskError> {
    if order.client_order_id.trim().is_empty() {
        return Err(RiskError::InvalidInput("client_order_id must not be empty"));
    }
    if order.symbol.trim().is_empty() {
        return Err(RiskError::InvalidInput("symbol must not be empty"));
    }
    if order.qty <= 0 || order.price <= 0 {
        return Err(RiskError::InvalidInput("order qty and price must be positive"));
    }
    Ok(())
}

/// Computes `ceil(|new - prev| * 10_000 / prev)` without floats so a 1-unit breach over limit trips.
fn price_move_bps(prev: i64, new: i64) -> Result<i64, RiskError> {
    let diff = if new >= prev {
        new.checked_sub(prev).ok_or(RiskError::Overflow)?
    } else {
        prev.checked_sub(new).ok_or(RiskError::Overflow)?
    };
    let numer = i128::from(diff)
        .checked_mul(BPS_DENOMINATOR)
        .ok_or(RiskError::Overflow)?;
    let denom = i128::from(prev);
    let q = numer / denom;
    let r = numer % denom;
    let bps = if r > 0 {
        q.checked_add(1).ok_or(RiskError::Overflow)?
    } else {
        q
    };
    i64::try_from(bps).map_err(|_| RiskError::Overflow)
}

fn apply_fill_to_lots(
    lots: &mut VecDeque<Lot>,
    mut remaining: i64,
    fill_price: i64,
) -> Result<i64, RiskError> {
    let mut realized: i64 = 0;

    while remaining != 0 {
        let Some(front) = lots.front() else {
            break;
        };
        // Opposite sign means closing existing exposure.
        if (front.qty > 0 && remaining > 0) || (front.qty < 0 && remaining < 0) {
            break;
        }
        let lot = lots.pop_front().expect("checked front exists");
        let lot_abs = lot.qty.checked_abs().ok_or(RiskError::Overflow)?;
        let rem_abs = remaining.checked_abs().ok_or(RiskError::Overflow)?;
        let matched = lot_abs.min(rem_abs);

        let pnl = if lot.qty > 0 {
            let diff = fill_price.checked_sub(lot.price).ok_or(RiskError::Overflow)?;
            matched.checked_mul(diff).ok_or(RiskError::Overflow)?
        } else {
            let diff = lot.price.checked_sub(fill_price).ok_or(RiskError::Overflow)?;
            matched.checked_mul(diff).ok_or(RiskError::Overflow)?
        };
        realized = realized.checked_add(pnl).ok_or(RiskError::Overflow)?;

        if lot_abs > matched {
            let leftover = lot_abs.checked_sub(matched).ok_or(RiskError::Overflow)?;
            let signed_leftover = if lot.qty > 0 {
                leftover
            } else {
                leftover.checked_neg().ok_or(RiskError::Overflow)?
            };
            lots.push_front(Lot {
                qty: signed_leftover,
                price: lot.price,
            });
            remaining = 0;
        } else {
            let left = rem_abs.checked_sub(matched).ok_or(RiskError::Overflow)?;
            remaining = if remaining > 0 {
                left
            } else {
                left.checked_neg().ok_or(RiskError::Overflow)?
            };
        }
    }

    if remaining != 0 {
        lots.push_back(Lot {
            qty: remaining,
            price: fill_price,
        });
    }

    Ok(realized)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_config() -> RiskConfig {
        RiskConfig {
            max_order_notional: 50_000,
            max_symbol_exposure: 100_000,
            max_gross_exposure: 150_000,
            max_orders_per_window: 3,
            window_ms: 1_000,
            max_daily_drawdown_bps: 500, // 5.00%
            max_price_move_bps: 300,     // 3.00%
        }
    }

    fn order(id: &str, symbol: &str, side: Side, qty: i64, price: i64) -> OrderIntent {
        OrderIntent {
            client_order_id: id.to_string(),
            symbol: symbol.to_string(),
            side,
            qty,
            price,
        }
    }

    #[test]
    fn exact_integer_overflow_guard() {
        let mut fw = RiskFirewall::new(base_config(), 1_000_000).unwrap();
        let err = fw
            .check_order(order("ovf-1", "AAPL", Side::Buy, i64::MAX, 2), 1)
            .unwrap_err();
        assert_eq!(err, RiskError::Overflow);

        let err = fw
            .record_fill(
                Fill {
                    fill_id: "f-ovf".to_string(),
                    symbol: "AAPL".to_string(),
                    side: Side::Buy,
                    qty: i64::MAX,
                    price: 2,
                },
                2,
            )
            .unwrap_err();
        assert_eq!(err, RiskError::Overflow);
    }

    #[test]
    fn enforces_notional_symbol_and_gross_caps() {
        let mut fw = RiskFirewall::new(base_config(), 500_000).unwrap();
        fw.update_mark("AAPL", 100, 1).unwrap();
        fw.update_mark("MSFT", 100, 1).unwrap();

        // Notional breach: 600 * 100 = 60_000 > 50_000
        let v = fw
            .check_order(order("n-1", "AAPL", Side::Buy, 600, 100), 10)
            .unwrap();
        assert_eq!(
            v,
            Verdict::Rejected(RejectReason::MaxOrderNotional {
                notional: 60_000,
                limit: 50_000,
            })
        );

        // Fill 800 AAPL @ 100 => symbol exposure 80_000
        fw.record_fill(
            Fill {
                fill_id: "f-aapl".to_string(),
                symbol: "AAPL".to_string(),
                side: Side::Buy,
                qty: 800,
                price: 100,
            },
            15,
        )
        .unwrap();

        // Symbol exposure breach: (800 + 300) * 100 = 110_000 > 100_000
        let v = fw
            .check_order(order("s-1", "AAPL", Side::Buy, 300, 100), 20)
            .unwrap();
        assert_eq!(
            v,
            Verdict::Rejected(RejectReason::MaxSymbolExposure {
                symbol: "AAPL".to_string(),
                exposure: 110_000,
                limit: 100_000,
            })
        );

        // Fill 400 MSFT @ 100 => gross exposure = 80_000 + 40_000 = 120_000
        fw.record_fill(
            Fill {
                fill_id: "f-msft".to_string(),
                symbol: "MSFT".to_string(),
                side: Side::Buy,
                qty: 400,
                price: 100,
            },
            25,
        )
        .unwrap();

        // Gross exposure breach: 120_000 + 40_000 = 160_000 > 150_000
        let v = fw
            .check_order(order("g-1", "MSFT", Side::Buy, 400, 100), 30)
            .unwrap();
        assert_eq!(
            v,
            Verdict::Rejected(RejectReason::MaxGrossExposure {
                exposure: 160_000,
                limit: 150_000,
            })
        );

        // Within all caps: 120_000 + 20_000 = 140_000 <= 150_000
        let v = fw
            .check_order(order("ok-1", "MSFT", Side::Buy, 200, 100), 35)
            .unwrap();
        assert_eq!(v, Verdict::Approved);
    }

    #[test]
    fn sliding_window_rate_limit_and_expiry() {
        let mut fw = RiskFirewall::new(base_config(), 500_000).unwrap();
        assert_eq!(
            fw.check_order(order("r-1", "AAPL", Side::Buy, 10, 100), 1_000)
                .unwrap(),
            Verdict::Approved
        );
        assert_eq!(
            fw.check_order(order("r-2", "AAPL", Side::Buy, 10, 100), 1_200)
                .unwrap(),
            Verdict::Approved
        );
        assert_eq!(
            fw.check_order(order("r-3", "AAPL", Side::Buy, 10, 100), 1_500)
                .unwrap(),
            Verdict::Approved
        );

        let v = fw
            .check_order(order("r-4", "AAPL", Side::Buy, 10, 100), 1_999)
            .unwrap();
        assert_eq!(
            v,
            Verdict::Rejected(RejectReason::RateLimitExceeded {
                count: 3,
                limit: 3,
                window_ms: 1_000,
            })
        );

        // At t=2_000 the order from t=1_000 has expired from the 1_000ms window.
        assert_eq!(
            fw.check_order(order("r-5", "AAPL", Side::Buy, 10, 100), 2_000)
                .unwrap(),
            Verdict::Approved
        );
    }

    #[test]
    fn idempotency_replay_and_conflict() {
        let mut fw = RiskFirewall::new(base_config(), 500_000).unwrap();
        let o = order("idem-1", "AAPL", Side::Buy, 10, 100);
        assert_eq!(fw.check_order(o.clone(), 10).unwrap(), Verdict::Approved);
        // Exact replay returns cached verdict without consuming extra audit confusion or error.
        assert_eq!(fw.check_order(o, 20).unwrap(), Verdict::Approved);
        assert!(matches!(
            fw.audit_log().last(),
            Some(AuditEvent::OrderVerdict { replayed: true, .. })
        ));

        // Conflicting payload on same client_order_id returns IdempotencyConflict.
        let err = fw
            .check_order(order("idem-1", "AAPL", Side::Buy, 20, 100), 30)
            .unwrap_err();
        assert_eq!(
            err,
            RiskError::IdempotencyConflict {
                id: "idem-1".to_string()
            }
        );

        let fill = Fill {
            fill_id: "fill-1".to_string(),
            symbol: "AAPL".to_string(),
            side: Side::Buy,
            qty: 10,
            price: 100,
        };
        assert_eq!(fw.record_fill(fill.clone(), 40).unwrap(), FillStatus::Applied);
        assert_eq!(fw.record_fill(fill, 41).unwrap(), FillStatus::Duplicate);
        assert_eq!(fw.position("AAPL"), 10);
        assert_eq!(fw.cash(), 499_000);

        let err = fw
            .record_fill(
                Fill {
                    fill_id: "fill-1".to_string(),
                    symbol: "AAPL".to_string(),
                    side: Side::Sell,
                    qty: 10,
                    price: 100,
                },
                42,
            )
            .unwrap_err();
        assert_eq!(
            err,
            RiskError::IdempotencyConflict {
                id: "fill-1".to_string()
            }
        );
    }

    #[test]
    fn volatility_halt_on_mark_jump_and_order_price() {
        let mut fw = RiskFirewall::new(base_config(), 500_000).unwrap();
        fw.update_mark("AAPL", 10_000, 1).unwrap();

        // Order price deviates 400 bps > 300 bps limit.
        let v = fw
            .check_order(order("vol-ord", "AAPL", Side::Buy, 1, 10_400), 2)
            .unwrap();
        assert_eq!(
            v,
            Verdict::Rejected(RejectReason::VolatilityHalt {
                symbol: "AAPL".to_string(),
                move_bps: Some(400),
                limit_bps: 300,
            })
        );

        // Abrupt mark price jump halts the symbol until explicitly cleared.
        fw.update_mark("AAPL", 10_500, 3).unwrap();
        let v = fw
            .check_order(order("vol-halt", "AAPL", Side::Buy, 1, 10_500), 4)
            .unwrap();
        assert!(matches!(
            v,
            Verdict::Rejected(RejectReason::VolatilityHalt { .. })
        ));

        // Unrelated symbol remains tradable.
        assert_eq!(
            fw.check_order(order("msft-ok", "MSFT", Side::Buy, 1, 10_000), 5)
                .unwrap(),
            Verdict::Approved
        );

        fw.clear_volatility_halt("AAPL", "risk-ops", 6).unwrap();
        assert_eq!(
            fw.check_order(order("aapl-ok", "AAPL", Side::Buy, 1, 10_500), 7)
                .unwrap(),
            Verdict::Approved
        );
    }

    #[test]
    fn kill_switch_trips_on_high_watermark_drawdown_and_requires_explicit_reset() {
        let mut fw = RiskFirewall::new(base_config(), 100_000).unwrap();
        fw.record_fill(
            Fill {
                fill_id: "f1".to_string(),
                symbol: "NVDA".to_string(),
                side: Side::Buy,
                qty: 100,
                price: 200,
            },
            1,
        )
        .unwrap();

        // Mark up pushes high watermark to 102_000 (+2_000 unrealized).
        fw.update_mark("NVDA", 220, 2).unwrap();
        assert_eq!(fw.high_watermark(), 102_000);
        assert_eq!(fw.kill_switch(), &KillSwitchState::Running);

        // Drop from 220 -> 165 => equity = 80_000 + 16_500 = 96_500.
        // Drawdown = 102_000 - 96_500 = 5_500 (~539 bps >= 500 bps).
        fw.update_mark("NVDA", 165, 3).unwrap();
        assert!(matches!(
            fw.kill_switch(),
            KillSwitchState::Halted {
                watermark: 102_000,
                equity: 96_500,
                ..
            }
        ));

        let v = fw
            .check_order(order("after-halt", "MSFT", Side::Buy, 1, 100), 4)
            .unwrap();
        assert!(matches!(
            v,
            Verdict::Halted {
                watermark: 102_000,
                equity: 96_500,
                ..
            }
        ));

        // Empty operator or note must fail.
        assert!(fw.reset_kill_switch("", "reviewed", 5).is_err());
        assert!(fw.reset_kill_switch("alice", "", 5).is_err());

        fw.reset_kill_switch("alice", "exposure hedged and reviewed", 6)
            .unwrap();
        assert_eq!(fw.kill_switch(), &KillSwitchState::Running);
        assert_eq!(fw.high_watermark(), 96_500);
        assert_eq!(
            fw.check_order(order("after-reset", "MSFT", Side::Buy, 1, 100), 7)
                .unwrap(),
            Verdict::Approved
        );
    }

    #[test]
    fn zero_slippage_reconciliation_across_long_partial_and_short_flip() {
        let mut fw = RiskFirewall::new(base_config(), 100_000).unwrap();
        fw.update_mark("SPY", 500, 1).unwrap();

        // Buy 10 @ 500 (zero slippage vs mark)
        fw.record_fill(
            Fill {
                fill_id: "r1".to_string(),
                symbol: "SPY".to_string(),
                side: Side::Buy,
                qty: 10,
                price: 500,
            },
            2,
        )
        .unwrap();
        let rec = fw.reconcile().unwrap();
        assert!(rec.balanced);
        assert_eq!(rec.equity, 100_000);
        assert_eq!(rec.realized_pnl, 0);
        assert_eq!(rec.unrealized_pnl, 0);

        // Sell 15 @ 500 -> closes 10 long, opens 5 short (still zero slippage vs mark)
        fw.record_fill(
            Fill {
                fill_id: "r2".to_string(),
                symbol: "SPY".to_string(),
                side: Side::Sell,
                qty: 15,
                price: 500,
            },
            3,
        )
        .unwrap();
        assert_eq!(fw.position("SPY"), -5);
        let rec = fw.reconcile().unwrap();
        assert!(rec.balanced);
        assert_eq!(rec.equity, 100_000);

        // Mark moves down to 480 => short gains 5 * 20 = +100 unrealized
        fw.update_mark("SPY", 480, 4).unwrap();
        let rec = fw.reconcile().unwrap();
        assert!(rec.balanced);
        assert_eq!(rec.unrealized_pnl, 100);
        assert_eq!(rec.equity, 100_100);

        // Cover 5 @ 480 -> realized +100, unrealized 0, flat position
        fw.record_fill(
            Fill {
                fill_id: "r3".to_string(),
                symbol: "SPY".to_string(),
                side: Side::Buy,
                qty: 5,
                price: 480,
            },
            5,
        )
        .unwrap();
        assert_eq!(fw.position("SPY"), 0);
        let rec = fw.reconcile().unwrap();
        assert!(rec.balanced);
        assert_eq!(rec.realized_pnl, 100);
        assert_eq!(rec.unrealized_pnl, 0);
        assert_eq!(rec.equity, 100_100);
        assert_eq!(rec.cash, 100_100);
    }
}
