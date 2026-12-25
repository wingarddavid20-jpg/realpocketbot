//! Public Binance book-ticker feed used as the MM adverse-selection reference.
//!
//! Render and other hosts can receive HTTP 451 from Binance. The client walks
//! a short list of public endpoints and, if every one fails, reports that the
//! caller should fall back to the Real.xyz mid.

use std::time::Duration;

use serde::Deserialize;
use tracing::warn;

/// Public book-ticker endpoints, tried in order. No API key is required.
pub const BINANCE_BOOK_TICKER_URLS: &[&str] = &[
    "https://fapi.binance.com/fapi/v1/ticker/bookTicker",
    "https://data-api.binance.vision/api/v3/ticker/bookTicker",
    "https://api.binance.com/api/v3/ticker/bookTicker",
];

#[derive(Debug, Clone)]
pub struct ReferenceQuote {
    pub mid: f64,
    pub bid: f64,
    pub ask: f64,
    pub symbol: String,
    pub source: String,
}

#[derive(Debug, Deserialize)]
struct BookTicker {
    #[serde(default, rename = "bidPrice")]
    bid_price: Option<String>,
    #[serde(default, rename = "askPrice")]
    ask_price: Option<String>,
    #[serde(default)]
    bid: Option<String>,
    #[serde(default)]
    ask: Option<String>,
}

/// Map a Real.xyz base asset (`BTC`, `ETH`, …) to a Binance USDT pair.
/// Returns `None` for empty or obviously non-crypto underlyings.
pub fn binance_symbol_for_base(base_asset: &str) -> Option<String> {
    let base = base_asset
        .trim()
        .trim_end_matches("-USDT")
        .trim_end_matches("USDT")
        .to_ascii_uppercase();
    if base.is_empty() || !base.chars().all(|c| c.is_ascii_alphanumeric()) {
        return None;
    }
    Some(format!("{base}USDT"))
}

pub fn feed_http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(2))
        .connect_timeout(Duration::from_secs(2))
        .user_agent("realtgbot-mm/0.1")
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
}

fn parse_px(value: Option<&str>) -> Option<f64> {
    value
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|p| *p > 0.0)
}

fn mid_from_ticker(ticker: &BookTicker) -> Option<(f64, f64, f64)> {
    let bid = parse_px(ticker.bid_price.as_deref()).or_else(|| parse_px(ticker.bid.as_deref()))?;
    let ask = parse_px(ticker.ask_price.as_deref()).or_else(|| parse_px(ticker.ask.as_deref()))?;
    if ask <= bid {
        return None;
    }
    Some((bid, ask, (bid + ask) / 2.0))
}

/// Fetch a Binance mid, walking fallback endpoints on 451/timeout/parse errors.
pub async fn fetch_binance_mid(http: &reqwest::Client, symbol: &str) -> Option<ReferenceQuote> {
    for base in BINANCE_BOOK_TICKER_URLS {
        let url = format!("{base}?symbol={symbol}");
        match http.get(&url).send().await {
            Ok(resp) => {
                let status = resp.status();
                if !status.is_success() {
                    warn!(%url, %status, "Binance reference endpoint rejected the request");
                    continue;
                }
                match resp.json::<BookTicker>().await {
                    Ok(ticker) => {
                        if let Some((bid, ask, mid)) = mid_from_ticker(&ticker) {
                            return Some(ReferenceQuote {
                                mid,
                                bid,
                                ask,
                                symbol: symbol.to_string(),
                                source: (*base).to_string(),
                            });
                        }
                    }
                    Err(e) => {
                        warn!(%url, error = %e, "Binance reference payload was not a book ticker");
                    }
                }
            }
            Err(e) => {
                warn!(%url, error = %e, "Binance reference endpoint unreachable");
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_real_underlyings_to_binance_usdt_pairs() {
        assert_eq!(binance_symbol_for_base("BTC").as_deref(), Some("BTCUSDT"));
        assert_eq!(binance_symbol_for_base("eth").as_deref(), Some("ETHUSDT"));
        assert_eq!(
            binance_symbol_for_base("BTC-USDT").as_deref(),
            Some("BTCUSDT")
        );
        assert_eq!(binance_symbol_for_base("NVDA").as_deref(), Some("NVDAUSDT"));
        assert!(binance_symbol_for_base("").is_none());
    }

    #[test]
    fn fallback_list_includes_geo_resilient_public_hosts() {
        assert!(BINANCE_BOOK_TICKER_URLS
            .iter()
            .any(|u| u.contains("fapi.binance.com")));
        assert!(BINANCE_BOOK_TICKER_URLS
            .iter()
            .any(|u| u.contains("data-api.binance.vision")));
        assert!(BINANCE_BOOK_TICKER_URLS
            .iter()
            .any(|u| u.contains("api.binance.com")));
    }

    #[test]
    fn book_ticker_mid_requires_a_positive_spread() {
        let ok = BookTicker {
            bid_price: Some("100.0".into()),
            ask_price: Some("100.2".into()),
            bid: None,
            ask: None,
        };
        let (_, _, mid) = mid_from_ticker(&ok).unwrap();
        assert!((mid - 100.1).abs() < 1e-12);

        let crossed = BookTicker {
            bid_price: Some("100.2".into()),
            ask_price: Some("100.0".into()),
            bid: None,
            ask: None,
        };
        assert!(mid_from_ticker(&crossed).is_none());
    }
}
