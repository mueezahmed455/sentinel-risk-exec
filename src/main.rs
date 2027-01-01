use sentinel_risk_exec::{Fill, OrderIntent, RiskConfig, RiskFirewall, Side};

fn main() {
    let config = RiskConfig {
        max_order_notional: 50_000,    // $500.00 (minor units: cents)
        max_symbol_exposure: 100_000,  // $1,000.00
        max_gross_exposure: 150_000,   // $1,500.00
        max_orders_per_window: 5,
        window_ms: 1_000,
        max_daily_drawdown_bps: 500,   // 5.00%
        max_price_move_bps: 300,       // 3.00%
    };

    let mut fw = RiskFirewall::new(config, 100_000).expect("valid config");
    fw.update_mark("AAPL", 1_000, 1).expect("seed AAPL mark");
    fw.update_mark("MSFT", 2_000, 1).expect("seed MSFT mark");

    // 1. Normal approved order.
    let ord1 = OrderIntent {
        client_order_id: "ord-001".to_string(),
        symbol: "AAPL".to_string(),
        side: Side::Buy,
        qty: 20,
        price: 1_000,
    };
    let v1 = fw.check_order(ord1.clone(), 10).expect("check ord1");
    println!("1. normal order: {v1:?}");

    // 2. Duplicate idempotent retry returns cached verdict.
    let v2 = fw.check_order(ord1, 15).expect("replay ord1");
    println!("2. idempotent retry: {v2:?}");

    // 3. Volatility halt triggered by abrupt 10% mark move on MSFT.
    fw.update_mark("MSFT", 2_200, 20).expect("msft jump");
    let v3 = fw
        .check_order(
            OrderIntent {
                client_order_id: "ord-002".to_string(),
                symbol: "MSFT".to_string(),
                side: Side::Buy,
                qty: 5,
                price: 2_200,
            },
            25,
        )
        .expect("check halted msft");
    println!("3. volatility halt: {v3:?}");

    // 4. Notional breach rejection on AAPL (60 * 1_000 = 60_000 > 50_000).
    let v4 = fw
        .check_order(
            OrderIntent {
                client_order_id: "ord-003".to_string(),
                symbol: "AAPL".to_string(),
                side: Side::Buy,
                qty: 60,
                price: 1_000,
            },
            30,
        )
        .expect("check notional breach");
    println!("4. notional breach: {v4:?}");

    // 5. Fill AAPL, then realize a sharp loss that trips the drawdown kill-switch.
    fw.record_fill(
        Fill {
            fill_id: "fill-001".to_string(),
            symbol: "AAPL".to_string(),
            side: Side::Buy,
            qty: 40,
            price: 1_000,
        },
        40,
    )
    .expect("fill buy");
    fw.record_fill(
        Fill {
            fill_id: "fill-002".to_string(),
            symbol: "AAPL".to_string(),
            side: Side::Sell,
            qty: 40,
            price: 850, // -$60.00 (-6.00% equity drawdown >= 5.00% limit)
        },
        50,
    )
    .expect("fill sell loss");

    let v5 = fw
        .check_order(
            OrderIntent {
                client_order_id: "ord-004".to_string(),
                symbol: "AAPL".to_string(),
                side: Side::Buy,
                qty: 1,
                price: 1_000,
            },
            60,
        )
        .expect("check after kill-switch");
    println!("5. kill-switch tripped: {v5:?}");

    let rec = fw.reconcile().expect("reconcile");
    println!(
        "reconcile: balanced={}, cash={}, realized_pnl={}, unrealized_pnl={}, equity={}",
        rec.balanced, rec.cash, rec.realized_pnl, rec.unrealized_pnl, rec.equity
    );
    println!("audit events recorded: {}", fw.audit_log().len());
}
