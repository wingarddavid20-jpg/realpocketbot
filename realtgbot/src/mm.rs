//! Admin market-maker quoting math, inventory flattening, and risk checks.
//!
//! These helpers are pure so unit tests can cover tick/lot rounding, post-only
//! clamping, Auto ("Best") edges, inventory skew, Binance-window guards,
//! stop-loss triggers, cost/M, and admin gating without talking to Telegram
//! or the matching engine.

use std::collections::{HashSet, VecDeque};

use crate::config::Network;

/// Consecutive exchange/indexer failures that trip the circuit breaker.
pub const ERROR_CIRCUIT_LIMIT: u32 = 5;

/// Default session budget. Mainnet markets currently enforce a $10 minimum.
pub const DEFAULT_BUDGET_USD: f64 = 20.0;
/// Default order notional. Mainnet markets currently enforce a $10 minimum.
pub const DEFAULT_ORDER_SIZE_USD: f64 = 10.0;
pub const DEFAULT_MAX_INVENTORY_USD: f64 = 20.0;
pub const DEFAULT_MAX_LOSS_USD: f64 = 3.0;
pub const DEFAULT_DAILY_LOSS_USD: f64 = 3.0;
pub const DEFAULT_MARKET: &str = "btc";
/// Mainnet-style floor used when scaling order size from budget.
pub const MIN_SCALED_ORDER_USD: f64 = 10.0;
pub const ORDER_SIZE_BUDGET_FRACTION: f64 = 0.50;
pub const MAX_LOSS_BUDGET_FRACTION: f64 = 0.15;

pub const DEFAULT_ENTRY_EDGE_BPS: f64 = 0.5;
pub const DEFAULT_EXIT_EDGE_BPS: f64 = -1.0;
pub const DEFAULT_MAX_ENTRY_EDGE_BPS: f64 = 15.0;
pub const DEFAULT_EXTRA_EDGE_PER_BP_10S_VOL: f64 = 0.0;
pub const DEFAULT_INVENTORY_SKEW_BPS: f64 = 3.0;
pub const DEFAULT_STALE_QUOTE_CANCEL_BPS: f64 = 0.5;
pub const DEFAULT_CANCEL_ON_BINANCE_MOVE_BPS: f64 = 1.0;
pub const DEFAULT_FAST_MOVE_BPS: f64 = 4.0;
pub const DEFAULT_FAST_MOVE_WINDOW_S: f64 = 1.5;
pub const DEFAULT_VOL_PAUSE_BPS: f64 = 100.0;
pub const DEFAULT_VOL_PAUSE_WINDOW_S: f64 = 900.0;
pub const DEFAULT_TREND_GUARD_BPS: f64 = 20.0;
pub const DEFAULT_TREND_GUARD_WINDOW_S: f64 = 900.0;
pub const DEFAULT_TREND_FILTER_BPS: f64 = 2.0;
pub const DEFAULT_TREND_FILTER_WINDOW_S: f64 = 20.0;
pub const DEFAULT_RECENTER_MIN_MOVE_BPS: f64 = 0.3;
pub const DEFAULT_REFRESH_INTERVAL_S: f64 = 2.0;
pub const DEFAULT_QUEUE_REJUMP_COOLDOWN_S: f64 = 5.0;
pub const DEFAULT_STOP_LOSS_BPS: f64 = 15.0;
pub const DEFAULT_TURNOVER_CAP_USD: f64 = 50_000.0;
pub const DEFAULT_COST_ALERT_PER_M: f64 = 0.0;
pub const DEFAULT_SAFETY_REVERT_PER_M: f64 = 0.0;
pub const DEFAULT_SAFETY_REVERT_EDGE_BPS: f64 = 1.5;
pub const DEFAULT_SAFETY_REVERT_VOL_PAUSE_BPS: f64 = 80.0;
pub const PRICE_HISTORY_SECS: f64 = 900.0;
pub const FAST_MOVE_COOLDOWN_S: f64 = 3.0;
pub const SAFETY_REVERT_WARMUP_S: f64 = 60.0;
pub const VOL_10S_WINDOW_S: f64 = 10.0;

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
    pub max_inventory_usd: f64,
    pub max_loss_usd: f64,
    pub daily_loss_usd: f64,
    pub entry_edge_bps: f64,
    pub exit_edge_bps: f64,
    pub max_entry_edge_bps: f64,
    pub extra_edge_per_bp_10s_vol: f64,
    pub inventory_skew_bps: f64,
    pub stale_quote_cancel_bps: f64,
    pub cancel_on_binance_move_bps: f64,
    pub fast_move_bps: f64,
    pub fast_move_window_s: f64,
    pub vol_pause_bps: f64,
    pub vol_pause_window_s: f64,
    pub trend_guard_bps: f64,
    pub trend_guard_window_s: f64,
    pub trend_filter_bps: f64,
    pub trend_filter_window_s: f64,
    pub recenter_min_move_bps: f64,
    pub refresh_interval_s: f64,
    pub queue_rejump_cooldown_s: f64,
    pub stop_loss_bps: f64,
    pub turnover_cap_usd: f64,
    pub cost_alert_per_m: f64,
    pub safety_revert_per_m: f64,
    pub safety_revert_edge_bps: f64,
    pub safety_revert_vol_pause_bps: f64,
}

impl Default for MmParams {
    fn default() -> Self {
        Self::auto_defaults()
    }
}

impl MmParams {
    /// Auto ("Best") defaults. Market identity is left empty for the caller.
    pub fn auto_defaults() -> Self {
        Self {
            market_id: String::new(),
            market_symbol: "BTC-USDT".into(),
            short_name: DEFAULT_MARKET.into(),
            budget_usd: DEFAULT_BUDGET_USD,
            order_size_usd: DEFAULT_ORDER_SIZE_USD,
            max_inventory_usd: DEFAULT_MAX_INVENTORY_USD,
            max_loss_usd: DEFAULT_MAX_LOSS_USD,
            daily_loss_usd: DEFAULT_DAILY_LOSS_USD,
            entry_edge_bps: DEFAULT_ENTRY_EDGE_BPS,
            exit_edge_bps: DEFAULT_EXIT_EDGE_BPS,
            max_entry_edge_bps: DEFAULT_MAX_ENTRY_EDGE_BPS,
            extra_edge_per_bp_10s_vol: DEFAULT_EXTRA_EDGE_PER_BP_10S_VOL,
            inventory_skew_bps: DEFAULT_INVENTORY_SKEW_BPS,
            stale_quote_cancel_bps: DEFAULT_STALE_QUOTE_CANCEL_BPS,
            cancel_on_binance_move_bps: DEFAULT_CANCEL_ON_BINANCE_MOVE_BPS,
            fast_move_bps: DEFAULT_FAST_MOVE_BPS,
            fast_move_window_s: DEFAULT_FAST_MOVE_WINDOW_S,
            vol_pause_bps: DEFAULT_VOL_PAUSE_BPS,
            vol_pause_window_s: DEFAULT_VOL_PAUSE_WINDOW_S,
            trend_guard_bps: DEFAULT_TREND_GUARD_BPS,
            trend_guard_window_s: DEFAULT_TREND_GUARD_WINDOW_S,
            trend_filter_bps: DEFAULT_TREND_FILTER_BPS,
            trend_filter_window_s: DEFAULT_TREND_FILTER_WINDOW_S,
            recenter_min_move_bps: DEFAULT_RECENTER_MIN_MOVE_BPS,
            refresh_interval_s: DEFAULT_REFRESH_INTERVAL_S,
            queue_rejump_cooldown_s: DEFAULT_QUEUE_REJUMP_COOLDOWN_S,
            stop_loss_bps: DEFAULT_STOP_LOSS_BPS,
            turnover_cap_usd: DEFAULT_TURNOVER_CAP_USD,
            cost_alert_per_m: DEFAULT_COST_ALERT_PER_M,
            safety_revert_per_m: DEFAULT_SAFETY_REVERT_PER_M,
            safety_revert_edge_bps: DEFAULT_SAFETY_REVERT_EDGE_BPS,
            safety_revert_vol_pause_bps: DEFAULT_SAFETY_REVERT_VOL_PAUSE_BPS,
        }
    }

