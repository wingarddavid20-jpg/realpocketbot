//! Admin market-maker quoting math, inventory flattening, and risk checks.
//!
//! These helpers are pure so unit tests can cover tick/lot rounding, post-only
//! clamping, inventory caps, drawdown stops, and admin gating without talking
//! to Telegram or the matching engine.

use crate::config::Network;

/// Consecutive exchange/indexer failures that trip the circuit breaker.
pub const ERROR_CIRCUIT_LIMIT: u32 = 5;

/// Default session budget. Mainnet markets currently enforce a $10 minimum.
pub const DEFAULT_BUDGET_USD: f64 = 20.0;
/// Default order notional. Mainnet markets currently enforce a $10 minimum.
pub const DEFAULT_ORDER_SIZE_USD: f64 = 10.0;
pub const DEFAULT_SPREAD_BPS: f64 = 2.0;
pub const DEFAULT_MAX_INVENTORY_USD: f64 = 20.0;
pub const DEFAULT_MAX_LOSS_USD: f64 = 3.0;
pub const DEFAULT_REFRESH_SECS: u64 = 5;
pub const DEFAULT_MARKET: &str = "btc";
/// Mainnet-style floor used when scaling order size from budget.
pub const MIN_SCALED_ORDER_USD: f64 = 10.0;
pub const ORDER_SIZE_BUDGET_FRACTION: f64 = 0.50;
pub const MAX_LOSS_BUDGET_FRACTION: f64 = 0.15;

/// True when `ADMIN_USER_ID` is configured, which is required to expose MM.
pub fn mm_feature_enabled(admin_user_id: Option<u64>) -> bool {
    admin_user_id.is_some()
}

/// True only for the configured admin. Unset `ADMIN_USER_ID` disables MM.
pub fn is_mm_admin(admin_user_id: Option<u64>, user_id: u64) -> bool {
    matches!(admin_user_id, Some(admin_id) if admin_id == user_id)
}

/// Live quoting parameters chosen in the admin Telegram panel.
#[derive(Debug, Clone)]
pub struct MmParams {
    pub market_id: String,
    pub market_symbol: String,
    pub short_name: String,
    /// Top-level USD budget the admin wants the bot to use for this session.
    pub budget_usd: f64,
    pub order_size_usd: f64,
    pub spread_bps: f64,
    pub max_inventory_usd: f64,
    pub max_loss_usd: f64,
    pub refresh_secs: u64,
}

impl Default for MmParams {
    fn default() -> Self {
        Self {
            market_id: String::new(),
            market_symbol: "BTC-USDT".into(),
            short_name: DEFAULT_MARKET.into(),
            budget_usd: DEFAULT_BUDGET_USD,
            order_size_usd: DEFAULT_ORDER_SIZE_USD,
            spread_bps: DEFAULT_SPREAD_BPS,
            max_inventory_usd: DEFAULT_MAX_INVENTORY_USD,
            max_loss_usd: DEFAULT_MAX_LOSS_USD,
            refresh_secs: DEFAULT_REFRESH_SECS,
        }
    }
}

/// Market microstructure used to quantize quotes.
#[derive(Debug, Clone, Copy)]
pub struct MmMarketRules {
    pub tick_size: f64,
    pub lot_size: f64,
    pub price_decimals: usize,
    pub size_decimals: usize,
    pub min_order_size: f64,
    pub min_order_value: f64,
}

impl MmMarketRules {
    pub fn tick(self) -> f64 {
        if self.tick_size > 0.0 {
            self.tick_size
        } else {
            10_f64.powi(-(self.price_decimals as i32)).max(1e-12)
        }
    }

    pub fn lot(self) -> f64 {
        if self.lot_size > 0.0 {
            self.lot_size
        } else {
            10_f64.powi(-(self.size_decimals as i32)).max(1e-12)
        }
    }

    pub fn min_qty(self) -> f64 {
        self.min_order_size.max(self.lot())
    }
}

/// Top of book used for passive clamping.
#[derive(Debug, Clone, Copy)]
pub struct TopOfBook {
    pub best_bid: f64,
    pub best_ask: f64,
}