    /// Restore Auto defaults while keeping the selected market and budget.
    pub fn reset_to_auto_defaults(&mut self) {
        let market_id = self.market_id.clone();
        let market_symbol = self.market_symbol.clone();
        let short_name = self.short_name.clone();
        let budget = self.budget_usd;
        *self = Self::auto_defaults();
        self.market_id = market_id;
        self.market_symbol = market_symbol;
        self.short_name = short_name;
        apply_budget(self, budget);
    }

    pub fn refresh_duration_ms(&self) -> u64 {
        (self.refresh_interval_s.max(0.5) * 1000.0).round() as u64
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
    Paused,
}

/// Target quotes for the current inventory state.
#[derive(Debug, Clone)]
pub struct QuotePlan {
    pub mode: QuoteMode,
    pub bid: Option<QuoteOrder>,
    pub ask: Option<QuoteOrder>,
    pub warning: Option<String>,
}

/// One timestamped reference print kept for the rolling window.
#[derive(Debug, Clone, Copy)]
pub struct PriceSample {
    pub ts_ms: i64,
    pub price: f64,
}

/// In-memory rolling reference history, capped at [`PRICE_HISTORY_SECS`].
#[derive(Debug, Clone, Default)]
pub struct PriceWindow {
    samples: VecDeque<PriceSample>,
}

impl PriceWindow {
    pub fn new() -> Self {
        Self {
            samples: VecDeque::new(),
        }
    }

    pub fn clear(&mut self) {
        self.samples.clear();
    }

    pub fn len(&self) -> usize {
        self.samples.len()
    }

    pub fn is_empty(&self) -> bool {
        self.samples.is_empty()
    }

    pub fn latest(&self) -> Option<PriceSample> {
        self.samples.back().copied()
    }

    pub fn push(&mut self, ts_ms: i64, price: f64) {
        if !(price > 0.0) {
            return;
        }
        if let Some(last) = self.samples.back() {
            if ts_ms < last.ts_ms {
                return;
            }
        }
        self.samples.push_back(PriceSample { ts_ms, price });
        self.prune(ts_ms);
    }

    fn prune(&mut self, now_ms: i64) {
        let cutoff = now_ms - (PRICE_HISTORY_SECS * 1000.0) as i64;
        while self
            .samples
            .front()
            .map(|s| s.ts_ms < cutoff)
            .unwrap_or(false)
        {
            self.samples.pop_front();
        }
    }

    fn samples_since(&self, now_ms: i64, window_s: f64) -> impl Iterator<Item = &PriceSample> {
        let cutoff = now_ms - (window_s.max(0.0) * 1000.0) as i64;
        self.samples.iter().filter(move |s| s.ts_ms >= cutoff)
    }

    /// Absolute move from the oldest print in `window_s` to the latest, in bps.
    pub fn move_bps(&self, now_ms: i64, window_s: f64) -> Option<f64> {
        let latest = self.latest()?;
        let oldest = self.samples_since(now_ms, window_s).next()?;
        if oldest.price <= 0.0 {
            return None;
        }
        Some(((latest.price - oldest.price) / oldest.price) * 10_000.0)
    }

    /// High-low range over `window_s`, in bps of the latest price.
    pub fn range_bps(&self, now_ms: i64, window_s: f64) -> Option<f64> {
        let latest = self.latest()?;
        if latest.price <= 0.0 {
            return None;
        }
        let mut min = f64::MAX;
        let mut max = 0.0_f64;
        let mut n = 0usize;
        for s in self.samples_since(now_ms, window_s) {
            min = min.min(s.price);
            max = max.max(s.price);
            n += 1;
        }
        if n == 0 || min <= 0.0 {
            return None;
        }
        Some(((max - min) / latest.price) * 10_000.0)
    }