impl TopOfBook {
    pub fn mid(self) -> f64 {
        (self.best_bid + self.best_ask) / 2.0
    }

    pub fn is_valid(self) -> bool {
        self.best_bid > 0.0 && self.best_ask > self.best_bid
    }
}

/// One resting quote the engine should keep on the book.
#[derive(Debug, Clone)]
pub struct QuoteOrder {
    pub price: f64,
    pub price_str: String,
    pub qty: f64,
    pub qty_str: String,
    pub reduce_only: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuoteMode {
    TwoSided,
    FlattenLong,
    FlattenShort,
}

/// Target quotes for the current inventory state.
#[derive(Debug, Clone)]
pub struct QuotePlan {
    pub mode: QuoteMode,
    pub bid: Option<QuoteOrder>,
    pub ask: Option<QuoteOrder>,
    pub warning: Option<String>,
}

/// Floor `price` to a whole number of ticks, then format to `decimals`.
pub fn floor_price_to_tick(price: f64, tick: f64, decimals: usize) -> (String, f64) {
    let tick = if tick > 0.0 {
        tick
    } else {
        10_f64.powi(-(decimals as i32))
    };
    let steps = ((price / tick) + 1e-8).floor();
    let quantized = (steps * tick).max(0.0);
    format_price(quantized, decimals)
}

/// Ceil `price` to a whole number of ticks, then format to `decimals`.
pub fn ceil_price_to_tick(price: f64, tick: f64, decimals: usize) -> (String, f64) {
    let tick = if tick > 0.0 {
        tick
    } else {
        10_f64.powi(-(decimals as i32))
    };
    let steps = ((price / tick) - 1e-8).ceil();
    let quantized = (steps * tick).max(tick);
    format_price(quantized, decimals)
}

fn format_price(price: f64, decimals: usize) -> (String, f64) {
    let factor = 10_f64.powi(decimals as i32);
    let rounded = (price * factor).round() / factor;
    (format!("{:.prec$}", rounded, prec = decimals), rounded)
}

/// Floor quantity to lots and size decimals.
pub fn floor_qty_to_lot(qty: f64, lot: f64, decimals: usize) -> (String, f64) {
    if !(qty > 0.0) {
        return (format!("{:.prec$}", 0.0, prec = decimals), 0.0);
    }
    let lot = if lot > 0.0 {
        lot
    } else {
        10_f64.powi(-(decimals as i32))
    };
    let steps = ((qty / lot) + 1e-8).floor();
    let quantized = (steps * lot).max(0.0);
    let factor = 10_f64.powi(decimals as i32);
    let floored = (quantized * factor).floor() / factor;
    (format!("{:.prec$}", floored, prec = decimals), floored)
}

/// Keep a bid strictly below the best ask so a post-only buy cannot take.
pub fn clamp_post_only_bid(bid: f64, book: TopOfBook, tick: f64, decimals: usize) -> Option<f64> {
    if !(bid > 0.0) || !book.is_valid() {
        return None;
    }
    let max_bid = book.best_ask - tick;
    if !(max_bid > 0.0) {
        return None;
    }
    let (_, clamped) = floor_price_to_tick(bid.min(max_bid), tick, decimals);
    if clamped > 0.0 && clamped < book.best_ask {
        Some(clamped)
    } else {
        None
    }
}

/// Keep an ask strictly above the best bid so a post-only sell cannot take.
pub fn clamp_post_only_ask(ask: f64, book: TopOfBook, tick: f64, decimals: usize) -> Option<f64> {
    if !(ask > 0.0) || !book.is_valid() {
        return None;
    }
    let min_ask = book.best_bid + tick;
    let (_, clamped) = ceil_price_to_tick(ask.max(min_ask), tick, decimals);
    if clamped > book.best_bid {
        Some(clamped)
    } else {
        None
    }
}

/// Passive bid/ask `spread_bps` away from mid, then clamped to the live book.
pub fn two_sided_quotes(
    book: TopOfBook,
    spread_bps: f64,
    rules: MmMarketRules,
) -> (Option<f64>, Option<f64>) {
    if !book.is_valid() {
        return (None, None);
    }
    let mid = book.mid();
    let offset = (spread_bps.max(0.0) / 10_000.0) * mid;
    let raw_bid = mid - offset;
    let raw_ask = mid + offset;
    let tick = rules.tick();
    (
        clamp_post_only_bid(raw_bid, book, tick, rules.price_decimals),
        clamp_post_only_ask(raw_ask, book, tick, rules.price_decimals),
    )
}

/// Tight flatten ask: join the best ask when that stays passive, else one tick above bid.
pub fn flatten_ask_price(book: TopOfBook, rules: MmMarketRules) -> Option<f64> {
    clamp_post_only_ask(book.best_ask, book, rules.tick(), rules.price_decimals)
}

/// Tight flatten bid: join the best bid when that stays passive, else one tick below ask.
pub fn flatten_bid_price(book: TopOfBook, rules: MmMarketRules) -> Option<f64> {
    clamp_post_only_bid(book.best_bid, book, rules.tick(), rules.price_decimals)
}

/// Size a USD notional into a lot-aligned quantity at `price`.
pub fn qty_for_notional(notional_usd: f64, price: f64, rules: MmMarketRules) -> (String, f64) {
    if !(notional_usd > 0.0) || !(price > 0.0) {
        return floor_qty_to_lot(0.0, rules.lot(), rules.size_decimals);
    }
    floor_qty_to_lot(notional_usd / price, rules.lot(), rules.size_decimals)
}

/// Raise a floored quantity until it meets min size and min notional, without
/// exceeding `max_qty` when that cap is set.
pub fn ensure_min_qty(
    qty: f64,
    price: f64,
    rules: MmMarketRules,
    max_qty: Option<f64>,
) -> (String, f64) {
    let lot = rules.lot();
    let mut sized = qty;
    if sized + 1e-12 < rules.min_qty() {
        sized = rules.min_qty();
    }
    if rules.min_order_value > 0.0 && price > 0.0 {
        while sized * price + 1e-9 < rules.min_order_value {
            sized += lot;
            if let Some(cap) = max_qty {
                if sized > cap + 1e-12 {
                    return floor_qty_to_lot(0.0, lot, rules.size_decimals);
                }
            }
            if sized > 1_000_000.0 {
                break;
            }
        }
    }
    if let Some(cap) = max_qty {
        if sized > cap + 1e-12 {
            sized = cap;
        }
    }
    let (s, q) = floor_qty_to_lot(sized, lot, rules.size_decimals);
    if q + 1e-12 < rules.min_qty() {
        return floor_qty_to_lot(0.0, lot, rules.size_decimals);
    }
    if rules.min_order_value > 0.0 && q * price + 1e-9 < rules.min_order_value {
        return floor_qty_to_lot(0.0, lot, rules.size_decimals);
    }
    (s, q)
}

/// Warning when the configured USD size cannot meet the market minimum.
pub fn min_notional_warning(order_size_usd: f64, rules: MmMarketRules) -> Option<String> {
    if rules.min_order_value > 0.0 && order_size_usd + 1e-9 < rules.min_order_value {
        Some(format!(
            "Order size ${:.2} is below this market's minimum notional of ${:.2}.",
            order_size_usd, rules.min_order_value
        ))
    } else {
        None
    }
}

fn quote_from_price_qty(
    price: f64,
    qty: f64,
    rules: MmMarketRules,
    reduce_only: bool,
) -> Option<QuoteOrder> {
    if !(price > 0.0) || !(qty > 0.0) {
        return None;
    }
    let (price_str, price) = format_price(price, rules.price_decimals);
    let (qty_str, qty) = floor_qty_to_lot(qty, rules.lot(), rules.size_decimals);
    if !(qty > 0.0) {
        return None;
    }
    Some(QuoteOrder {
        price,
        price_str,
        qty,
        qty_str,
        reduce_only,
    })
}

/// Build the 1-level quote plan for the current signed inventory.
///
/// `signed_qty` is positive for long, negative for short. Flattening starts as
/// soon as inventory is at least one lot, so margin recycles quickly.
pub fn build_quote_plan(
    book: TopOfBook,
    signed_qty: f64,
    mark_price: f64,
    params: &MmParams,
    rules: MmMarketRules,
) -> QuotePlan {
    let mut warning = min_notional_warning(params.order_size_usd, rules);
    if !book.is_valid() {
        return QuotePlan {
            mode: QuoteMode::TwoSided,
            bid: None,
            ask: None,
            warning: Some("Top of book is unavailable; quotes paused.".into()),
        };
    }

    let mark = if mark_price > 0.0 {
        mark_price
    } else {
        book.mid()
    };
    let inventory_usd = signed_qty.abs() * mark;
    let flatten_threshold = rules.lot();
    let long = signed_qty > flatten_threshold;
    let short = signed_qty < -flatten_threshold;

    if long {
        let ask_px = flatten_ask_price(book, rules);
        let cap_qty = if mark > 0.0 {
            params.max_inventory_usd / mark
        } else {
            signed_qty.abs()
        };
        let flatten_qty = signed_qty.abs().min(cap_qty.max(signed_qty.abs()));
        let ask = ask_px.and_then(|px| {
            let (_, qty) = ensure_min_qty(flatten_qty, px, rules, Some(signed_qty.abs()));
            // Reduce-only flatten may be smaller than min notional if leftover dust;
            // still quote the position size when it is at least one lot.
            let qty = if qty > 0.0 { qty } else { flatten_qty };
            quote_from_price_qty(px, qty.min(signed_qty.abs()), rules, true)
        });
        return QuotePlan {
            mode: QuoteMode::FlattenLong,
            bid: None,
            ask,
            warning,
        };
    }

    if short {
        let bid_px = flatten_bid_price(book, rules);
        let flatten_qty = signed_qty.abs();
        let bid = bid_px.and_then(|px| {
            let (_, qty) = ensure_min_qty(flatten_qty, px, rules, Some(signed_qty.abs()));
            let qty = if qty > 0.0 { qty } else { flatten_qty };
            quote_from_price_qty(px, qty.min(signed_qty.abs()), rules, true)
        });
        return QuotePlan {
            mode: QuoteMode::FlattenShort,
            bid,
            ask: None,
            warning,
        };
    }

    if inventory_usd + 1e-9 >= params.max_inventory_usd {
        warning = Some(format!(
            "Inventory ${:.2} is at the ${:.2} cap; adding quotes paused.",
            inventory_usd, params.max_inventory_usd
        ));
    }

    let (bid_px, ask_px) = two_sided_quotes(book, params.spread_bps, rules);
    let remaining_cap = (params.max_inventory_usd - inventory_usd).max(0.0);
    let quote_usd = params.order_size_usd.min(remaining_cap.max(0.0));

    let bid = bid_px.and_then(|px| {
        if quote_usd <= 0.0 {
            return None;
        }
        let (_, raw) = qty_for_notional(quote_usd, px, rules);
        let (_, qty) = ensure_min_qty(raw, px, rules, None);
        if qty * px > remaining_cap + 1e-6 && remaining_cap > 0.0 {
            let (_, capped) = qty_for_notional(remaining_cap, px, rules);
            quote_from_price_qty(px, capped, rules, false)
        } else {
            quote_from_price_qty(px, qty, rules, false)
        }
    });
    let ask = ask_px.and_then(|px| {
        if quote_usd <= 0.0 {
            return None;
        }
        let (_, raw) = qty_for_notional(quote_usd, px, rules);
        let (_, qty) = ensure_min_qty(raw, px, rules, None);
        if qty * px > remaining_cap + 1e-6 && remaining_cap > 0.0 {
            let (_, capped) = qty_for_notional(remaining_cap, px, rules);
            quote_from_price_qty(px, capped, rules, false)
        } else {
            quote_from_price_qty(px, qty, rules, false)
        }
    });

    QuotePlan {
        mode: QuoteMode::TwoSided,
        bid,
        ask,
        warning,
    }
}

/// Replace a resting quote only when price moved by at least one tick or size changed.
pub fn should_replace_quote(
    resting_price: f64,
    resting_qty: f64,
    target_price: f64,
    target_qty: f64,
    tick: f64,
    lot: f64,
) -> bool {
    let tick = tick.max(1e-12);
    let lot = lot.max(1e-12);
    (resting_price - target_price).abs() + 1e-12 >= tick
        || (resting_qty - target_qty).abs() + 1e-12 >= lot
}

/// Stop when equity has fallen by `max_loss_usd` from the start snapshot.
pub fn drawdown_triggered(start_equity: f64, current_equity: f64, max_loss_usd: f64) -> bool {
    if !(max_loss_usd > 0.0) || !(start_equity > 0.0) {
        return false;
    }
    start_equity - current_equity + 1e-9 >= max_loss_usd
}

/// Trip the consecutive-error circuit breaker.
pub fn circuit_breaker_tripped(consecutive_errors: u32) -> bool {
    consecutive_errors >= ERROR_CIRCUIT_LIMIT
}

/// Signed base quantity: long positive, short negative.
pub fn signed_position_qty(direction: &str, size: f64) -> f64 {
    if size <= 0.0 {
        0.0
    } else if direction.eq_ignore_ascii_case("short") || direction.eq_ignore_ascii_case("sell") {
        -size
    } else {
        size
    }
}

/// Human label for the network the MM session is bound to.
pub fn network_lock_label(network: Network) -> String {
    format!("{} · MM locked to this network", network.badge())
}

fn round_usd(value: f64) -> f64 {
    (value * 100.0).round() / 100.0
}

/// Order size scaled from budget: 50% of budget, floored at $10 when budget is at least $10.
pub fn scaled_order_size_usd(budget_usd: f64) -> f64 {
    let half = round_usd(budget_usd.max(0.0) * ORDER_SIZE_BUDGET_FRACTION);
    if budget_usd + 1e-9 >= MIN_SCALED_ORDER_USD {
        half.max(MIN_SCALED_ORDER_USD)
    } else {
        half.max(0.01).min(budget_usd.max(0.01))
    }
}

/// Max inventory scaled from budget: 100% of budget.
pub fn scaled_max_inventory_usd(budget_usd: f64) -> f64 {
    round_usd(budget_usd.max(0.0))
}

/// Max loss scaled from budget: 15% of budget.
pub fn scaled_max_loss_usd(budget_usd: f64) -> f64 {
    round_usd(budget_usd.max(0.0) * MAX_LOSS_BUDGET_FRACTION).max(0.01)
}

/// Apply a new budget and overwrite size, inventory, and max loss from the scale rules.
/// Spread, refresh, and market are left unchanged. Later individual edits can override
/// the scaled fields without changing the stored budget.
pub fn apply_budget(params: &mut MmParams, budget_usd: f64) {
    let budget = round_usd(budget_usd.max(0.01));
    params.budget_usd = budget;
    params.order_size_usd = scaled_order_size_usd(budget);
    params.max_inventory_usd = scaled_max_inventory_usd(budget);
    params.max_loss_usd = scaled_max_loss_usd(budget);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn btc_rules() -> MmMarketRules {
        MmMarketRules {
            tick_size: 0.1,
            lot_size: 0.0001,
            price_decimals: 1,
            size_decimals: 4,
            min_order_size: 0.0001,
            min_order_value: 10.0,
        }
    }

    fn book() -> TopOfBook {
        TopOfBook {
            best_bid: 100_000.0,
            best_ask: 100_000.2,
        }
    }

    fn params() -> MmParams {
        MmParams {
            market_id: "0xbtc".into(),
            market_symbol: "BTC-USDT".into(),
            short_name: "btc".into(),
            budget_usd: 20.0,
            order_size_usd: 10.0,
            spread_bps: 2.0,
            max_inventory_usd: 20.0,
            max_loss_usd: 3.0,
            refresh_secs: 5,
        }
    }

    #[test]
    fn tick_and_lot_rounding_never_crosses_or_rounds_qty_up() {
        let (bid_s, bid) = floor_price_to_tick(100_000.19, 0.1, 1);
        assert_eq!(bid_s, "100000.1");
        assert!((bid - 100_000.1).abs() < 1e-9);

        let (ask_s, ask) = ceil_price_to_tick(100_000.11, 0.1, 1);
        assert_eq!(ask_s, "100000.2");
        assert!((ask - 100_000.2).abs() < 1e-9);

        let (qty_s, qty) = floor_qty_to_lot(0.00019, 0.0001, 4);
        assert_eq!(qty_s, "0.0001");
        assert!(qty <= 0.00019);
    }

    #[test]
    fn post_only_clamp_keeps_quotes_strictly_passive() {
        let book = book();
        let bid = clamp_post_only_bid(100_000.2, book, 0.1, 1).unwrap();
        assert!(
            bid < book.best_ask,
            "bid {bid} crossed ask {}",
            book.best_ask
        );
        let ask = clamp_post_only_ask(100_000.0, book, 0.1, 1).unwrap();
        assert!(
            ask > book.best_bid,
            "ask {ask} crossed bid {}",
            book.best_bid
        );

        // A bid through the ask is pulled back to one tick below the ask.
        assert!((bid - 100_000.1).abs() < 1e-9);
        // An ask through the bid is lifted to one tick above the bid.
        assert!((ask - 100_000.1).abs() < 1e-9);
    }

    #[test]
    fn spread_bps_quotes_sit_around_mid_and_stay_passive() {
        let book = book();
        let (bid, ask) = two_sided_quotes(book, 2.0, btc_rules());
        let bid = bid.unwrap();
        let ask = ask.unwrap();
        let mid = book.mid();
        assert!(bid < mid);
        assert!(ask > mid);
        assert!(bid < book.best_ask);
        assert!(ask > book.best_bid);
        // 2 bps from mid is $20 on a $100,000 mid, then tick-quantized.
        assert!((mid - bid - 20.0).abs() < 0.15, "bid {bid} mid {mid}");
        assert!((ask - mid - 20.0).abs() < 0.15, "ask {ask} mid {mid}");
    }

    #[test]
    fn flat_inventory_quotes_both_sides() {
        let plan = build_quote_plan(book(), 0.0, 100_000.1, &params(), btc_rules());
        assert_eq!(plan.mode, QuoteMode::TwoSided);
        assert!(plan.bid.is_some());
        assert!(plan.ask.is_some());
        assert!(!plan.bid.as_ref().unwrap().reduce_only);
        assert!(!plan.ask.as_ref().unwrap().reduce_only);
    }

    #[test]
    fn long_inventory_cancels_bid_and_quotes_reduce_only_ask() {
        let plan = build_quote_plan(book(), 0.0002, 100_000.1, &params(), btc_rules());
        assert_eq!(plan.mode, QuoteMode::FlattenLong);
        assert!(plan.bid.is_none());
        let ask = plan.ask.expect("flatten ask");
        assert!(ask.reduce_only);
        assert!(ask.qty <= 0.0002 + 1e-12);
        assert!(ask.price > book().best_bid);
    }

    #[test]
    fn short_inventory_cancels_ask_and_quotes_reduce_only_bid() {
        let plan = build_quote_plan(book(), -0.0002, 100_000.1, &params(), btc_rules());
        assert_eq!(plan.mode, QuoteMode::FlattenShort);
        assert!(plan.ask.is_none());
        let bid = plan.bid.expect("flatten bid");
        assert!(bid.reduce_only);
        assert!(bid.qty <= 0.0002 + 1e-12);
        assert!(bid.price < book().best_ask);
    }

    #[test]
    fn max_inventory_cap_blocks_quotes_that_would_grow_the_position() {
        let mut p = params();
        p.max_inventory_usd = 10.0;
        p.order_size_usd = 10.0;
        // Already at the cap while still treated as dust-flat? Use a tiny lot
        // position below flatten threshold but at the USD cap via mark.
        // 0.0001 BTC * 100000 = $10, which equals the cap, and 0.0001 is one lot
        // so flatten triggers first. Use a higher mark with zero qty and cap
        // below order size instead.
        p.max_inventory_usd = 5.0;
        let plan = build_quote_plan(book(), 0.0, 100_000.1, &p, btc_rules());
        assert_eq!(plan.mode, QuoteMode::TwoSided);
        // Remaining cap $5 cannot fund a $10 min-notional quote.
        assert!(plan.bid.is_none());
        assert!(plan.ask.is_none());
    }

    #[test]
    fn min_notional_warning_fires_below_market_minimum() {
        let warn = min_notional_warning(5.0, btc_rules()).unwrap();
        assert!(warn.contains("below"));
        assert!(min_notional_warning(10.0, btc_rules()).is_none());
    }

    #[test]
    fn drawdown_stop_triggers_at_max_loss() {
        assert!(!drawdown_triggered(20.0, 17.01, 3.0));
        assert!(drawdown_triggered(20.0, 17.0, 3.0));
        assert!(drawdown_triggered(20.0, 16.5, 3.0));
        assert!(!drawdown_triggered(20.0, 20.0, 3.0));
    }

    #[test]
    fn consecutive_error_circuit_trips_at_five() {
        assert!(!circuit_breaker_tripped(4));
        assert!(circuit_breaker_tripped(5));
        assert!(circuit_breaker_tripped(6));
    }

    #[test]
    fn admin_gating_hides_mm_unless_admin_user_id_matches() {
        assert!(!mm_feature_enabled(None));
        assert!(mm_feature_enabled(Some(42)));
        assert!(!is_mm_admin(None, 42));
        assert!(!is_mm_admin(Some(42), 7));
        assert!(is_mm_admin(Some(42), 42));
    }

    #[test]
    fn low_churn_replace_only_after_a_tick_or_lot_change() {
        assert!(!should_replace_quote(
            100.0, 0.001, 100.0, 0.001, 0.1, 0.0001
        ));
        assert!(should_replace_quote(
            100.0, 0.001, 100.1, 0.001, 0.1, 0.0001
        ));
        assert!(should_replace_quote(
            100.0, 0.001, 100.0, 0.0012, 0.1, 0.0001
        ));
    }

    #[test]
    fn budget_20_scales_to_half_size_full_inventory_and_15pct_loss() {
        let mut p = MmParams::default();
        apply_budget(&mut p, 20.0);
        assert!((p.budget_usd - 20.0).abs() < 1e-9);
        assert!((p.order_size_usd - 10.0).abs() < 1e-9);
        assert!((p.max_inventory_usd - 20.0).abs() < 1e-9);
        assert!((p.max_loss_usd - 3.0).abs() < 1e-9);
    }

    #[test]
    fn budget_50_and_200_scale_with_the_same_formula() {
        let mut p = MmParams::default();
        apply_budget(&mut p, 50.0);
        assert!((p.order_size_usd - 25.0).abs() < 1e-9);
        assert!((p.max_inventory_usd - 50.0).abs() < 1e-9);
        assert!((p.max_loss_usd - 7.5).abs() < 1e-9);

        apply_budget(&mut p, 200.0);
        assert!((p.budget_usd - 200.0).abs() < 1e-9);
        assert!((p.order_size_usd - 100.0).abs() < 1e-9);
        assert!((p.max_inventory_usd - 200.0).abs() < 1e-9);
        assert!((p.max_loss_usd - 30.0).abs() < 1e-9);
    }

    #[test]
    fn budget_at_least_ten_clamps_order_size_to_ten() {
        assert!((scaled_order_size_usd(10.0) - 10.0).abs() < 1e-9);
        assert!((scaled_order_size_usd(15.0) - 10.0).abs() < 1e-9);
    }

    #[test]
    fn individual_overrides_keep_budget_until_budget_is_set_again() {
        let mut p = MmParams::default();
        apply_budget(&mut p, 20.0);
        p.order_size_usd = 15.0;
        p.max_inventory_usd = 18.0;
        p.max_loss_usd = 20.0; // 100% of budget
        assert!((p.budget_usd - 20.0).abs() < 1e-9);
        assert!((p.order_size_usd - 15.0).abs() < 1e-9);
        assert!((p.max_loss_usd - 20.0).abs() < 1e-9);

        apply_budget(&mut p, 200.0);
        assert!((p.order_size_usd - 100.0).abs() < 1e-9);
        assert!((p.max_inventory_usd - 200.0).abs() < 1e-9);
        assert!((p.max_loss_usd - 30.0).abs() < 1e-9);
    }
}