    /// Max absolute excursion from the latest price inside `window_s`, in bps.
    pub fn fast_move_bps(&self, now_ms: i64, window_s: f64) -> Option<f64> {
        let latest = self.latest()?;
        if latest.price <= 0.0 {
            return None;
        }
        let mut max_move: f64 = 0.0;
        let mut n = 0usize;
        for s in self.samples_since(now_ms, window_s) {
            if s.price > 0.0 {
                let moved = ((latest.price - s.price) / s.price).abs() * 10_000.0;
                max_move = max_move.max(moved);
                n += 1;
            }
        }
        if n == 0 {
            None
        } else {
            Some(max_move)
        }
    }
}

/// Shield / pause decision derived from the rolling reference window.
#[derive(Debug, Clone, Default)]
pub struct ShieldDecision {
    pub pause_all: bool,
    pub pause_entries: bool,
    pub pull_bid: bool,
    pub pull_ask: bool,
    pub fast_move: bool,
    pub cancel_on_move: bool,
    pub reason: Option<String>,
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

/// Bid/ask `edge_bps` away from `mid`. Negative edge quotes through mid.
pub fn prices_from_edges(mid: f64, bid_edge_bps: f64, ask_edge_bps: f64) -> (f64, f64) {
    let bid = mid * (1.0 - bid_edge_bps / 10_000.0);
    let ask = mid * (1.0 + ask_edge_bps / 10_000.0);
    (bid, ask)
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
    let (raw_bid, raw_ask) = prices_from_edges(mid, spread_bps.max(0.0), spread_bps.max(0.0));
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

/// Inventory ratio in `[0, 1]` against the configured max inventory.
pub fn inventory_ratio(inventory_usd: f64, max_inventory_usd: f64) -> f64 {
    if !(max_inventory_usd > 0.0) {
        return 0.0;
    }
    (inventory_usd.abs() / max_inventory_usd).clamp(0.0, 1.0)
}

/// Entry and exit edges after inventory skew. Positive inventory is long.
pub fn skewed_edges(
    signed_qty: f64,
    inventory_usd: f64,
    params: &MmParams,
    extra_entry_bps: f64,
) -> (f64, f64, f64, f64) {
    let entry = (params.entry_edge_bps + extra_entry_bps)
        .max(0.0)
        .min(params.max_entry_edge_bps.max(0.0));
    let exit = params.exit_edge_bps;
    let skew = params.inventory_skew_bps.max(0.0)
        * inventory_ratio(inventory_usd, params.max_inventory_usd);
    if signed_qty > 0.0 {
        // Long: widen the adding bid, tighten the reducing ask.
        (entry + skew, exit - skew, entry, exit)
    } else if signed_qty < 0.0 {
        // Short: widen the adding ask, tighten the reducing bid.
        (exit - skew, entry + skew, entry, exit)
    } else {
        (entry, entry, entry, exit)
    }
}

fn extra_entry_from_vol(params: &MmParams, vol_10s_bps: Option<f64>) -> f64 {
    match vol_10s_bps {
        Some(vol) if params.extra_edge_per_bp_10s_vol > 0.0 => {
            params.extra_edge_per_bp_10s_vol * vol.max(0.0)
        }
        _ => 0.0,
    }
}

/// Build the quote plan from a reference mid, inventory, and shield flags.
pub fn build_quote_plan(
    book: TopOfBook,
    signed_qty: f64,
    mark_price: f64,
    reference_mid: f64,
    params: &MmParams,
    rules: MmMarketRules,
    shield: &ShieldDecision,
    vol_10s_bps: Option<f64>,
) -> QuotePlan {
    let mut warning = min_notional_warning(params.order_size_usd, rules);
    if !book.is_valid() {
        return QuotePlan {
            mode: QuoteMode::Paused,
            bid: None,
            ask: None,
            warning: Some("Top of book is unavailable; quotes paused.".into()),
        };
    }
    if shield.pause_all {
        return QuotePlan {
            mode: QuoteMode::Paused,
            bid: None,
            ask: None,
            warning: shield
                .reason
                .clone()
                .or_else(|| Some("Quotes paused.".into())),
        };
    }

    let mark = if mark_price > 0.0 {
        mark_price
    } else {
        book.mid()
    };
    let mid = if reference_mid > 0.0 {
        reference_mid
    } else {
        book.mid()
    };
    let inventory_usd = signed_qty.abs() * mark;
    let flatten_threshold = rules.lot();
    let long = signed_qty + 1e-12 >= flatten_threshold;
    let short = signed_qty - 1e-12 <= -flatten_threshold;
    let extra = extra_entry_from_vol(params, vol_10s_bps);
    let (bid_edge, ask_edge, _, _) = skewed_edges(signed_qty, inventory_usd, params, extra);
    let (raw_bid, raw_ask) = prices_from_edges(mid, bid_edge, ask_edge);
    let tick = rules.tick();
    let mut bid_px = clamp_post_only_bid(raw_bid, book, tick, rules.price_decimals);
    let mut ask_px = clamp_post_only_ask(raw_ask, book, tick, rules.price_decimals);

    if long {
        // Aggressive reduce-only exit at the touch when the exit edge is inside.
        if let Some(touch) = flatten_ask_price(book, rules) {
            ask_px = Some(ask_px.map(|px| px.min(touch)).unwrap_or(touch));
            if let Some(px) = ask_px {
                ask_px = clamp_post_only_ask(px, book, tick, rules.price_decimals);
            }
        }
    } else if short {
        if let Some(touch) = flatten_bid_price(book, rules) {
            bid_px = Some(bid_px.map(|px| px.max(touch)).unwrap_or(touch));
            if let Some(px) = bid_px {
                bid_px = clamp_post_only_bid(px, book, tick, rules.price_decimals);
            }
        }
    }

    let at_cap = inventory_usd + 1e-9 >= params.max_inventory_usd;
    // Trend-filter pulls only apply to adding/entry quotes. Reduce-only exits stay up.
    let pause_adding_bid = if short {
        false
    } else {
        shield.pause_entries || shield.pull_bid || at_cap
    };
    let pause_adding_ask = if long {
        false
    } else {
        shield.pause_entries || shield.pull_ask || at_cap
    };

    if at_cap && !long && !short {
        warning = Some(format!(
            "Inventory ${:.2} is at the ${:.2} cap; adding quotes paused.",
            inventory_usd, params.max_inventory_usd
        ));
    }
    if let Some(reason) = &shield.reason {
        warning = Some(reason.clone());
    }

    if long {
        let flatten_qty = signed_qty.abs();
        let ask = ask_px.and_then(|px| {
            let (_, qty) = ensure_min_qty(flatten_qty, px, rules, Some(signed_qty.abs()));
            let qty = if qty > 0.0 { qty } else { flatten_qty };
            quote_from_price_qty(px, qty.min(signed_qty.abs()), rules, true)
        });
        let remaining_cap = (params.max_inventory_usd - inventory_usd).max(0.0);
        let quote_usd = params.order_size_usd.min(remaining_cap.max(0.0));
        let bid = if pause_adding_bid || quote_usd <= 0.0 {
            None
        } else {
            bid_px.and_then(|px| {
                let (_, raw) = qty_for_notional(quote_usd, px, rules);
                let (_, qty) = ensure_min_qty(raw, px, rules, None);
                quote_from_price_qty(px, qty, rules, false)
            })
        };
        let mode = if bid.is_some() {
            QuoteMode::TwoSided
        } else {
            QuoteMode::FlattenLong
        };
        return QuotePlan {
            mode,
            bid,
            ask,
            warning,
        };
    }

    if short {
        let flatten_qty = signed_qty.abs();
        let bid = bid_px.and_then(|px| {
            let (_, qty) = ensure_min_qty(flatten_qty, px, rules, Some(signed_qty.abs()));
            let qty = if qty > 0.0 { qty } else { flatten_qty };
            quote_from_price_qty(px, qty.min(signed_qty.abs()), rules, true)
        });
        let remaining_cap = (params.max_inventory_usd - inventory_usd).max(0.0);
        let quote_usd = params.order_size_usd.min(remaining_cap.max(0.0));
        let ask = if pause_adding_ask || quote_usd <= 0.0 {
            None
        } else {
            ask_px.and_then(|px| {
                let (_, raw) = qty_for_notional(quote_usd, px, rules);
                let (_, qty) = ensure_min_qty(raw, px, rules, None);
                quote_from_price_qty(px, qty, rules, false)
            })
        };
        let mode = if ask.is_some() {
            QuoteMode::TwoSided
        } else {
            QuoteMode::FlattenShort
        };
        return QuotePlan {
            mode,
            bid,
            ask,
            warning,
        };
    }

    if inventory_usd + 1e-9 >= params.max_inventory_usd {
        warning = Some(format!(
            "Inventory ${:.2} is at the ${:.2} cap; adding quotes paused.",
            inventory_usd, params.max_inventory_usd
        ));
    }

    let remaining_cap = (params.max_inventory_usd - inventory_usd).max(0.0);
    let quote_usd = params.order_size_usd.min(remaining_cap.max(0.0));

    let bid = if pause_adding_bid || quote_usd <= 0.0 {
        None
    } else {
        bid_px.and_then(|px| {
            let (_, raw) = qty_for_notional(quote_usd, px, rules);
            let (_, qty) = ensure_min_qty(raw, px, rules, None);
            if qty * px > remaining_cap + 1e-6 && remaining_cap > 0.0 {
                let (_, capped) = qty_for_notional(remaining_cap, px, rules);
                quote_from_price_qty(px, capped, rules, false)
            } else {
                quote_from_price_qty(px, qty, rules, false)
            }
        })
    };
    let ask = if pause_adding_ask || quote_usd <= 0.0 {
        None
    } else {
        ask_px.and_then(|px| {
            let (_, raw) = qty_for_notional(quote_usd, px, rules);
            let (_, qty) = ensure_min_qty(raw, px, rules, None);
            if qty * px > remaining_cap + 1e-6 && remaining_cap > 0.0 {
                let (_, capped) = qty_for_notional(remaining_cap, px, rules);
                quote_from_price_qty(px, capped, rules, false)
            } else {
                quote_from_price_qty(px, qty, rules, false)
            }
        })
    };

    let mode = if bid.is_none() && ask.is_none() {
        QuoteMode::Paused
    } else {
        QuoteMode::TwoSided
    };
    QuotePlan {
        mode,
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

/// Absolute reference move in bps between two prints.
pub fn reference_move_bps(from_price: f64, to_price: f64) -> f64 {
    if !(from_price > 0.0) || !(to_price > 0.0) {
        return 0.0;
    }
    ((to_price - from_price) / from_price).abs() * 10_000.0
}

/// Cancel/reprice when the reference moved enough since the quote was priced.
pub fn should_cancel_on_reference_move(
    quote_ref_price: f64,
    current_ref_price: f64,
    params: &MmParams,
    using_binance: bool,
) -> bool {
    let moved = reference_move_bps(quote_ref_price, current_ref_price);
    if params.stale_quote_cancel_bps > 0.0 && moved + 1e-12 >= params.stale_quote_cancel_bps {
        return true;
    }
    using_binance
        && params.cancel_on_binance_move_bps > 0.0
        && moved + 1e-12 >= params.cancel_on_binance_move_bps
}

/// Recenter only after the configured min move, unless a shield cancel fired.
pub fn should_recenter(
    quote_ref_price: f64,
    current_ref_price: f64,
    params: &MmParams,
    force_cancel: bool,
) -> bool {
    if force_cancel {
        return true;
    }
    if quote_ref_price <= 0.0 {
        return true;
    }
    reference_move_bps(quote_ref_price, current_ref_price) + 1e-12 >= params.recenter_min_move_bps
}

/// Queue re-jump cooldown: skip churn when quotes are already fresh.
pub fn queue_rejump_blocked(
    last_replace_ms: i64,
    now_ms: i64,
    cooldown_s: f64,
    quotes_are_fresh: bool,
) -> bool {
    if !quotes_are_fresh || cooldown_s <= 0.0 || last_replace_ms <= 0 {
        return false;
    }
    let elapsed_s = (now_ms - last_replace_ms) as f64 / 1000.0;
    elapsed_s + 1e-12 < cooldown_s
}

/// Evaluate rolling-window shields. `0` disables a numeric guard.
pub fn evaluate_shield(
    window: &PriceWindow,
    now_ms: i64,
    params: &MmParams,
    quote_ref_price: f64,
    current_ref_price: f64,
    using_binance: bool,
    fast_move_until_ms: i64,
) -> ShieldDecision {
    let mut decision = ShieldDecision::default();

    if now_ms < fast_move_until_ms {
        decision.pause_all = true;
        decision.fast_move = true;
        decision.reason = Some("Fast reference move cooldown".into());
        return decision;
    }

    if params.fast_move_bps > 0.0 {
        if let Some(moved) = window.fast_move_bps(now_ms, params.fast_move_window_s) {
            if moved + 1e-12 >= params.fast_move_bps {
                decision.pause_all = true;
                decision.fast_move = true;
                decision.reason = Some(format!(
                    "Fast reference move {moved:.2} bps in {:.1}s",
                    params.fast_move_window_s
                ));
                return decision;
            }
        }
    }

    if params.vol_pause_bps > 0.0 {
        if let Some(range) = window.range_bps(now_ms, params.vol_pause_window_s) {
            if range + 1e-12 >= params.vol_pause_bps {
                decision.pause_all = true;
                decision.reason = Some(format!(
                    "Volatility pause: {range:.1} bps range over {:.0}s",
                    params.vol_pause_window_s
                ));
                return decision;
            }
        }
    }

    if params.trend_guard_bps > 0.0 {
        if let Some(trend) = window.move_bps(now_ms, params.trend_guard_window_s) {
            if trend.abs() + 1e-12 >= params.trend_guard_bps {
                decision.pause_entries = true;
                decision.reason = Some(format!(
                    "Trend guard: {trend:.1} bps over {:.0}s",
                    params.trend_guard_window_s
                ));
            }
        }
    }

    if params.trend_filter_bps > 0.0 {
        if let Some(drift) = window.move_bps(now_ms, params.trend_filter_window_s) {
            if drift + 1e-12 >= params.trend_filter_bps {
                // Price drifting up: asks are vulnerable, pause adding shorts.
                decision.pull_ask = true;
                if decision.reason.is_none() {
                    decision.reason = Some(format!(
                        "Trend filter: +{drift:.2} bps over {:.0}s",
                        params.trend_filter_window_s
                    ));
                }
            } else if drift - 1e-12 <= -params.trend_filter_bps {
                decision.pull_bid = true;
                if decision.reason.is_none() {
                    decision.reason = Some(format!(
                        "Trend filter: {drift:.2} bps over {:.0}s",
                        params.trend_filter_window_s
                    ));
                }
            }
        }
    }

    decision.cancel_on_move =
        should_cancel_on_reference_move(quote_ref_price, current_ref_price, params, using_binance);
    decision
}

/// True when an open position has moved `stop_bps` against entry.
pub fn position_stop_triggered(
    signed_qty: f64,
    entry_price: f64,
    mark_price: f64,
    stop_bps: f64,
    lot: f64,
) -> bool {
    if stop_bps <= 0.0 || !(entry_price > 0.0) || !(mark_price > 0.0) {
        return false;
    }
    if signed_qty.abs() + 1e-12 < lot.max(1e-12) {
        return false;
    }
    let adverse_bps = if signed_qty > 0.0 {
        (entry_price - mark_price) / entry_price * 10_000.0
    } else {
        (mark_price - entry_price) / entry_price * 10_000.0
    };
    adverse_bps + 1e-12 >= stop_bps
}

/// One fill considered for session volume. Independent of the indexer record type
/// so unit tests can feed overlapping 50-item windows without a live client.
#[derive(Debug, Clone)]
pub struct SessionFill {
    pub trade_id: String,
    pub market_id: String,
    pub market_symbol: String,
    pub side: String,
    pub price: f64,
    pub size: f64,
    pub notional: f64,
    pub timestamp: i64,
}

/// In-memory per-session fill set. Survives the indexer's 50-item history cap
/// by remembering every fill seen since the session started.
#[derive(Debug, Clone, Default)]
pub struct SessionFillAccumulator {
    seen: HashSet<String>,
    volume: f64,
    fills: u64,
}

impl SessionFillAccumulator {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reset(&mut self) {
        self.seen.clear();
        self.volume = 0.0;
        self.fills = 0;
    }

    pub fn volume(&self) -> f64 {
        self.volume
    }

    pub fn fills(&self) -> u64 {
        self.fills
    }

    /// Dedup key: `trade_id` when present, otherwise a composite of the fill.
    pub fn dedup_key(fill: &SessionFill) -> String {
        let trade_id = fill.trade_id.trim();
        if !trade_id.is_empty() {
            format!("id:{trade_id}")
        } else {
            format!(
                "k:{}|{}|{}|{}|{}",
                fill.timestamp,
                fill.market_symbol.to_ascii_uppercase(),
                fill.side.to_ascii_lowercase(),
                fill.price.to_bits(),
                fill.size.to_bits()
            )
        }
    }

    /// True when the fill belongs to this MM session's market and start time.
    pub fn fill_in_session(
        fill: &SessionFill,
        started_at_ms: i64,
        market_symbol: &str,
        base_asset: &str,
    ) -> bool {
        Self::fill_in_session_market(fill, started_at_ms, market_symbol, base_asset, "")
    }

    /// Same as [`fill_in_session`], also matching indexer `market_id` when present.
    pub fn fill_in_session_market(
        fill: &SessionFill,
        started_at_ms: i64,
        market_symbol: &str,
        base_asset: &str,
        market_id: &str,
    ) -> bool {
        if fill.timestamp < started_at_ms {
            return false;
        }
        if !market_id.is_empty() && fill.market_id.eq_ignore_ascii_case(market_id) {
            return true;
        }
        fill.market_symbol.eq_ignore_ascii_case(market_symbol)
            || fill
                .market_symbol
                .to_uppercase()
                .starts_with(&base_asset.to_uppercase())
    }

    /// Record a fill if it is new to this session. Returns true when counted.
    pub fn ingest(
        &mut self,
        fill: &SessionFill,
        started_at_ms: i64,
        market_symbol: &str,
        base_asset: &str,
    ) -> bool {
        if !Self::fill_in_session(fill, started_at_ms, market_symbol, base_asset) {
            return false;
        }
        if !self.seen.insert(Self::dedup_key(fill)) {
            return false;
        }
        self.volume += fill.notional;
        self.fills = self.fills.saturating_add(1);
        true
    }

    /// Record a fill, matching `market_id` in addition to symbol / base asset.
    pub fn ingest_market(
        &mut self,
        fill: &SessionFill,
        started_at_ms: i64,
        market_symbol: &str,
        base_asset: &str,
        market_id: &str,
    ) -> bool {
        if !Self::fill_in_session_market(fill, started_at_ms, market_symbol, base_asset, market_id)
        {
            return false;
        }
        if !self.seen.insert(Self::dedup_key(fill)) {
            return false;
        }
        self.volume += fill.notional;
        self.fills = self.fills.saturating_add(1);
        true
    }

    /// Ingest one history window (typically the latest 50 indexer fills).
    pub fn ingest_window(
        &mut self,
        fills: &[SessionFill],
        started_at_ms: i64,
        market_symbol: &str,
        base_asset: &str,
    ) {
        self.ingest_window_market(fills, started_at_ms, market_symbol, base_asset, "");
    }

    /// Ingest one history window, matching fills by `market_id` as well as symbol.
    pub fn ingest_window_market(
        &mut self,
        fills: &[SessionFill],
        started_at_ms: i64,
        market_symbol: &str,
        base_asset: &str,
        market_id: &str,
    ) {
        for fill in fills {
            self.ingest_market(fill, started_at_ms, market_symbol, base_asset, market_id);
        }
    }
}

/// Elapsed session time from start to `ended_at_ms` (now, or the stop instant).
pub fn session_runtime_ms(started_at_ms: i64, ended_at_ms: i64) -> i64 {
    if started_at_ms <= 0 {
        0
    } else {
        (ended_at_ms - started_at_ms).max(0)
    }
}

/// Compact runtime: `12s`, `12m 34s`, or `1h 05m`.
pub fn format_session_runtime(duration_ms: i64) -> String {
    let total_s = (duration_ms.max(0) / 1000) as u64;
    let hours = total_s / 3600;
    let minutes = (total_s % 3600) / 60;
    let seconds = total_s % 60;
    if hours > 0 {
        format!("{hours}h {minutes:02}m")
    } else if minutes > 0 {
        format!("{minutes}m {seconds:02}s")
    } else {
        format!("{seconds}s")
    }
}

/// Signed session PnL for the stop recap: `+$1.23` or `-$1.23`.
pub fn format_signed_usd(pnl: f64, usd: &str) -> String {
    if pnl >= 0.0 {
        format!("+${usd}")
    } else {
        format!("-${usd}")
    }
}

/// Session cost per $1M volume. Positive means the session paid to generate volume.
pub fn cost_per_million(session_pnl: f64, session_volume: f64) -> Option<f64> {
    if !(session_volume > 0.0) {
        return None;
    }
    Some(-session_pnl / session_volume * 1_000_000.0)
}

/// Apply safety-revert quoting once cost/M exceeds the configured threshold.
pub fn apply_safety_revert(params: &MmParams, reverted: bool) -> MmParams {
    let mut effective = params.clone();
    if reverted {
        effective.entry_edge_bps = effective
            .entry_edge_bps
            .max(params.safety_revert_edge_bps.max(0.0));
        if params.safety_revert_vol_pause_bps > 0.0 {
            effective.vol_pause_bps = if effective.vol_pause_bps > 0.0 {
                effective
                    .vol_pause_bps
                    .min(params.safety_revert_vol_pause_bps)
            } else {
                params.safety_revert_vol_pause_bps
            };
        }
    }
    effective
}

pub fn safety_revert_ready(
    started_at_ms: i64,
    now_ms: i64,
    session_volume: f64,
    cost_m: Option<f64>,
    threshold: f64,
) -> bool {
    if threshold <= 0.0 || session_volume <= 0.0 {
        return false;
    }
    let warmed = (now_ms - started_at_ms) as f64 / 1000.0 + 1e-12 >= SAFETY_REVERT_WARMUP_S;
    warmed && cost_m.map(|c| c + 1e-12 >= threshold).unwrap_or(false)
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

/// True when the exchange rejected a post-only quote because the book moved
/// through it. This is a normal requote signal, not a fatal exchange failure.
pub fn is_post_only_cross_error(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    lower.contains("postonlyorderwouldtrade")
        || lower.contains("post_only")
        || lower.contains("post-only")
        || lower.contains("would trade")
        || lower.contains("would match")
}

/// Advance the consecutive-error counter. Post-only book crosses do not count.
pub fn next_consecutive_mm_errors(current: u32, err: &str) -> u32 {
    if is_post_only_cross_error(err) {
        current
    } else {
        current.saturating_add(1)
    }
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

/// Apply a new budget and overwrite size, inventory, session loss, and daily loss.
/// Later individual edits can override the scaled fields without changing the stored budget.
pub fn apply_budget(params: &mut MmParams, budget_usd: f64) {
    let budget = round_usd(budget_usd.max(0.01));
    params.budget_usd = budget;
    params.order_size_usd = scaled_order_size_usd(budget);
    params.max_inventory_usd = scaled_max_inventory_usd(budget);
    params.max_loss_usd = scaled_max_loss_usd(budget);
    params.daily_loss_usd = scaled_max_loss_usd(budget);
}

/// Aggressive IOC price for a reduce-only stop exit.
pub fn stop_exit_price(
    book: TopOfBook,
    is_buy: bool,
    trading_bound: f64,
    decimals: usize,
) -> (String, f64) {
    let bound = if trading_bound > 0.0 {
        trading_bound
    } else {
        0.05
    };
    let raw = if is_buy {
        book.best_ask * (1.0 + 0.003)
    } else {
        book.best_bid * (1.0 - 0.003)
    };
    let mid = book.mid();
    let capped = if is_buy {
        raw.min(mid * (1.0 + bound))
    } else {
        raw.max(mid * (1.0 - bound)).max(book.tick_floor(decimals))
    };
    if is_buy {
        ceil_price_to_tick(capped, 10_f64.powi(-(decimals as i32)), decimals)
    } else {
        floor_price_to_tick(capped, 10_f64.powi(-(decimals as i32)), decimals)
    }
}

impl TopOfBook {
    fn tick_floor(self, decimals: usize) -> f64 {
        10_f64.powi(-(decimals as i32)).max(1e-12)
    }
}

/// Markdown-safe summary of every Auto / Advanced knob.
pub fn format_all_settings(params: &MmParams) -> String {
    format!(
        "📋 *MM settings*\n\
         Strategy: *Auto (Best)*\n\
         Market: *{}*\n\
         Budget: *${:.2}*\n\
         Order size: *${:.2}*\n\
         Max inventory: *${:.2}*\n\
         Session loss: *${:.2}*\n\
         Daily loss: *${:.2}*\n\
         Entry edge: *{:.2} bps* (max {:.2})\n\
         Exit edge: *{:.2} bps*\n\
         Extra edge / bp 10s vol: *{:.2}*\n\
         Inventory skew: *{:.2} bps*\n\
         Stale quote cancel: *{:.2} bps*\n\
         Cancel on Binance move: *{:.2} bps*\n\
         Fast-move pull: *{:.2} bps / {:.1}s*\n\
         Vol pause: *{:.1} bps / {:.0}s*\n\
         Trend guard: *{:.1} bps / {:.0}s*\n\
         Trend filter: *{:.2} bps / {:.0}s*\n\
         Recenter min move: *{:.2} bps*\n\
         Refresh: *{:.1}s*\n\
         Queue rejump cooldown: *{:.1}s*\n\
         Stop-loss: *{:.1} bps*\n\
         Turnover cap: *${:.0}*\n\
         Cost alert / $1M: *{:.2}*\n\
         Safety revert / $1M: *{:.2}* → edge *{:.2} bps*, vol pause *{:.1}*",
        params.market_symbol,
        params.budget_usd,
        params.order_size_usd,
        params.max_inventory_usd,
        params.max_loss_usd,
        params.daily_loss_usd,
        params.entry_edge_bps,
        params.max_entry_edge_bps,
        params.exit_edge_bps,
        params.extra_edge_per_bp_10s_vol,
        params.inventory_skew_bps,
        params.stale_quote_cancel_bps,
        params.cancel_on_binance_move_bps,
        params.fast_move_bps,
        params.fast_move_window_s,
        params.vol_pause_bps,
        params.vol_pause_window_s,
        params.trend_guard_bps,
        params.trend_guard_window_s,
        params.trend_filter_bps,
        params.trend_filter_window_s,
        params.recenter_min_move_bps,
        params.refresh_interval_s,
        params.queue_rejump_cooldown_s,
        params.stop_loss_bps,
        params.turnover_cap_usd,
        params.cost_alert_per_m,
        params.safety_revert_per_m,
        params.safety_revert_edge_bps,
        params.safety_revert_vol_pause_bps,
    )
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
        let mut p = MmParams::auto_defaults();
        p.market_id = "0xbtc".into();
        p.market_symbol = "BTC-USDT".into();
        p.short_name = "btc".into();
        apply_budget(&mut p, 20.0);
        p
    }

    fn clear_shield() -> ShieldDecision {
        ShieldDecision::default()
    }

    fn window_with(samples: &[(i64, f64)]) -> PriceWindow {
        let mut w = PriceWindow::new();
        for (ts, px) in samples {
            w.push(*ts, *px);
        }
        w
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

        assert!((bid - 100_000.1).abs() < 1e-9);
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
        assert!((mid - bid - 20.0).abs() < 0.15, "bid {bid} mid {mid}");
        assert!((ask - mid - 20.0).abs() < 0.15, "ask {ask} mid {mid}");
    }

    #[test]
    fn flat_inventory_quotes_both_sides() {
        let plan = build_quote_plan(
            book(),
            0.0,
            100_000.1,
            100_000.1,
            &params(),
            btc_rules(),
            &clear_shield(),
            None,
        );
        assert_eq!(plan.mode, QuoteMode::TwoSided);
        assert!(plan.bid.is_some());
        assert!(plan.ask.is_some());
        assert!(!plan.bid.as_ref().unwrap().reduce_only);
        assert!(!plan.ask.as_ref().unwrap().reduce_only);
    }

    #[test]
    fn long_inventory_quotes_reduce_only_ask_and_can_still_bid_under_cap() {
        let plan = build_quote_plan(
            book(),
            0.0001,
            100_000.1,
            100_000.1,
            &params(),
            btc_rules(),
            &clear_shield(),
            None,
        );
        let ask = plan.ask.expect("flatten ask");
        assert!(ask.reduce_only);
        assert!(ask.qty <= 0.0001 + 1e-12);
        assert!(ask.price > book().best_bid);
        // $10 long vs $20 cap still leaves room to add.
        assert!(plan.bid.is_some());
        assert!(!plan.bid.as_ref().unwrap().reduce_only);
    }

    #[test]
    fn long_at_inventory_cap_cancels_bid_and_quotes_reduce_only_ask() {
        let plan = build_quote_plan(
            book(),
            0.0002,
            100_000.1,
            100_000.1,
            &params(),
            btc_rules(),
            &clear_shield(),
            None,
        );
        assert_eq!(plan.mode, QuoteMode::FlattenLong);
        assert!(plan.bid.is_none());
        let ask = plan.ask.expect("flatten ask");
        assert!(ask.reduce_only);
        assert!(ask.qty <= 0.0002 + 1e-12);
    }

    #[test]
    fn short_inventory_quotes_reduce_only_bid() {
        let plan = build_quote_plan(
            book(),
            -0.0002,
            100_000.1,
            100_000.1,
            &params(),
            btc_rules(),
            &clear_shield(),
            None,
        );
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
        p.max_inventory_usd = 5.0;
        let plan = build_quote_plan(
            book(),
            0.0,
            100_000.1,
            100_000.1,
            &p,
            btc_rules(),
            &clear_shield(),
            None,
        );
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
    fn post_only_cross_error_matches_exchange_reject_and_skips_circuit() {
        assert!(is_post_only_cross_error("PostOnlyOrderWouldTrade"));
        assert!(is_post_only_cross_error(
            "submit_order: PostOnlyOrderWouldTrade"
        ));
        assert!(is_post_only_cross_error("POSTONLYORDERWOULDTRADE"));
        assert!(is_post_only_cross_error("post_only reject"));
        assert!(is_post_only_cross_error("order would trade"));
        assert!(is_post_only_cross_error("quote would match"));
        assert!(!is_post_only_cross_error("InsufficientMargin"));
        assert!(!is_post_only_cross_error("Could not read top of book"));

        let mut consecutive = 0u32;
        for _ in 0..8 {
            consecutive = next_consecutive_mm_errors(consecutive, "PostOnlyOrderWouldTrade");
        }
        assert_eq!(consecutive, 0);
        assert!(!circuit_breaker_tripped(consecutive));

        consecutive = 0;
        for _ in 0..5 {
            consecutive = next_consecutive_mm_errors(consecutive, "indexer timeout");
        }
        assert!(circuit_breaker_tripped(consecutive));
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
        assert!((p.daily_loss_usd - 3.0).abs() < 1e-9);
    }

    #[test]
    fn budget_50_and_200_scale_with_the_same_formula() {
        let mut p = MmParams::default();
        apply_budget(&mut p, 50.0);
        assert!((p.order_size_usd - 25.0).abs() < 1e-9);
        assert!((p.max_inventory_usd - 50.0).abs() < 1e-9);
        assert!((p.max_loss_usd - 7.5).abs() < 1e-9);
        assert!((p.daily_loss_usd - 7.5).abs() < 1e-9);

        apply_budget(&mut p, 200.0);
        assert!((p.budget_usd - 200.0).abs() < 1e-9);
        assert!((p.order_size_usd - 100.0).abs() < 1e-9);
        assert!((p.max_inventory_usd - 200.0).abs() < 1e-9);
        assert!((p.max_loss_usd - 30.0).abs() < 1e-9);
        assert!((p.daily_loss_usd - 30.0).abs() < 1e-9);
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
        assert!((p.daily_loss_usd - 30.0).abs() < 1e-9);
    }

    #[test]
    fn rolling_window_fast_move_drift_range_and_trend() {
        let t0 = 1_000_000;
        // 1.5s fast move: 4+ bps jump inside 1.5s.
        let fast = window_with(&[
            (t0, 100_000.0),
            (t0 + 800, 100_000.0),
            (t0 + 1_400, 100_050.0), // 5 bps
        ]);
        let moved = fast.fast_move_bps(t0 + 1_400, 1.5).unwrap();
        assert!(moved + 1e-9 >= 4.0, "fast move {moved}");

        // 20s drift of 2+ bps.
        let drift = window_with(&[(t0, 100_000.0), (t0 + 20_000, 100_030.0)]);
        let d = drift.move_bps(t0 + 20_000, 20.0).unwrap();
        assert!((d - 3.0).abs() < 0.05, "drift {d}");

        // 900s range of 100 bps: 100000 to 101000.
        let range_w = window_with(&[
            (t0, 100_000.0),
            (t0 + 100_000, 101_000.0),
            (t0 + 900_000, 100_500.0),
        ]);
        let range = range_w.range_bps(t0 + 900_000, 900.0).unwrap();
        assert!(range + 1e-9 >= 99.0, "range {range}");

        // 900s directional trend of 20 bps.
        let trend_w = window_with(&[(t0, 100_000.0), (t0 + 900_000, 100_200.0)]);
        let trend = trend_w.move_bps(t0 + 900_000, 900.0).unwrap();
        assert!((trend - 20.0).abs() < 0.05, "trend {trend}");
    }

    #[test]
    fn cancel_on_binance_move_and_fast_move_pull() {
        let p = params();
        assert!(should_cancel_on_reference_move(
            100_000.0, 100_010.0, &p, true
        )); // 1.0 bp
        assert!(!should_cancel_on_reference_move(
            100_000.0, 100_004.0, &p, true
        )); // 0.4 bp, below stale 0.5

        let t0 = 5_000_000;
        let window = window_with(&[(t0, 100_000.0), (t0 + 1_000, 100_050.0)]);
        let decision = evaluate_shield(&window, t0 + 1_000, &p, 100_000.0, 100_050.0, true, 0);
        assert!(decision.fast_move);
        assert!(decision.pause_all);
    }

    #[test]
    fn vol_and_trend_pause_then_resume() {
        let p = params();
        let t0 = 9_000_000;
        let hot = window_with(&[
            (t0, 100_000.0),
            (t0 + 10_000, 101_100.0),
            (t0 + 20_000, 100_000.0),
        ]);
        let paused = evaluate_shield(&hot, t0 + 20_000, &p, 0.0, 100_000.0, true, 0);
        assert!(paused.pause_all, "{paused:?}");

        let calm = window_with(&[
            (t0, 100_000.0),
            (t0 + 10_000, 100_020.0),
            (t0 + 20_000, 100_010.0),
        ]);
        let resumed = evaluate_shield(&calm, t0 + 20_000, &p, 0.0, 100_010.0, true, 0);
        assert!(!resumed.pause_all);

        let trending = window_with(&[(t0, 100_000.0), (t0 + 900_000, 100_250.0)]);
        let trend = evaluate_shield(&trending, t0 + 900_000, &p, 0.0, 100_250.0, true, 0);
        assert!(trend.pause_entries);
        assert!(!trend.pause_all);

        let faded = window_with(&[(t0, 100_000.0), (t0 + 900_000, 100_050.0)]);
        let clear = evaluate_shield(&faded, t0 + 900_000, &p, 0.0, 100_050.0, true, 0);
        assert!(!clear.pause_entries);
    }

    #[test]
    fn entry_exit_edge_and_inventory_skew_math() {
        let p = params();
        let (bid_flat, ask_flat) = prices_from_edges(100_000.0, 0.5, 0.5);
        assert!((100_000.0 - bid_flat - 5.0).abs() < 1e-6);
        assert!((ask_flat - 100_000.0 - 5.0).abs() < 1e-6);

        let (bid_e, ask_e, _, _) = skewed_edges(0.0, 0.0, &p, 0.0);
        assert!((bid_e - 0.5).abs() < 1e-9);
        assert!((ask_e - 0.5).abs() < 1e-9);

        // Half inventory: 1.5 bps of the 3.0 bps max skew.
        let (bid_long, ask_long, _, _) = skewed_edges(0.0001, 10.0, &p, 0.0);
        assert!((bid_long - 2.0).abs() < 1e-9, "adding bid edge {bid_long}");
        assert!((ask_long - (-2.5)).abs() < 1e-9, "exit ask edge {ask_long}");

        let (bid_short, ask_short, _, _) = skewed_edges(-0.0001, 10.0, &p, 0.0);
        assert!((ask_short - 2.0).abs() < 1e-9);
        assert!((bid_short - (-2.5)).abs() < 1e-9);
    }

    #[test]
    fn per_position_stop_loss_triggers_at_15_bps() {
        assert!(!position_stop_triggered(
            0.0001, 100_000.0, 99_860.0, 15.0, 0.0001
        )); // 14 bps
        assert!(position_stop_triggered(
            0.0001, 100_000.0, 99_850.0, 15.0, 0.0001
        )); // 15 bps
        assert!(position_stop_triggered(
            -0.0001, 100_000.0, 100_150.0, 15.0, 0.0001
        ));
        assert!(!position_stop_triggered(
            0.0, 100_000.0, 99_000.0, 15.0, 0.0001
        ));
    }

    #[test]
    fn queue_rejump_cooldown_blocks_fresh_churn() {
        assert!(queue_rejump_blocked(1_000, 3_000, 5.0, true));
        assert!(!queue_rejump_blocked(1_000, 7_000, 5.0, true));
        assert!(!queue_rejump_blocked(1_000, 3_000, 5.0, false));
        assert!(!queue_rejump_blocked(0, 3_000, 5.0, true));
    }

    #[test]
    fn cost_per_million_uses_session_pnl_over_volume() {
        assert!(cost_per_million(-1.0, 0.0).is_none());
        let cost = cost_per_million(-2.0, 1_000_000.0).unwrap();
        assert!((cost - 2.0).abs() < 1e-9);
        let rebate = cost_per_million(5.0, 500_000.0).unwrap();
        assert!((rebate - (-10.0)).abs() < 1e-9);
    }

    #[test]
    fn trend_guard_still_allows_reduce_only_flatten() {
        let mut shield = clear_shield();
        shield.pause_entries = true;
        shield.reason = Some("Trend guard".into());
        let plan = build_quote_plan(
            book(),
            0.0001,
            100_000.1,
            100_000.1,
            &params(),
            btc_rules(),
            &shield,
            None,
        );
        assert!(plan.bid.is_none());
        let ask = plan.ask.expect("reduce-only flatten");
        assert!(ask.reduce_only);
    }

    #[test]
    fn reset_to_auto_defaults_keeps_market_and_budget() {
        let mut p = params();
        apply_budget(&mut p, 200.0);
        p.entry_edge_bps = 4.0;
        p.market_symbol = "ETH-USDT".into();
        p.reset_to_auto_defaults();
        assert_eq!(p.market_symbol, "ETH-USDT");
        assert!((p.budget_usd - 200.0).abs() < 1e-9);
        assert!((p.entry_edge_bps - DEFAULT_ENTRY_EDGE_BPS).abs() < 1e-9);
        assert!((p.order_size_usd - 100.0).abs() < 1e-9);
    }

    fn session_fill(id: &str, ts: i64, notional: f64) -> SessionFill {
        SessionFill {
            trade_id: id.into(),
            market_id: "0xbtc".into(),
            market_symbol: "BTC-USDT".into(),
            side: "buy".into(),
            price: 100_000.0,
            size: notional / 100_000.0,
            notional,
            timestamp: ts,
        }
    }

    #[test]
    fn session_fill_accumulator_keeps_volume_past_fifty_fills_across_overlapping_ticks() {
        let started = 1_000;
        let all: Vec<SessionFill> = (0..80)
            .map(|i| session_fill(&format!("t{i}"), started + i as i64, 10.0))
            .collect();
        let mut acc = SessionFillAccumulator::new();

        // Tick 1: indexer returns the first 50 fills.
        acc.ingest_window(&all[0..50], started, "BTC-USDT", "BTC");
        assert_eq!(acc.fills(), 50);
        assert!((acc.volume() - 500.0).abs() < 1e-9);

        // Tick 2: overlapping window of the latest 50 (fills 20..70).
        acc.ingest_window(&all[20..70], started, "BTC-USDT", "BTC");
        assert_eq!(
            acc.fills(),
            70,
            "older fills must not drop after the 50-cap"
        );
        assert!((acc.volume() - 700.0).abs() < 1e-9);

        // Tick 3: latest 50 again (fills 30..80), still overlapping.
        acc.ingest_window(&all[30..80], started, "BTC-USDT", "BTC");
        assert_eq!(acc.fills(), 80);
        assert!((acc.volume() - 800.0).abs() < 1e-9);

        // Same window again, plus duplicate trade_ids inside the slice.
        let mut dup_window = all[30..80].to_vec();
        dup_window.push(all[30].clone());
        dup_window.push(all[79].clone());
        acc.ingest_window(&dup_window, started, "BTC-USDT", "BTC");
        assert_eq!(acc.fills(), 80, "duplicate trade_ids must not double-count");
        assert!((acc.volume() - 800.0).abs() < 1e-9);

        // A 50-item slice alone would undercount this session.
        let slice_volume: f64 = all[30..80].iter().map(|f| f.notional).sum();
        assert!((slice_volume - 500.0).abs() < 1e-9);
        assert!(acc.volume() > slice_volume);
    }

    #[test]
    fn empty_trade_id_dedups_on_composite_key_and_reset_clears_session() {
        let started = 5_000;
        let mut acc = SessionFillAccumulator::new();
        let mut a = session_fill("", started + 10, 25.0);
        a.side = "sell".into();
        let mut b = a.clone();
        acc.ingest(&a, started, "BTC-USDT", "BTC");
        acc.ingest(&b, started, "BTC-USDT", "BTC");
        assert_eq!(acc.fills(), 1);
        assert!((acc.volume() - 25.0).abs() < 1e-9);

        b.timestamp += 1;
        acc.ingest(&b, started, "BTC-USDT", "BTC");
        assert_eq!(acc.fills(), 2);

        let pre_session = session_fill("old", started - 1, 99.0);
        acc.ingest(&pre_session, started, "BTC-USDT", "BTC");
        assert_eq!(acc.fills(), 2);

        let other_market = SessionFill {
            trade_id: "eth1".into(),
            market_id: "0xeth".into(),
            market_symbol: "ETH-USDT".into(),
            side: "buy".into(),
            price: 3_000.0,
            size: 0.01,
            notional: 30.0,
            timestamp: started + 20,
        };
        acc.ingest(&other_market, started, "BTC-USDT", "BTC");
        assert_eq!(acc.fills(), 2);

        acc.reset();
        assert_eq!(acc.fills(), 0);
        assert!((acc.volume() - 0.0).abs() < 1e-9);
        acc.ingest(&a, started, "BTC-USDT", "BTC");
        assert_eq!(acc.fills(), 1);
    }

    #[test]
    fn accumulated_volume_feeds_cost_per_million_after_fifty_fills() {
        let started = 1_000;
        let all: Vec<SessionFill> = (0..80)
            .map(|i| session_fill(&format!("t{i}"), started + i as i64, 12_500.0))
            .collect();
        let mut acc = SessionFillAccumulator::new();
        acc.ingest_window(&all[0..50], started, "BTC-USDT", "BTC");
        acc.ingest_window(&all[30..80], started, "BTC-USDT", "BTC");
        assert_eq!(acc.fills(), 80);
        assert!((acc.volume() - 1_000_000.0).abs() < 1e-6);
        let cost = cost_per_million(-4.0, acc.volume()).unwrap();
        assert!((cost - 4.0).abs() < 1e-9);
        // The last 50-item slice is only $625k, which would inflate cost/M.
        let slice_volume: f64 = all[30..80].iter().map(|f| f.notional).sum();
        let slice_cost = cost_per_million(-4.0, slice_volume).unwrap();
        assert!(slice_cost > cost);
    }

    #[test]
    fn session_runtime_formats_minutes_and_hours() {
        assert_eq!(format_session_runtime(12_000), "12s");
        assert_eq!(format_session_runtime(12 * 60_000 + 34_000), "12m 34s");
        assert_eq!(format_session_runtime(60 * 60_000 + 5 * 60_000), "1h 05m");
        assert_eq!(session_runtime_ms(1_000, 1_000 + 754_000), 754_000);
        assert_eq!(format_session_runtime(754_000), "12m 34s");
        assert_eq!(format_signed_usd(1.5, "1.50"), "+$1.50");
        assert_eq!(format_signed_usd(-2.25, "2.25"), "-$2.25");
    }

    #[test]
    fn parsed_real_fills_accumulate_into_session_volume() {
        use crate::trading::parse_trade_history_fill;

        let started = 1_735_000_000_000;
        let full = serde_json::json!({
            "trade_id": "fill-1",
            "market_id": "0xbtc",
            "direction": "buy",
            "price": "100000",
            "volume": "0.001",
            "filled_value": "100",
            "created_at_ms": started + 10
        });
        let compact = serde_json::json!({
            "tid": "fill-2",
            "m": "0xBTC",
            "d": "sell",
            "p": "100100",
            "v": "0.001",
            "fv": "100.1",
            "ca_ms": started + 20
        });
        let stale = serde_json::json!({
            "trade_id": "old",
            "market_id": "0xbtc",
            "direction": "buy",
            "price": "100000",
            "volume": "0.001",
            "filled_value": "100",
            "created_at_ms": started - 1
        });
        let missing_ts = serde_json::json!({
            "trade_id": "no-ts",
            "market_id": "0xbtc",
            "direction": "buy",
            "price": "100000",
            "volume": "0.001",
            "filled_value": "50"
        });

        let to_session = |rec: crate::trading::TradeHistoryRecord| SessionFill {
            trade_id: rec.trade_id,
            market_id: rec.market_id,
            market_symbol: rec.market_symbol,
            side: rec.side,
            price: rec.price,
            size: rec.size,
            notional: rec.notional,
            timestamp: rec.timestamp,
        };

        let window = vec![
            to_session(parse_trade_history_fill(&full, "BTC")),
            to_session(parse_trade_history_fill(&compact, "BTC")),
            to_session(parse_trade_history_fill(&stale, "BTC")),
            to_session(parse_trade_history_fill(&missing_ts, "BTC")),
        ];
        assert!(window[0].timestamp >= started);
        assert_eq!(window[3].timestamp, 0);

        let mut acc = SessionFillAccumulator::new();
        acc.ingest_window_market(&window, started, "BTC-USDT", "BTC", "0xbtc");
        assert_eq!(
            acc.fills(),
            2,
            "only in-session fills with real timestamps count"
        );
        assert!((acc.volume() - 200.1).abs() < 1e-9);
    }
}
