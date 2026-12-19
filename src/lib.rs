use chrono::serde::ts_seconds_option;
use chrono::{DateTime, Utc};
use chrono::{NaiveDate, TimeZone};
use futures::lock::Mutex;
use futures::Stream;
use futures::StreamExt;
use libreauth::oath::TOTPBuilder;
use reqwest::header::HeaderMap;
use reqwest::header::HeaderValue;
use reqwest::multipart;
use reqwest::StatusCode;
use reqwest::Url;
use serde::{Deserialize, Serialize};
use serde::{Deserializer, Serializer};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::str;
use std::sync::Arc;
use std::time::Duration;
use thiserror::Error;
use tokio::time::sleep;
use typed_builder::TypedBuilder;

mod websocket;

/// Base delay between websocket reconnect attempts.
const RECONNECT_INITIAL_BACKOFF: Duration = Duration::from_secs(1);
/// Maximum delay between websocket reconnect attempts.
const RECONNECT_MAX_BACKOFF: Duration = Duration::from_secs(30);
/// A connection alive at least this long resets the reconnect backoff.
const RECONNECT_STABLE_SECS: u64 = 60;

/// Browser-like User-Agent used where TradingView inspects the client.
///
/// The HTML endpoints (e.g. the cookie login behind [`TradingView::get_user`])
/// serve a stripped page without the embedded `auth_token` to requests
/// without a realistic browser User-Agent, so default `reqwest` (which sends
/// none) and API-style UAs will not authenticate.
pub(crate) const DEFAULT_USER_AGENT: &str =
    "Mozilla/5.0 (X11; Linux x86_64; rv:144.0) Gecko/20100101 Firefox/144.0";

/// Install the rustls ring crypto provider exactly once (no-op unless the
/// `rustls` feature is enabled).
///
/// Without this, feature unification can enable both `ring` and `aws-lc-rs`
/// on the shared rustls crate, and rustls then panics on the first TLS
/// handshake ("no process-level `CryptoProvider`"). An explicit install
/// resolves the ambiguity. Callers that want a different provider can
/// install their own before the first request (ours is a no-op then).
#[cfg(feature = "rustls")]
pub(crate) fn ensure_crypto_provider() {
    use std::sync::Once;
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        // Deprecated since rustls 0.23.48 because ring lacks post-quantum key
        // exchange. ring is kept on purpose: unlike aws-lc-rs it needs no C
        // toolchain or cmake, which keeps static musl builds simple.
        #[allow(deprecated)]
        let installed = rustls::crypto::ring::default_provider().install_default();
        if installed.is_err() {
            log::debug!("A rustls crypto provider was already installed");
        }
    });
}

#[cfg(not(feature = "rustls"))]
pub(crate) fn ensure_crypto_provider() {}

/// The quote fields last seen for one symbol on a connection.
///
/// TradingView only sends the fields that changed, so each update is merged
/// into this. A closed market's snapshot, for example, carries `lp` but not
/// `lp_time`, which arrives in a separate packet.
#[derive(Debug, Default)]
struct QuoteState {
    price: Option<f64>,
    change: Option<f64>,
    change_percent: Option<f64>,
    timestamp: Option<u64>,
    volume: Option<f64>,
    update_mode: Option<UpdateMode>,
}

/// Merge a `qsd`/`qdm` packet into `quotes` and return the symbol's last
/// price.
///
/// Returns `None` for non-quote and error packets, for updates without a
/// trade field (`lp`, `lp_time` or `volume`, such as bid/ask changes) and
/// while the symbol's `lp` or `ch` hasn't been seen yet.
fn parse_last_price(
    packet: TradingViewPacket,
    quotes: &mut HashMap<String, QuoteState>,
) -> Option<TradingViewLastPrice> {
    if packet.packet_type != "qsd" && packet.packet_type != "qdm" {
        return None;
    }
    let mut data = packet.data?;
    let entry = data.pop()?;
    let object = entry.as_object()?;
    if object.get("s").and_then(|s| s.as_str()) != Some("ok") {
        return None;
    }
    // Keyed by the raw subject, which includes the currency, so one symbol
    // subscribed in two currencies keeps two states.
    let key = object.get("n").and_then(|n| n.as_str())?;
    let v = object.get("v").and_then(|v| v.as_object())?;
    let field = |name: &str| v.get(name).and_then(serde_json::Value::as_f64);

    let quote = quotes.entry(key.to_string()).or_default();
    if let Some(price) = field("lp") {
        quote.price = Some(price);
    }
    if let Some(change) = field("ch") {
        quote.change = Some(change);
    }
    if let Some(change_percent) = field("chp") {
        quote.change_percent = Some(change_percent);
    }
    // `lp_time` is the last trade's time in epoch seconds.
    if let Some(timestamp) = v.get("lp_time").and_then(serde_json::Value::as_u64) {
        quote.timestamp = Some(timestamp);
    }
    if let Some(volume) = field("volume") {
        quote.volume = Some(volume);
    }
    if let Some(update_mode) = v.get("update_mode").and_then(|mode| mode.as_str()) {
        quote.update_mode = Some(UpdateMode::parse(update_mode));
    }

    if !["lp", "lp_time", "volume"]
        .iter()
        .any(|name| v.contains_key(*name))
    {
        return None;
    }

    let (symbol, currency) = parse_symbol_key(key);
    Some(TradingViewLastPrice {
        symbol,
        currency,
        price: quote.price?,
        change: quote.change?,
        change_percent: quote.change_percent,
        timestamp: quote.timestamp,
        volume: quote.volume.unwrap_or_default(),
        update_mode: quote.update_mode.clone(),
    })
}

/// A whole number such as a timestamp, which TradingView sends as a JSON
/// float like `1797431400.0`. `None` when it's missing, negative, fractional,
/// not finite or too large for a `u64`.
fn whole_number(value: Option<&Value>) -> Option<u64> {
    let value = value?;
    value.as_u64().or_else(|| {
        // std has no checked float to integer conversion. A whole float
        // displays without a fraction, so parsing its text is exact, and
        // anything else fails to parse.
        value.as_f64()?.to_string().parse().ok()
    })
}

/// Extract the bars from a `timescale_update` packet.
///
/// The payload is `[chart_session, {"$prices": {"s": [{"v": [time, open,
/// high, low, close, volume]}, ...]}}]`. Anything else yields no bars.
fn parse_timescale_update(packet: &TradingViewPacket) -> Vec<Ohlc> {
    let rows = packet
        .data
        .as_ref()
        .and_then(|data| data.get(1))
        .and_then(|series| series.get("$prices"))
        .and_then(|prices| prices.get("s"))
        .and_then(|s| s.as_array());

    let value = |row: &[Value], index: usize| {
        row.get(index)
            .and_then(serde_json::Value::as_f64)
            .unwrap_or(0.0)
    };

    rows.into_iter()
        .flatten()
        .filter_map(|item| item.get("v").and_then(|v| v.as_array()))
        .map(|row| {
            Ohlc::builder()
                .timestamp(whole_number(row.first()).unwrap_or_default())
                .open(value(row, 1))
                .high(value(row, 2))
                .low(value(row, 3))
                .close(value(row, 4))
                .volume(value(row, 5))
                .build()
        })
        .collect()
}

/// Extract the earnings reports for the study `study_id` from a
/// `timescale_update` or `du` packet.
///
/// The payload is `[chart_session, {study_id: {"st": [{"i": index, "v":
/// [bar_time, eps_gaap, eps_estimate, fiscal_period_end, release_date_ms,
/// eps, revenue_estimate, revenue, flags]}, ...]}}]`. `1e100` marks a
/// missing value. Each report comes with its row index `i`, which a later
/// packet uses to resend the row. Reports from before the loaded bars have
/// negative indices, such as -1000127. Rows without an index or a release
/// date are skipped.
fn parse_earnings(packet: &TradingViewPacket, study_id: &str) -> Vec<(i64, Earnings)> {
    let rows = packet
        .data
        .as_ref()
        .and_then(|data| data.get(1))
        .and_then(|studies| studies.get(study_id))
        .and_then(|study| study.get("st"))
        .and_then(|st| st.as_array());

    // TradingView sends 1e100 for "no value".
    let value = |row: &[Value], index: usize| {
        row.get(index)
            .and_then(serde_json::Value::as_f64)
            .filter(|value| value.is_finite() && value.abs() < 1e99)
    };

    rows.into_iter()
        .flatten()
        .filter_map(|item| {
            let index = item.get("i")?.as_i64()?;
            let row = item.get("v")?.as_array()?;
            let report = Earnings {
                release_date: whole_number(row.get(4))? / 1000,
                fiscal_period_end: whole_number(row.get(3)).unwrap_or_default(),
                eps: value(row, 5),
                eps_estimate: value(row, 2),
                eps_gaap: value(row, 1),
                revenue: value(row, 7),
                revenue_estimate: value(row, 6),
            };
            Some((index, report))
        })
        .collect()
}

/// The text after the first `"key":` in a JSON body, up to the next comma.
/// For unquoted values such as numbers and booleans.
fn raw_json_field<'a>(body: &'a str, key: &str) -> Option<&'a str> {
    let pattern = format!("{key}\":");
    body.split(pattern.as_str()).nth(1)?.split(',').next()
}

/// The string after the first `"key":"` in a JSON body, up to its closing
/// quote.
fn string_json_field<'a>(body: &'a str, key: &str) -> Option<&'a str> {
    let pattern = format!("{key}\":\"");
    body.split(pattern.as_str()).nth(1)?.split('"').next()
}

/// Resolve the quote subject of a `qsd`/`qdm` entry to `EXCH:SYM` and the
/// currency it was subscribed in.
///
/// TV sends either a plain `"CME_MINI:ES1!"` (no currency) or a JSON
/// document of the form
/// `"={\"currency-id\":\"USD\",\"symbol\":\"CME_MINI:ES1!\"}"`.
/// The key is on every packet, so the currency needs no per-symbol state.
fn parse_symbol_key(raw: &str) -> (String, Option<Currency>) {
    let body = raw.strip_prefix('=').unwrap_or(raw);
    if body.starts_with('{') {
        if let Ok(value) = serde_json::from_str::<Value>(body) {
            if let Some(symbol) = value.get("symbol").and_then(|s| s.as_str()) {
                let currency = value
                    .get("currency-id")
                    .and_then(|c| Currency::deserialize(c).ok());
                return (symbol.to_string(), currency);
            }
        }
    }
    (body.to_string(), None)
}

pub use either::Either;
pub use websocket::{TradingViewPacket, WebSocketClient};

#[derive(Debug, Serialize, Deserialize, TypedBuilder)]
pub struct Source {
    country: String,
    description: String,
    #[serde(rename = "exchange-type")]
    exchange_type: String,
    id: String,
    name: String,
    url: String,
}

fn deserialize_holiday_dates<'de, D>(deserializer: D) -> Result<Vec<NaiveDate>, D::Error>
where
    D: Deserializer<'de>,
{
    let dates_str: String = Deserialize::deserialize(deserializer)?;

    dates_str
        .split(',')
        .map(|date_str| {
            NaiveDate::parse_from_str(date_str, "%Y%m%d").map_err(serde::de::Error::custom)
        })
        .collect()
}

fn serialize_holiday_dates<S>(dates: &[NaiveDate], serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    let date_strings: Vec<String> = dates
        .iter()
        .map(|date| date.format("%Y%m%d").to_string())
        .collect();
    serializer.serialize_str(&date_strings.join(","))
}

fn deserialize_timestamp<'de, D>(deserializer: D) -> Result<Option<DateTime<Utc>>, D::Error>
where
    D: Deserializer<'de>,
{
    // Deserialize as i64 to handle Unix timestamps
    let timestamp = i64::deserialize(deserializer)?;
    Utc.timestamp_opt(timestamp, 0)
        .single()
        .map(Some)
        .ok_or_else(|| serde::de::Error::custom(format!("Invalid Unix timestamp: {timestamp}")))
}

#[derive(Debug, Serialize, Deserialize, TypedBuilder)]
pub struct Instrument {
    #[serde(skip_deserializing)]
    pub ticker_symbol: String,
    pub short_description: String,
    pub exchange: String,
    pub listed_exchange: String,
    #[serde(alias = "currency_code", alias = "currency-id")]
    pub currency: Currency,
    pub isin: Option<String>,
    /// This is the price-to-earnings (P/E) ratio based on trailing twelve months (TTM) earnings
    pub price_earnings_ttm: Option<f64>,
    /// This represents the forecasted earnings per share for the next fiscal quarter
    pub earnings_per_share_forecast_next_fq: Option<f64>,
    /// This is the basic earnings per share (EPS) calculated for the trailing twelve months (TTM).
    /// Unlike diluted EPS, basic EPS doesn’t account for the impact of convertible securities
    /// (like stock options or convertible bonds) and is a straightforward measure of net income divided by the total outstanding shares over the last 12 months.
    pub earnings_per_share_basic_ttm: Option<f64>,
    /// Forecasted earnings per share (EPS) for the next fiscal quarter
    pub earnings_per_share_fq: Option<f64>,
    /// This is the total number of outstanding shares of a company's stock, typically calculated by adding up all the shares owned by shareholders,
    /// including restricted shares and shares held by institutional investors.
    pub total_shares_outstanding_calculated: Option<f64>,
    pub total_revenue: Option<f64>,
    /// This stands for market capitalization (calculated), which is the total market value of a company's outstanding shares.
    /// It’s found by multiplying the total shares outstanding by the current stock price, providing a measure of the company’s overall value in the market.
    pub market_cap_calc: Option<f64>,
    /// This is basic market capitalization of a company. This figure gives a snapshot of the company's total market value based on its current stock price and the number of shares available to public investors
    pub market_cap_basic: Option<f64>,
    /// This represents the dividends per share (DPS) for the primary common stock issue for the fiscal year (FY).
    /// It shows the amount of dividends paid to each share of common stock over the past fiscal year.
    pub dps_common_stock_prim_issue_fy: Option<f64>,
    pub dividends_yield: Option<f64>,
    /// Represents a stock's beta over the past year. Beta measures the volatility or risk of a stock relative to the overall market.
    pub beta_1_year: Option<f64>,
    pub volume: Option<f64>,
    pub average_volume: Option<f64>,
    pub price_52_week_low: Option<f64>,
    pub price_52_week_high: Option<f64>,
    pub all_time_low: Option<f64>,
    pub all_time_high: Option<f64>,
    pub prev_close_price: Option<f64>,
    #[serde(alias = "open_price")]
    pub open: f64,
    #[serde(alias = "high_price")]
    pub high: f64,
    #[serde(alias = "low_price")]
    pub low: f64,
    pub regular_close: Option<f64>,
    #[serde(rename = "ch")]
    pub change: f64,
    #[serde(rename = "chp")]
    pub change_percent: f64,
    pub timezone: String,
    #[serde(
        deserialize_with = "deserialize_timestamp",
        serialize_with = "ts_seconds_option::serialize",
        skip_serializing_if = "Option::is_none"
    )]
    #[serde(default)]
    pub earnings_release_date: Option<DateTime<Utc>>,
    #[serde(
        deserialize_with = "deserialize_timestamp",
        serialize_with = "ts_seconds_option::serialize",
        skip_serializing_if = "Option::is_none"
    )]
    #[serde(default)]
    pub earnings_release_next_date: Option<DateTime<Utc>>,
    #[serde(
        deserialize_with = "deserialize_timestamp",
        serialize_with = "ts_seconds_option::serialize",
        skip_serializing_if = "Option::is_none"
    )]
    #[serde(default)]
    pub open_time: Option<DateTime<Utc>>,
    #[serde(
        deserialize_with = "deserialize_timestamp",
        serialize_with = "ts_seconds_option::serialize",
        skip_serializing_if = "Option::is_none"
    )]
    #[serde(default)]
    pub regular_close_time: Option<DateTime<Utc>>,
    pub country_code: Option<String>,
    #[serde(rename = "type")]
    pub instrument_type: String,
    #[serde(
        deserialize_with = "deserialize_holiday_dates",
        serialize_with = "serialize_holiday_dates"
    )]
    #[serde(default)]
    pub session_holidays: Vec<NaiveDate>,
    #[serde(alias = "source2")]
    pub source: Source,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, TypedBuilder)]
pub struct TickerSymbol {
    symbol: String,
    currency: Currency,
}

impl TickerSymbol {
    #[must_use]
    pub fn get_symbol(&self) -> &str {
        &self.symbol
    }

    #[must_use]
    pub fn get_currency(&self) -> &Currency {
        &self.currency
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, TypedBuilder)]
pub struct Ohlc {
    open: f64,
    high: f64,
    low: f64,
    close: f64,
    volume: f64,
    timestamp: u64,
}

impl Ohlc {
    #[must_use]
    pub fn get_open(&self) -> f64 {
        self.open
    }

    #[must_use]
    pub fn get_high(&self) -> f64 {
        self.high
    }

    #[must_use]
    pub fn get_low(&self) -> f64 {
        self.low
    }

    #[must_use]
    pub fn get_close(&self) -> f64 {
        self.close
    }

    #[must_use]
    pub fn get_volume(&self) -> f64 {
        self.volume
    }

    #[must_use]
    pub fn get_timestamp(&self) -> u64 {
        self.timestamp
    }
}

/// One earnings report, from the study behind the earnings markers on
/// TradingView's charts.
///
/// A report that hasn't been released yet has estimates but no reported
/// values, so the last entry of a symbol's history is usually its next
/// report.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Earnings {
    release_date: u64,
    fiscal_period_end: u64,
    eps: Option<f64>,
    eps_estimate: Option<f64>,
    eps_gaap: Option<f64>,
    revenue: Option<f64>,
    revenue_estimate: Option<f64>,
}

impl Earnings {
    /// Day of the release, as epoch seconds at midnight UTC. It doesn't say
    /// whether the report came before, during or after trading hours.
    #[must_use]
    pub fn get_release_date(&self) -> u64 {
        self.release_date
    }

    /// End of the fiscal period the report covers, in epoch seconds.
    #[must_use]
    pub fn get_fiscal_period_end(&self) -> u64 {
        self.fiscal_period_end
    }

    /// Earnings per share as reported, on the same basis as the estimate
    /// (usually adjusted for one-off items). `None` until released.
    #[must_use]
    pub fn get_eps(&self) -> Option<f64> {
        self.eps
    }

    #[must_use]
    pub fn get_eps_estimate(&self) -> Option<f64> {
        self.eps_estimate
    }

    /// Earnings per share from net income (GAAP), which includes one-off
    /// items. It can differ a lot from [`Self::get_eps`], e.g. 0.97 against
    /// 1.64 for AAPL's report of 2024-10-31.
    #[must_use]
    pub fn get_eps_gaap(&self) -> Option<f64> {
        self.eps_gaap
    }

    /// Revenue for the period, in millions of the reporting currency.
    #[must_use]
    pub fn get_revenue(&self) -> Option<f64> {
        self.revenue
    }

    /// Revenue estimate, in millions of the reporting currency.
    #[must_use]
    pub fn get_revenue_estimate(&self) -> Option<f64> {
        self.revenue_estimate
    }

    /// Whether the report has been released, i.e. has a reported EPS or
    /// revenue.
    #[must_use]
    pub fn is_released(&self) -> bool {
        self.eps.is_some() || self.eps_gaap.is_some() || self.revenue.is_some()
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "UPPERCASE")]
pub enum Currency {
    Eur,
    Usd,
    Sek,
}

impl str::FromStr for Currency {
    type Err = TradingViewError;

    /// Parse a currency code in upper or lower case, such as `USD` or `usd`.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "EUR" | "eur" => Ok(Currency::Eur),
            "USD" | "usd" => Ok(Currency::Usd),
            "SEK" | "sek" => Ok(Currency::Sek),
            _ => Err(TradingViewError::UnknownCurrency(s.to_string())),
        }
    }
}

impl TryFrom<&str> for Currency {
    type Error = TradingViewError;

    fn try_from(s: &str) -> Result<Self, Self::Error> {
        s.parse()
    }
}

#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
pub enum Timeframe {
    OneMinute,
    TwoMinutes,
    ThreeMinutes,
    FiveMinutes,
    TenMinutes,
    FifteenMinutes,
    ThirtyMinutes,
    FortyFiveMinutes,
    OneHour,
    TwoHours,
    ThreeHours,
    FourHours,
    OneDay,
    OneWeek,
    OneMonth,
}

impl fmt::Display for Timeframe {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let timeframe = match self {
            Timeframe::OneMinute => "1",
            Timeframe::TwoMinutes => "2",
            Timeframe::ThreeMinutes => "3",
            Timeframe::FiveMinutes => "5",
            Timeframe::TenMinutes => "10",
            Timeframe::FifteenMinutes => "15",
            Timeframe::ThirtyMinutes => "30",
            Timeframe::FortyFiveMinutes => "45",
            Timeframe::OneHour => "60",
            Timeframe::TwoHours => "120",
            Timeframe::ThreeHours => "180",
            Timeframe::FourHours => "240",
            Timeframe::OneDay => "1D",
            Timeframe::OneWeek => "1W",
            Timeframe::OneMonth => "1M",
        };

        write!(f, "{timeframe}")
    }
}

impl fmt::Display for Currency {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let currency = match self {
            Currency::Eur => "EUR",
            Currency::Usd => "USD",
            Currency::Sek => "SEK",
        };

        write!(f, "{currency}")
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq, Default)]
pub struct Following {
    pubscript_updates: u32,
}

/// The signed-in user.
///
/// Only `auth_token` and `is_pro` affect how the library connects, so only
/// they are required. The other fields are profile information, which
/// TradingView has dropped from the sign-in response before (`reputation`),
/// so they default when missing instead of failing the login.
///
/// Its `Debug` output hides the auth token, session cookie and signature,
/// and the session hash and private channel, so a logged user can't be
/// used to take over the account.
#[derive(Clone, Deserialize, Serialize, Default)]
pub struct User {
    #[serde(default)]
    id: u32,
    #[serde(default)]
    username: String,
    #[serde(default)]
    reputation: f64,
    following: Option<u32>,
    followers: Option<u32>,
    is_pro: bool,
    #[serde(default)]
    session_hash: String,
    #[serde(default)]
    private_channel: String,
    auth_token: String,

    #[serde(default, deserialize_with = "deserialize_datetime")]
    date_joined: DateTime<Utc>,
    active_broker: Option<String>,

    session: Option<String>,
    signature: Option<String>,
}

/// Stands in for a secret in `Debug` output. An empty value stays empty, so
/// the output still shows whether it is set.
fn hidden(secret: &str) -> &'static str {
    if secret.is_empty() {
        ""
    } else {
        "<hidden>"
    }
}

impl fmt::Debug for User {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("User")
            .field("id", &self.id)
            .field("username", &self.username)
            .field("reputation", &self.reputation)
            .field("following", &self.following)
            .field("followers", &self.followers)
            .field("is_pro", &self.is_pro)
            .field("session_hash", &hidden(&self.session_hash))
            .field("private_channel", &hidden(&self.private_channel))
            .field("auth_token", &hidden(&self.auth_token))
            .field("date_joined", &self.date_joined)
            .field("active_broker", &self.active_broker)
            .field("session", &self.session.as_deref().map(hidden))
            .field("signature", &self.signature.as_deref().map(hidden))
            .finish()
    }
}

impl User {
    /// Build a session user from a raw `auth_token` (session reuse).
    ///
    /// Lets callers skip the interactive username/password login when they
    /// already hold a valid token, e.g. captured from a logged-in browser
    /// session. All other fields are left at defaults, which routes the
    /// socket to the standard `data.tradingview.com` host.
    pub fn from_auth_token(auth_token: impl Into<String>) -> Self {
        Self {
            auth_token: auth_token.into(),
            ..Default::default()
        }
    }

    /// A visitor who isn't logged in, the way TradingView's own charts
    /// connect without an account. Give it to [`TradingView::provide_user`]
    /// to use the data calls without logging in.
    ///
    /// A visitor's quotes are delayed on many exchanges, such as 10 minutes
    /// for CME futures and 15 for most stock exchanges outside the US, which
    /// [`TradingViewLastPrice::is_real_time`] tells you. Intraday history is
    /// also shorter, about 6,000 to 7,500 one-minute bars. Daily history is
    /// complete.
    #[must_use]
    pub fn anonymous() -> Self {
        Self::from_auth_token(websocket::ANONYMOUS_AUTH_TOKEN)
    }

    #[must_use]
    pub fn get_id(&self) -> u32 {
        self.id
    }

    #[must_use]
    pub fn get_username(&self) -> &str {
        &self.username
    }

    #[must_use]
    pub fn get_reputation(&self) -> f64 {
        self.reputation
    }

    #[must_use]
    pub fn get_following(&self) -> Option<u32> {
        self.following
    }

    #[must_use]
    pub fn get_followers(&self) -> Option<u32> {
        self.followers
    }

    #[must_use]
    pub fn is_pro(&self) -> bool {
        self.is_pro
    }

    #[must_use]
    pub fn get_session_hash(&self) -> &str {
        &self.session_hash
    }

    #[must_use]
    pub fn get_private_channel(&self) -> &str {
        &self.private_channel
    }

    #[must_use]
    pub fn get_auth_token(&self) -> &str {
        &self.auth_token
    }

    #[must_use]
    pub fn get_date_joined(&self) -> &DateTime<Utc> {
        &self.date_joined
    }

    #[must_use]
    pub fn get_active_broker(&self) -> Option<&str> {
        self.active_broker.as_deref()
    }

    #[must_use]
    pub fn get_session(&self) -> Option<&str> {
        self.session.as_deref()
    }

    #[must_use]
    pub fn get_signature(&self) -> Option<&str> {
        self.signature.as_deref()
    }
}

fn deserialize_datetime_string(date_str: &str) -> anyhow::Result<DateTime<Utc>> {
    let date_str = if date_str.ends_with('Z') {
        date_str.to_string()
    } else {
        format!("{date_str}Z")
    };

    Ok(DateTime::parse_from_rfc3339(&date_str).map(|d| d.with_timezone(&Utc))?)
}

fn deserialize_datetime<'de, D>(deserializer: D) -> Result<DateTime<Utc>, D::Error>
where
    D: Deserializer<'de>,
{
    let date_str = String::deserialize(deserializer)?;

    deserialize_datetime_string(&date_str).map_err(serde::de::Error::custom)
}

#[derive(Deserialize)]
struct UserResponse {
    user: User,
}

#[derive(Error, Debug)]
pub enum TradingViewError {
    #[error("Failed to authenticate user.")]
    AuthenticationFailed,

    #[error("Invalid username or password.")]
    InvalidCredentials,

    #[error("Recaptcha required.")]
    RecapchaRequired,

    #[error("Invalid two factor code.")]
    InvalidTwoFactorCode,

    #[error("Too many requests for two factor code.")]
    TwoFactorCodeTooManyRequests,

    #[error("Too many requests.")]
    TooManyRequests,

    #[error("Internal server error.")]
    InternalServerError,

    /// `historical_data` was asked for 0 bars. TradingView answers that
    /// with a `critical_error` and drops the whole connection.
    #[error("Range must be at least 1 bar.")]
    InvalidRange,

    #[error("Unknown currency: {0}")]
    UnknownCurrency(String),

    #[error("reqwest error")]
    ReqwestError(#[from] reqwest::Error),

    #[error(transparent)]
    ChronoParseError(#[from] chrono::ParseError),

    #[error("Raw error from Tradingview: {0}")]
    RawStringError(String),
}

#[derive(Debug, Deserialize, Serialize)]
pub struct TradingViewLastPrice {
    pub symbol: String,
    /// The currency the symbol was subscribed in, which is also the
    /// currency `price` is quoted in. Always set for
    /// [`TradingView::subscribe_to_symbols`].
    pub currency: Option<Currency>,
    pub price: f64,
    /// Time of the last trade in epoch seconds (TradingView's `lp_time`).
    /// `None` until TradingView has sent one for the symbol. For a closed
    /// market this is the session's last trade, not the time of the update.
    pub timestamp: Option<u64>,
    pub change: f64,
    pub change_percent: Option<f64>,
    /// The session's running volume, carried over from earlier updates
    /// that included it. 0 until one has.
    pub volume: f64,
    /// Whether the quotes are real-time or delayed (TradingView's
    /// `update_mode`). `None` until TradingView has sent it, which in
    /// practice is no later than the first price.
    #[serde(default)]
    pub update_mode: Option<UpdateMode>,
}

impl TradingViewLastPrice {
    #[must_use]
    pub fn get_symbol(&self) -> &str {
        &self.symbol
    }

    #[must_use]
    pub fn get_currency(&self) -> Option<&Currency> {
        self.currency.as_ref()
    }

    #[must_use]
    pub fn get_price(&self) -> f64 {
        self.price
    }

    #[must_use]
    pub fn get_timestamp(&self) -> Option<u64> {
        self.timestamp
    }

    #[must_use]
    pub fn get_change(&self) -> f64 {
        self.change
    }

    #[must_use]
    pub fn get_change_percent(&self) -> Option<f64> {
        self.change_percent
    }

    #[must_use]
    pub fn get_volume(&self) -> f64 {
        self.volume
    }

    #[must_use]
    pub fn get_update_mode(&self) -> Option<&UpdateMode> {
        self.update_mode.as_ref()
    }

    /// Whether TradingView says these quotes are real-time. False for
    /// delayed quotes and while the update mode is unknown, so a strategy
    /// can refuse to trade on anything else.
    #[must_use]
    pub fn is_real_time(&self) -> bool {
        self.update_mode == Some(UpdateMode::RealTime)
    }
}

/// How TradingView delivers a symbol's quotes, from its `update_mode`.
///
/// Quotes are delayed when the account lacks the exchange's real-time data,
/// such as a visitor (see [`User::anonymous`]) or an account without the
/// CME add-on for CME futures.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum UpdateMode {
    /// Real-time quotes (`streaming`).
    RealTime,
    /// Quotes delayed by this many seconds (`delayed_streaming_<seconds>`),
    /// such as 600 for CME futures and 900 for most stock exchanges outside
    /// the US.
    Delayed(u64),
    /// Any other mode, as TradingView sent it.
    Other(String),
}

impl UpdateMode {
    fn parse(update_mode: &str) -> Self {
        if update_mode == "streaming" {
            return Self::RealTime;
        }
        update_mode
            .strip_prefix("delayed_streaming_")
            .and_then(|seconds| seconds.parse().ok())
            .map_or_else(|| Self::Other(update_mode.to_string()), Self::Delayed)
    }

    /// How far behind the quotes are: zero when real-time, `None` for a
    /// mode this crate doesn't know.
    #[must_use]
    pub fn get_delay(&self) -> Option<Duration> {
        match self {
            Self::RealTime => Some(Duration::ZERO),
            Self::Delayed(seconds) => Some(Duration::from_secs(*seconds)),
            Self::Other(_) => None,
        }
    }
}

/// The base32 seed of an authenticator app's two factor codes. Its `Debug`
/// output hides the seed.
pub struct TotpSecret(pub String);

impl fmt::Debug for TotpSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("TotpSecret").field(&hidden(&self.0)).finish()
    }
}

/// A two factor code. Its `Debug` output hides the code.
pub struct TwoFactorCode(String);

impl fmt::Debug for TwoFactorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("TwoFactorCode")
            .field(&hidden(&self.0))
            .finish()
    }
}

pub struct TradingView {
    client_options: ClientOptions,
    user: Arc<Mutex<Option<User>>>,
}

#[derive(TypedBuilder)]
pub struct ClientOptions {
    #[builder(default)]
    server: Option<String>,
    #[builder(default)]
    user_agent: Option<String>,
}

impl TradingView {
    const SERVER_URL: &'static str = "https://www.tradingview.com";

    #[must_use]
    pub fn new(client_options: ClientOptions) -> Self {
        ensure_crypto_provider();
        TradingView {
            client_options,
            user: Arc::new(Mutex::new(None)),
        }
    }

    /// Log in with a username and password, and store the user on this
    /// instance for the data calls.
    ///
    /// # Errors
    ///
    /// Returns an error when the request fails, TradingView rejects the
    /// credentials ([`TradingViewError::InvalidCredentials`] or its own
    /// message), asks for a captcha ([`TradingViewError::RecapchaRequired`])
    /// or rate-limits the login ([`TradingViewError::TooManyRequests`]), or
    /// the account needs a two factor code and none was given or it failed.
    pub async fn login(
        &self,
        username: &str,
        password: &str,
        remember: bool,
        two_factor: Option<Either<TotpSecret, fn() -> String>>,
    ) -> anyhow::Result<User> {
        let server_url = self
            .client_options
            .server
            .as_deref()
            .unwrap_or(Self::SERVER_URL);

        let mut form = multipart::Form::new()
            .text("username", username.to_string())
            .text("password", password.to_string());

        if remember {
            form = form.text("remember", "on".to_string());
        }

        let client = reqwest::Client::new();
        let res = client
            .post(format!("{server_url}/accounts/signin/"))
            .header(
                "User-agent",
                self.client_options.user_agent.as_deref().unwrap_or(concat!(
                    env!("CARGO_PKG_NAME"),
                    " API ",
                    "/",
                    env!("CARGO_PKG_VERSION")
                )),
            )
            .header("Referer", format!("{server_url}/"))
            .multipart(form)
            .send()
            .await?;

        match res.status() {
            StatusCode::UNAUTHORIZED => Err(TradingViewError::InvalidCredentials.into()),
            StatusCode::INTERNAL_SERVER_ERROR => Err(TradingViewError::InternalServerError.into()),
            s if !s.is_success() => {
                let error_res: Value = res.json().await?;

                log::error!("Login errored with: {error_res}");

                Err(TradingViewError::AuthenticationFailed.into())
            }
            _ => {
                let cookies = res.cookies().collect::<Vec<_>>();

                let session = cookies
                    .iter()
                    .find(|c| c.name() == "sessionid")
                    .map_or_default(|cookie| cookie.value().to_string());

                let signature = cookies
                    .iter()
                    .find(|c| c.name() == "sessionid_sign")
                    .map_or_default(|cookie| cookie.value().to_string());

                let user_response: Value = res.json().await?;

                if let Some(error) = user_response.get("error") {
                    if error == "2FA_required" {
                        log::info!("2FA required...");

                        let user = User {
                            session: Some(session),
                            signature: Some(signature),
                            ..Default::default()
                        };

                        let code = match two_factor
                            .ok_or_else(|| anyhow::anyhow!("Two factor code required"))?
                        {
                            Either::Left(secret) => Either::Left(secret),
                            Either::Right(on_two_factor) => {
                                let code = on_two_factor();
                                Either::Right(TwoFactorCode(code))
                            }
                        };

                        return self.two_factor(&code, &user).await;
                    }

                    let error_code = user_response.get("code").and_then(|c| c.as_str());

                    if let Some(code) = error_code {
                        if code == "recaptcha_required" {
                            // TODO: Handle it in this library instead of just returning an error.
                            return Err(TradingViewError::RecapchaRequired.into());
                        }

                        if code == "rate_limit" {
                            return Err(TradingViewError::TooManyRequests.into());
                        }
                    }

                    return Err(TradingViewError::RawStringError(format!(
                        "{}{}",
                        error,
                        error_code.map_or_default(|c| format!("Error code: {c}"))
                    ))
                    .into());
                }

                self.get_user_from_cookie(&user_response, &session, &signature)
                    .await
            }
        }
    }

    async fn get_user_from_cookie(
        &self,
        res: &Value,
        session: &str,
        signature: &str,
    ) -> anyhow::Result<User> {
        let user_response: UserResponse = serde_json::from_value(res.clone())?;

        let mut user = user_response.user;

        user.session = Some(session.to_owned());
        user.signature = Some(signature.to_owned());

        self.user.lock().await.replace(user.clone());

        Ok(user)
    }

    /// Finish a login that needs a two factor code, from a TOTP secret or a
    /// code the user typed, and store the user on this instance.
    ///
    /// # Errors
    ///
    /// Returns an error when the request fails, the code can't be generated
    /// from the secret, or TradingView rejects the code
    /// ([`TradingViewError::InvalidTwoFactorCode`]) or rate-limits it
    /// ([`TradingViewError::TwoFactorCodeTooManyRequests`]).
    pub async fn two_factor(
        &self,
        code: &Either<TotpSecret, TwoFactorCode>,
        user: &User,
    ) -> anyhow::Result<User> {
        let server_url = self
            .client_options
            .server
            .as_deref()
            .unwrap_or(Self::SERVER_URL);

        let totp_code = match code {
            Either::Left(TotpSecret(secret)) => TOTPBuilder::new()
                .base32_key(secret)
                .finalize()?
                .generate()
                .clone(),
            Either::Right(TwoFactorCode(code)) => code.clone(),
        };

        let form = multipart::Form::new().text("code", totp_code.clone());

        let session = user
            .get_session()
            .ok_or(TradingViewError::InvalidCredentials)?;

        let signature = user
            .get_signature()
            .ok_or(TradingViewError::InvalidCredentials)?;

        let session_cookie = format!("sessionid={session};sessionid_sign={signature};");

        let cookies = [HeaderValue::from_str(&session_cookie)?];

        let mut headers = HeaderMap::new();
        headers.insert("Cookie", cookies[0].clone());
        headers.insert("Referer", HeaderValue::from_str(&format!("{server_url}/"))?);
        headers.insert(
            "User-agent",
            HeaderValue::from_str(self.client_options.user_agent.as_deref().unwrap_or(concat!(
                env!("CARGO_PKG_NAME"),
                " API ",
                "/",
                env!("CARGO_PKG_VERSION")
            )))?,
        );

        let client = reqwest::Client::new();
        let res = client
            .post(format!("{server_url}/accounts/two-factor/signin/totp/"))
            .headers(headers)
            .multipart(form)
            .send()
            .await?;

        match res.status() {
            StatusCode::UNAUTHORIZED => Err(TradingViewError::InvalidCredentials.into()),
            StatusCode::INTERNAL_SERVER_ERROR => Err(TradingViewError::InternalServerError.into()),
            StatusCode::TOO_MANY_REQUESTS => {
                let error_res: Value = res.json().await?;

                if let Some(error) = error_res.get("code") {
                    if error.as_str() == Some("2FA_too_many_requests") {
                        return Err(TradingViewError::TwoFactorCodeTooManyRequests.into());
                    }

                    return Err(TradingViewError::InvalidCredentials.into());
                }

                Err(TradingViewError::TooManyRequests.into())
            }
            s if !s.is_success() => {
                let error_res: Value = res.json().await?;

                log::error!("Two factor errored with: {error_res}");

                if let Some(error) = error_res.get("code") {
                    if error.as_str() == Some("2FA_invalid_credential") {
                        return Err(TradingViewError::InvalidTwoFactorCode.into());
                    }
                    return Err(TradingViewError::InvalidCredentials.into());
                }

                Err(TradingViewError::InvalidCredentials.into())
            }
            _ => {
                let cookies = res.cookies().collect::<Vec<_>>();
                let session_cookie = cookies
                    .iter()
                    .find(|c| c.name() == "sessionid")
                    .ok_or(TradingViewError::InvalidCredentials)?;
                let session = session_cookie.value().to_string();

                let sign_cookie = cookies
                    .iter()
                    .find(|c| c.name() == "sessionid_sign")
                    .ok_or(TradingViewError::InvalidCredentials)?;
                let signature = sign_cookie.value().to_string();

                let user_response: Value = res.json().await?;

                if let Some(error) = user_response.get("error") {
                    log::error!("Two factor errored with: {error}");

                    return Err(TradingViewError::InvalidCredentials.into());
                }

                self.get_user_from_cookie(&user_response, &session, &signature)
                    .await
            }
        }
    }

    pub async fn provide_user(&self, user: User) {
        self.user.lock().await.replace(user);
    }

    /// Get a handle to the shared user cell, for APIs that take
    /// `Arc<Mutex<Option<User>>>` directly (e.g. [`WebSocketClient::new`]).
    #[must_use]
    pub fn user_handle(&self) -> Arc<Mutex<Option<User>>> {
        Arc::clone(&self.user)
    }

    /// Fetch the user behind a session cookie, and store it on this instance.
    ///
    /// # Errors
    ///
    /// Returns an error when the request fails, the session isn't logged in
    /// ([`TradingViewError::AuthenticationFailed`]), or the response lacks one
    /// of the fields the user needs.
    pub async fn get_user(&self, session: &str, signature: &str) -> anyhow::Result<User> {
        let url = Url::parse(
            self.client_options
                .server
                .as_deref()
                .unwrap_or(Self::SERVER_URL),
        )?;

        let client = reqwest::Client::new();

        let session_cookie = format!("sessionid={session};sessionid_sign={signature};");

        let cookies = [HeaderValue::from_str(&session_cookie)?];

        let mut headers = HeaderMap::new();
        headers.insert("Cookie", cookies[0].clone());
        headers.insert(
            "User-Agent",
            HeaderValue::from_str(
                self.client_options
                    .user_agent
                    .as_deref()
                    .unwrap_or(DEFAULT_USER_AGENT),
            )?,
        );

        let response = client.get(url).headers(headers).send().await?;

        let response_body = response.text().await?;

        if response_body.contains("auth_token") {
            let body = response_body.as_str();
            let missing =
                |name: &str| anyhow::anyhow!("{name} not found when parsing user from token");

            let id = raw_json_field(body, "id")
                .and_then(|s| s.parse::<u32>().ok())
                .ok_or_else(|| missing("ID"))?;
            let username = string_json_field(body, "username")
                .ok_or_else(|| missing("Username"))?
                .to_string();
            let reputation = raw_json_field(body, "reputation")
                .and_then(|s| s.parse::<f64>().ok())
                .unwrap_or_default();
            let following = raw_json_field(body, "following")
                .and_then(|s| s.parse::<u32>().ok())
                .unwrap_or_default();
            let followers = raw_json_field(body, "followers")
                .and_then(|s| s.parse::<u32>().ok())
                .unwrap_or_default();
            let is_pro = raw_json_field(body, "is_pro")
                .and_then(|s| s.parse::<bool>().ok())
                .ok_or_else(|| missing("is_pro"))?;
            let session_hash = string_json_field(body, "session_hash")
                .ok_or_else(|| missing("session_hash"))?
                .to_string();
            let private_channel = string_json_field(body, "private_channel")
                .ok_or_else(|| missing("private_channel"))?
                .to_string();
            let auth_token = string_json_field(body, "auth_token")
                .ok_or_else(|| missing("auth_token"))?
                .to_string();
            let date_joined = string_json_field(body, "date_joined")
                .ok_or_else(|| missing("date_joined"))?
                .to_string();

            let user = User {
                id,
                username,
                session: Some(session.to_string()),
                signature: Some(signature.to_string()),
                reputation,
                following: Some(following),
                followers: Some(followers),
                is_pro,
                session_hash,
                private_channel,
                auth_token,
                date_joined: deserialize_datetime_string(&date_joined)?,
                active_broker: None,
            };

            // Persist the resolved user on this instance, mirroring
            // `get_user_from_cookie`, so subsequent socket/API calls
            // (`WebSocketClient::new`, `subscribe_to_symbols`, ...) see the
            // session instead of "User not logged in".
            self.user.lock().await.replace(user.clone());

            Ok(user)
        } else {
            Err(TradingViewError::AuthenticationFailed.into())
        }
    }

    /// Stream the last price of each symbol, reconnecting with backoff when
    /// the connection drops.
    ///
    /// # Errors
    ///
    /// Returns [`TradingViewError::AuthenticationFailed`] when nobody is logged
    /// in. Connection failures after that are retried inside the stream.
    pub async fn subscribe_to_symbols(
        &self,
        ticker_symbols: &[TickerSymbol],
    ) -> anyhow::Result<Box<dyn Stream<Item = TradingViewLastPrice> + Unpin + Send>> {
        if self.user.lock().await.is_none() {
            return Err(TradingViewError::AuthenticationFailed.into());
        }
        // Deduped once here so the warning isn't repeated on every reconnect.
        let ticker_symbols = websocket::dedupe_symbols(ticker_symbols, TickerSymbol::clone);
        let user = Arc::clone(&self.user);

        let stream = async_stream::stream! {
            let mut backoff = RECONNECT_INITIAL_BACKOFF;
            loop {
                if user.lock().await.is_none() {
                    log::error!("TradingView user logged out, stopping stream");
                    break;
                }
                let connect_start = tokio::time::Instant::now();
                let websocket = match WebSocketClient::new(Arc::clone(&user)).await {
                    Ok(client) => client,
                    Err(e) => {
                        log::error!("TradingView connect failed: {e}; retrying in {backoff:?}");
                        sleep(backoff).await;
                        backoff = (backoff * 2).min(RECONNECT_MAX_BACKOFF);
                        continue;
                    }
                };
                let mut inner = match websocket.subscribe(&ticker_symbols).await {
                    Ok(stream) => stream,
                    Err(e) => {
                        log::error!("TradingView subscribe failed: {e}; retrying in {backoff:?}");
                        sleep(backoff).await;
                        backoff = (backoff * 2).min(RECONNECT_MAX_BACKOFF);
                        continue;
                    }
                };
                // A new connection sends fresh snapshots, so start empty.
                let mut quotes = HashMap::new();
                while let Some(item) = inner.next().await {
                    match item {
                        Ok(packet) => {
                            if let Some(price) = parse_last_price(packet, &mut quotes) {
                                yield price;
                            }
                        }
                        Err(e) => {
                            log::warn!("TradingView websocket error: {e}");
                            break;
                        }
                    }
                }
                if connect_start.elapsed().as_secs() >= RECONNECT_STABLE_SECS {
                    backoff = RECONNECT_INITIAL_BACKOFF;
                }
                log::warn!("TradingView websocket dropped; reconnecting in {backoff:?}");
                sleep(backoff).await;
                backoff = (backoff * 2).min(RECONNECT_MAX_BACKOFF);
            }
        };

        Ok(Box::new(stream.boxed()))
    }

    /// Fetch the last `range` bars at `timeframe` for each symbol.
    ///
    /// All symbols share one WebSocket connection, so a batch costs a
    /// single handshake (TradingView rate-limits new connections). For
    /// different timeframes, group symbols by timeframe and call once per
    /// group rather than once per symbol.
    ///
    /// The outer error covers connecting and authenticating. Each symbol
    /// then gets its own result, so one bad ticker doesn't fail the batch.
    /// Bars are sorted by timestamp, oldest first.
    ///
    /// `range` must be at least 1 ([`TradingViewError::InvalidRange`]).
    /// This is checked before connecting. An empty `ticker_symbols` returns
    /// an empty map without connecting.
    ///
    /// # Errors
    ///
    /// Returns [`TradingViewError::InvalidRange`] for a `range` of 0, and an
    /// error when nobody is logged in or connecting or authenticating fails.
    /// Errors for a single symbol are in its map entry instead.
    pub async fn historical_data(
        &self,
        ticker_symbols: &[TickerSymbol],
        timeframe: Timeframe,
        range: u32,
    ) -> anyhow::Result<HashMap<TickerSymbol, anyhow::Result<Vec<Ohlc>>>> {
        if range == 0 {
            return Err(TradingViewError::InvalidRange.into());
        }
        if ticker_symbols.is_empty() {
            return Ok(HashMap::new());
        }

        WebSocketClient::new(self.user.clone())
            .await?
            .historical_data(ticker_symbols, timeframe, range)
            .await
    }

    /// Fetch the earnings history of each symbol, oldest report first.
    ///
    /// Comes from the study behind the earnings markers on TradingView's
    /// charts. History goes back decades for large US stocks (to 1994 for
    /// AAPL), and the last entry is usually the next, unreleased report.
    ///
    /// Like [`Self::historical_data`], all symbols share one WebSocket
    /// connection, the outer error covers connecting and authenticating, and
    /// each symbol gets its own result. An empty `ticker_symbols` returns an
    /// empty map without connecting.
    ///
    /// Works without logging in: TradingView shows visitors the same
    /// earnings history.
    ///
    /// # Errors
    ///
    /// Returns an error when connecting or authenticating fails. Errors for a
    /// single symbol are in its map entry instead.
    pub async fn earnings(
        &self,
        ticker_symbols: &[TickerSymbol],
    ) -> anyhow::Result<HashMap<TickerSymbol, anyhow::Result<Vec<Earnings>>>> {
        if ticker_symbols.is_empty() {
            return Ok(HashMap::new());
        }

        WebSocketClient::new_or_anonymous(self.user.clone())
            .await?
            .earnings(ticker_symbols)
            .await
    }

    /// Stream each symbol's instrument details, such as its exchange,
    /// currency and session times.
    ///
    /// # Errors
    ///
    /// Returns an error when nobody is logged in or connecting or sending the
    /// request fails.
    pub async fn fetch_instruments(
        &self,
        ticker_symbols: &[TickerSymbol],
    ) -> anyhow::Result<Box<dyn Stream<Item = anyhow::Result<Instrument>> + Unpin + Send + '_>>
    {
        let websocket = WebSocketClient::new(self.user.clone()).await?;
        let mut data = websocket.fetch_instruments(ticker_symbols).await?;

        // Set to track tickers that have already been yielded, to prevent not returning when we
        // have what we want.
        let mut yielded_tickers = HashSet::new();

        let target_tickers: HashSet<_> = ticker_symbols
            .iter()
            .map(|ticker| ticker.symbol.clone())
            .collect();

        let mut number_of_errors = 0;

        let instrument_stream = async_stream::stream! {
            while yielded_tickers.len() < target_tickers.len() {
                if let Some(Ok(tv_packet)) = data.next().await {
                    if tv_packet.packet_type == "qsd" {
                        for item in tv_packet.data.iter().flatten() {
                            if item
                                .as_object()
                                .and_then(|o| o.get("s"))
                                .and_then(|s| s.as_str())
                                .unwrap_or_default()
                                == "ok"
                            {
                                if let Some(ref data_vec) = tv_packet.data {
                                    // Extract the ticker symbol (field "n") from data_vec[0]
                                    if let Some(Value::String(ticker)) =
                                        data_vec.get(1).and_then(|d| d.get("n").cloned())
                                    {
                                        // Extract the main instrument data (field "v") from data_vec[1]
                                        if let Some(instrument_data) =
                                            data_vec.get(1).and_then(|d| d.get("v").cloned())
                                        {
                                            match serde_json::from_value::<Instrument>(instrument_data)
                                            {
                                                Ok(mut instrument) => {
                                                    // Manually set the ticker symbol after deserialization
                                                    instrument.ticker_symbol = ticker.clone();

                                                    // Only yield if we haven't yielded this ticker yet
                                                    if !yielded_tickers.contains(&ticker) {
                                                        yield Ok(instrument);

                                                        yielded_tickers.insert(ticker.clone());

                                                        // Exit if we've yielded all requested tickers
                                                        if yielded_tickers == target_tickers {
                                                            break;
                                                        }
                                                    }
                                                }
                                                Err(e) => {
                                                    log::debug!(
                                                        "Failed to deserialize instrument data: {e}"
                                                    );
                                                    number_of_errors += 1;

                                                    // Prevent websocket from getting stuck when
                                                    // trying to deserialize invalid data.
                                                    if number_of_errors > 20 {
                                                        yield Err(anyhow::anyhow!(
                                                            "Failed too many times. Giving up."
                                                        ));
                                                        break;
                                                    }
                                                }
                                            }
                                        }
                                    }
                                } else if let Some(Err(e)) = data.next().await {
                                    yield Err(e);
                                    break;
                                }
                            }
                        }
                    }
                }
            }
        };

        Ok(Box::new(Box::pin(instrument_stream)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Context;
    use httpmock::Method::POST;
    use httpmock::MockServer;
    use serde_json::json;

    #[tokio::test]
    async fn test_historical_data_rejects_zero_range() -> anyhow::Result<()> {
        let tv = TradingView::new(ClientOptions::builder().build());
        tv.provide_user(User::from_auth_token("token")).await;
        let tickers = [TickerSymbol::builder()
            .symbol("CME_MINI:NQ1!".to_string())
            .currency(Currency::Usd)
            .build()];

        let err = tv
            .historical_data(&tickers, Timeframe::FifteenMinutes, 0)
            .await
            .err()
            .context("a zero range should fail")?;

        assert!(matches!(
            err.downcast_ref::<TradingViewError>(),
            Some(TradingViewError::InvalidRange)
        ));
        Ok(())
    }

    #[tokio::test]
    async fn test_historical_data_empty_symbols() -> anyhow::Result<()> {
        // No user: proves we return before trying to connect.
        let tv = TradingView::new(ClientOptions::builder().build());

        let data = tv
            .historical_data(&[], Timeframe::FifteenMinutes, 10)
            .await?;

        assert!(data.is_empty());
        Ok(())
    }

    #[test]
    fn test_parse_timescale_update() {
        let packet = TradingViewPacket {
            packet_type: "timescale_update".to_string(),
            data: Some(vec![
                json!("cs_session"),
                json!({"$prices": {"node": "x", "s": [
                    {"i": 0, "v": [1_782_981_400.0, 1.0, 2.0, 0.5, 1.5, 100.0]},
                    {"i": 1, "v": [1_782_981_700.0, 1.5, 2.5, 1.0, 2.0, 200.0]},
                ]}}),
            ]),
        };

        let bars = parse_timescale_update(&packet);

        assert_eq!(bars.len(), 2);
        assert_eq!(bars[0].get_timestamp(), 1_782_981_400);
        assert_eq!(bars[0].get_open(), 1.0);
        assert_eq!(bars[0].get_high(), 2.0);
        assert_eq!(bars[0].get_low(), 0.5);
        assert_eq!(bars[0].get_close(), 1.5);
        assert_eq!(bars[0].get_volume(), 100.0);
        assert_eq!(bars[1].get_timestamp(), 1_782_981_700);
    }

    #[test]
    fn test_parse_timescale_update_without_prices() {
        let packet = TradingViewPacket {
            packet_type: "timescale_update".to_string(),
            data: Some(vec![json!("cs_session"), json!({"index": 1})]),
        };

        assert!(parse_timescale_update(&packet).is_empty());
    }

    #[test]
    fn test_parse_earnings() {
        // Rows as TradingView sent them for AAPL: a report from before the
        // loaded bars (negative index), a released report and the upcoming
        // one, where 1e100 marks the values not known yet.
        let packet = TradingViewPacket {
            packet_type: "timescale_update".to_string(),
            data: Some(vec![
                json!("cs_session"),
                json!({"st1": {"st": [
                    {"i": -1_000_127, "v": [759_542_400.0, 1e100, 1e100, 757_296_000.0,
                                            759_542_400_000.0, 1e100, 1e100, 1e100, 0.0]},
                    {"i": 1472, "v": [1_793_629_800.0, 2.0991, 1.989_362, 1_790_726_400.0,
                                      1_793_577_600_000.0, 2.1, 113_404.175_215, 114_477.0, 22.0]},
                    {"i": 1536, "v": [1_801_751_400.0, 1e100, 2.899_135, 1_798_675_200.0,
                                      1_801_699_200_000.0, 1e100, 156_172.601_67, 1e100, 10.0]},
                ]}}),
            ]),
        };

        let reports = parse_earnings(&packet, "st1");
        let indices: Vec<i64> = reports.iter().map(|(index, _)| *index).collect();
        assert_eq!(indices, [-1_000_127, 1472, 1536]);
        assert_eq!(reports[0].1.get_release_date(), 759_542_400);

        let released = &reports[1].1;
        assert_eq!(released.get_release_date(), 1_793_577_600);
        assert_eq!(released.get_fiscal_period_end(), 1_790_726_400);
        assert_eq!(released.get_eps(), Some(2.1));
        assert_eq!(released.get_eps_estimate(), Some(1.989_362));
        assert_eq!(released.get_eps_gaap(), Some(2.0991));
        assert_eq!(released.get_revenue(), Some(114_477.0));
        assert_eq!(released.get_revenue_estimate(), Some(113_404.175_215));
        assert!(released.is_released());

        let upcoming = &reports[2].1;
        assert_eq!(upcoming.get_release_date(), 1_801_699_200);
        assert_eq!(upcoming.get_eps(), None);
        assert_eq!(upcoming.get_eps_gaap(), None);
        assert_eq!(upcoming.get_revenue(), None);
        assert_eq!(upcoming.get_eps_estimate(), Some(2.899_135));
        assert!(!upcoming.is_released());
    }

    #[test]
    fn test_parse_earnings_ignores_other_studies_and_rows_without_a_date() {
        let packet = TradingViewPacket {
            packet_type: "du".to_string(),
            data: Some(vec![
                json!("cs_session"),
                json!({
                    "st2": {"st": [{"i": 1, "v": [1.0, 2.0, 3.0, 4.0, 5000.0]}]},
                    "st1": {"st": [{"i": 2, "v": [1.0, 2.0, 3.0, 4.0, 1e100]}]},
                    "$prices": {"s": [{"i": 3, "v": [1.0, 2.0, 3.0, 4.0, 5.0, 6.0]}]},
                }),
            ]),
        };

        assert_eq!(parse_earnings(&packet, "st1"), []);
        assert_eq!(parse_earnings(&packet, "st2").len(), 1);
        assert_eq!(parse_earnings(&packet, "st3"), []);
    }

    #[test]
    fn test_parse_last_price_plain_symbol() -> anyhow::Result<()> {
        let packet = TradingViewPacket {
            packet_type: "qsd".to_string(),
            data: Some(vec![
                json!("xs_session"),
                json!({"n": "CME_MINI:ES1!", "s": "ok",
                       "v": {"lp": 5000.25, "ch": 1.5, "chp": 0.03,
                             "lp_time": 1_782_981_440, "volume": 123.0}}),
            ]),
        };
        let price = parse_last_price(packet, &mut HashMap::new()).context("should parse")?;
        assert_eq!(price.symbol, "CME_MINI:ES1!");
        assert_eq!(price.currency, None);
        assert_eq!(price.price, 5000.25);
        assert_eq!(price.change, 1.5);
        assert_eq!(price.change_percent, Some(0.03));
        assert_eq!(price.timestamp, Some(1_782_981_440));
        assert_eq!(price.volume, 123.0);
        Ok(())
    }

    #[test]
    fn test_parse_last_price_update_mode() -> anyhow::Result<()> {
        // As seen live for a visitor: the mode can arrive before the first
        // price and is carried over to later updates.
        let key = "={\"currency-id\":\"USD\",\"symbol\":\"CME_MINI:NQ1!\"}";
        let mut quotes = HashMap::new();

        let mode_only = quote_packet(key, json!({"update_mode": "delayed_streaming_600"}));
        assert!(parse_last_price(mode_only, &mut quotes).is_none());

        let price = parse_last_price(
            quote_packet(key, json!({"lp": 25126.5, "ch": 1.0})),
            &mut quotes,
        )
        .context("should parse")?;
        assert_eq!(price.get_update_mode(), Some(&UpdateMode::Delayed(600)));
        assert!(!price.is_real_time());

        let price = parse_last_price(
            quote_packet(key, json!({"lp": 25127.0, "update_mode": "streaming"})),
            &mut quotes,
        )
        .context("should parse")?;
        assert!(price.is_real_time());
        Ok(())
    }

    #[test]
    fn test_parse_last_price_without_update_mode_is_not_real_time() -> anyhow::Result<()> {
        let price = parse_last_price(
            quote_packet("NASDAQ:AAPL", json!({"lp": 200.0, "ch": 1.0})),
            &mut HashMap::new(),
        )
        .context("should parse")?;
        assert_eq!(price.get_update_mode(), None);
        assert!(!price.is_real_time());
        Ok(())
    }

    #[test]
    fn test_update_mode_parse() {
        assert_eq!(UpdateMode::parse("streaming"), UpdateMode::RealTime);
        assert_eq!(
            UpdateMode::parse("delayed_streaming_900"),
            UpdateMode::Delayed(900)
        );
        assert_eq!(
            UpdateMode::parse("endofday"),
            UpdateMode::Other("endofday".to_string())
        );
        assert_eq!(
            UpdateMode::parse("delayed_streaming_x"),
            UpdateMode::Other("delayed_streaming_x".to_string())
        );

        assert_eq!(UpdateMode::RealTime.get_delay(), Some(Duration::ZERO));
        assert_eq!(
            UpdateMode::Delayed(600).get_delay(),
            Some(Duration::from_secs(600))
        );
        assert_eq!(UpdateMode::Other("endofday".to_string()).get_delay(), None);
    }

    #[test]
    fn test_debug_output_hides_secrets() {
        let user = User {
            username: "someone".to_string(),
            session_hash: "hash-secret".to_string(),
            private_channel: "channel-secret".to_string(),
            auth_token: "token-secret".to_string(),
            session: Some("session-secret".to_string()),
            signature: Some("signature-secret".to_string()),
            ..Default::default()
        };
        let debug = format!(
            "{user:?} {:?} {:?}",
            TotpSecret("seed-secret".to_string()),
            TwoFactorCode("123456".to_string())
        );

        assert!(debug.contains("someone"), "{debug}");
        for secret in [
            "hash-secret",
            "channel-secret",
            "token-secret",
            "session-secret",
            "signature-secret",
            "seed-secret",
            "123456",
        ] {
            assert!(!debug.contains(secret), "{secret} leaked: {debug}");
        }
    }

    #[test]
    fn test_user_anonymous() {
        let user = User::anonymous();
        assert_eq!(user.get_auth_token(), "unauthorized_user_token");
        assert!(!user.is_pro());
    }

    #[test]
    fn test_currency_from_str() {
        assert_eq!("USD".parse::<Currency>().ok(), Some(Currency::Usd));
        assert_eq!(Currency::try_from("sek").ok(), Some(Currency::Sek));
        assert!(matches!(
            "GBP".parse::<Currency>(),
            Err(TradingViewError::UnknownCurrency(code)) if code == "GBP"
        ));
    }

    #[test]
    fn test_whole_number() {
        let number = |value: Value| whole_number(Some(&value));
        assert_eq!(number(json!(1_797_431_400.0)), Some(1_797_431_400));
        assert_eq!(number(json!(1_797_431_400)), Some(1_797_431_400));
        assert_eq!(number(json!(0.0)), Some(0));
        assert_eq!(number(json!(1.5)), None);
        assert_eq!(number(json!(-1.0)), None);
        assert_eq!(number(json!(1e100)), None);
        assert_eq!(number(json!("1")), None);
        assert_eq!(whole_number(None), None);
    }

    #[test]
    fn test_json_field_helpers() {
        let body = r#"{"user":{"id":12345,"username":"someone","reputation":1.5,"is_pro":false,"session_hash":"abc","auth_token":"tok","date_joined":"2020-01-01T00:00:00"}}"#;
        assert_eq!(raw_json_field(body, "id"), Some("12345"));
        assert_eq!(raw_json_field(body, "reputation"), Some("1.5"));
        assert_eq!(raw_json_field(body, "is_pro"), Some("false"));
        assert_eq!(string_json_field(body, "username"), Some("someone"));
        assert_eq!(string_json_field(body, "auth_token"), Some("tok"));
        assert_eq!(
            string_json_field(body, "date_joined"),
            Some("2020-01-01T00:00:00")
        );
        assert_eq!(raw_json_field(body, "followers"), None);
        assert_eq!(string_json_field(body, "private_channel"), None);
    }

    fn quote_packet(key: &str, values: Value) -> TradingViewPacket {
        let mut entry = json!({"n": key, "s": "ok"});
        entry["v"] = values;
        TradingViewPacket {
            packet_type: "qsd".to_string(),
            data: Some(vec![json!("xs_session"), entry]),
        }
    }

    #[test]
    fn test_parse_last_price_closed_market_snapshot_keeps_trade_time() -> anyhow::Result<()> {
        // As seen live for CME_MINI:NQ1! on a weekend: the last trade time
        // arrives on its own, then a snapshot with the price but no lp_time.
        let key = "={\"currency-id\":\"USD\",\"symbol\":\"CME_MINI:NQ1!\"}";
        let mut quotes = HashMap::new();

        let time_only = quote_packet(
            key,
            json!({"lp_time": 1_795_211_940, "minute_loaded": true}),
        );
        assert!(parse_last_price(time_only, &mut quotes).is_none());

        let snapshot = quote_packet(
            key,
            json!({"lp": 25126.5, "ch": -1473.75, "volume": 1_360_288.0, "description": "NQ"}),
        );
        let price = parse_last_price(snapshot, &mut quotes).context("should parse")?;
        assert_eq!(price.price, 25126.5);
        assert_eq!(price.timestamp, Some(1_795_211_940));
        assert_eq!(price.volume, 1_360_288.0);
        Ok(())
    }

    #[test]
    fn test_parse_last_price_without_trade_time_has_none() -> anyhow::Result<()> {
        let snapshot = quote_packet("CME_MINI:NQ1!", json!({"lp": 25126.5, "ch": -1473.75}));
        let price = parse_last_price(snapshot, &mut HashMap::new()).context("should parse")?;
        assert_eq!(price.timestamp, None);
        Ok(())
    }

    #[test]
    fn test_parse_last_price_merges_partial_updates() -> anyhow::Result<()> {
        let key = "COINBASE:BTCUSD";
        let mut quotes = HashMap::new();

        let full = quote_packet(
            key,
            json!({"lp": 60505.0, "ch": 419.0, "lp_time": 1_795_379_252, "volume": 7206.0}),
        );
        parse_last_price(full, &mut quotes).context("should parse")?;

        // A new price within the same second carries no lp_time or volume.
        let price_only = quote_packet(key, json!({"lp": 60508.48, "ch": 422.48}));
        let price = parse_last_price(price_only, &mut quotes).context("should parse")?;
        assert_eq!(price.price, 60508.48);
        assert_eq!(price.timestamp, Some(1_795_379_252));
        assert_eq!(price.volume, 7206.0);

        // A trade at an unchanged price only moves lp_time and volume.
        let trade_only = quote_packet(key, json!({"lp_time": 1_795_379_255, "volume": 7207.0}));
        let price = parse_last_price(trade_only, &mut quotes).context("should parse")?;
        assert_eq!(price.price, 60508.48);
        assert_eq!(price.change, 422.48);
        assert_eq!(price.timestamp, Some(1_795_379_255));
        assert_eq!(price.volume, 7207.0);

        // Bid/ask changes aren't trades.
        let bid_ask = quote_packet(key, json!({"bid": 60500.0, "ask": 60510.0}));
        assert!(parse_last_price(bid_ask, &mut quotes).is_none());
        Ok(())
    }

    #[test]
    fn test_parse_last_price_keeps_currencies_apart() -> anyhow::Result<()> {
        let usd = "={\"currency-id\":\"USD\",\"symbol\":\"CME_MINI:NQ1!\"}";
        let eur = "={\"currency-id\":\"EUR\",\"symbol\":\"CME_MINI:NQ1!\"}";
        let mut quotes = HashMap::new();

        let usd_time = quote_packet(usd, json!({"lp_time": 1_795_211_940}));
        parse_last_price(usd_time, &mut quotes);

        let eur_snapshot = quote_packet(eur, json!({"lp": 21500.0, "ch": -1200.0}));
        let price = parse_last_price(eur_snapshot, &mut quotes).context("should parse")?;
        assert_eq!(price.currency, Some(Currency::Eur));
        assert_eq!(price.timestamp, None);
        Ok(())
    }

    #[test]
    fn test_parse_last_price_json_symbol_key() -> anyhow::Result<()> {
        let packet = TradingViewPacket {
            packet_type: "qdm".to_string(),
            data: Some(vec![
                json!("xs_session"),
                json!({"n": "={\"currency-id\":\"USD\",\"symbol\":\"COINBASE:BTCUSD\"}",
                       "s": "ok", "v": {"lp": 63012.5, "ch": -12.25}}),
            ]),
        };
        let price = parse_last_price(packet, &mut HashMap::new()).context("should parse")?;
        assert_eq!(price.symbol, "COINBASE:BTCUSD");
        assert_eq!(price.currency, Some(Currency::Usd));
        assert_eq!(price.volume, 0.0);
        Ok(())
    }

    #[test]
    fn test_parse_last_price_skips_non_quotes() {
        let completed = TradingViewPacket {
            packet_type: "quote_completed".to_string(),
            data: Some(vec![json!("xs_session"), json!("CME_MINI:ES1!")]),
        };
        assert!(parse_last_price(completed, &mut HashMap::new()).is_none());

        // A price without a known change yet.
        let no_change = TradingViewPacket {
            packet_type: "qsd".to_string(),
            data: Some(vec![
                json!("xs_session"),
                json!({"n": "CME_MINI:ES1!", "s": "ok", "v": {"lp": 5000.25}}),
            ]),
        };
        assert!(parse_last_price(no_change, &mut HashMap::new()).is_none());

        let errored = TradingViewPacket {
            packet_type: "qsd".to_string(),
            data: Some(vec![
                json!("xs_session"),
                json!({"n": "CME_MINI:ES1!", "s": "error", "v": {"lp": 5000.25, "ch": 1.0}}),
            ]),
        };
        assert!(parse_last_price(errored, &mut HashMap::new()).is_none());
    }

    #[test]
    fn test_parse_symbol_key_variants() {
        assert_eq!(parse_symbol_key("SP:SPX"), ("SP:SPX".to_string(), None));
        assert_eq!(
            parse_symbol_key("={\"currency-id\":\"SEK\",\"symbol\":\"OMXSTO:OMXS30\"}"),
            ("OMXSTO:OMXS30".to_string(), Some(Currency::Sek))
        );
        // A currency the enum doesn't know is dropped, not a panic.
        assert_eq!(
            parse_symbol_key("={\"currency-id\":\"JPY\",\"symbol\":\"TSE:7203\"}"),
            ("TSE:7203".to_string(), None)
        );
        assert_eq!(
            parse_symbol_key("={garbage"),
            ("{garbage".to_string(), None)
        );
    }

    #[tokio::test]
    async fn test_login_user() -> anyhow::Result<()> {
        let server = MockServer::start();

        server.mock(|when, then| {
            when.method(POST).path("/accounts/signin/");
            then.status(200)
                .header("Set-Cookie", "sessionid=abcd")
                .header("Set-Cookie", "sessionid_sign=efgh")
                .json_body(json!({
                    "user": {
                        "id": 123,
                        "username": "test",
                        "reputation": 5.0,
                        "following": 10,
                        "followers": 20,
                        "is_pro": true,
                        "session_hash": "ijkl",
                        "private_channel": "mnop",
                        "auth_token": "qrst",
                        "date_joined": "2023-06-01T00:00:00Z"
                    }
                }));
        });

        let tv = TradingView::new(
            ClientOptions::builder()
                .server(Some(server.url("")))
                .build(),
        );
        let user = tv.login("username", "password", false, None).await?;

        assert_eq!(user.id, 123);
        assert_eq!(user.username, "test");
        assert_eq!(user.reputation, 5.0);
        assert_eq!(user.following, Some(10));
        assert_eq!(user.signature, Some("efgh".to_string()));
        assert_eq!(user.session_hash, "ijkl");
        assert_eq!(user.private_channel, "mnop");
        assert_eq!(user.auth_token, "qrst");
        Ok(())
    }

    #[tokio::test]
    async fn test_login_user_without_profile_fields() -> anyhow::Result<()> {
        let server = MockServer::start();

        // TradingView stopped sending `reputation`, which failed every login.
        // Only the fields the library needs are present here.
        server.mock(|when, then| {
            when.method(POST).path("/accounts/signin/");
            then.status(200)
                .header("Set-Cookie", "sessionid=abcd")
                .header("Set-Cookie", "sessionid_sign=efgh")
                .json_body(json!({
                    "user": {
                        "is_pro": false,
                        "auth_token": "qrst"
                    }
                }));
        });

        let tv = TradingView::new(
            ClientOptions::builder()
                .server(Some(server.url("")))
                .build(),
        );
        let user = tv.login("username", "password", false, None).await?;

        assert_eq!(user.reputation, 0.0);
        assert!(!user.is_pro);
        assert_eq!(user.auth_token, "qrst");
        assert_eq!(user.session, Some("abcd".to_string()));
        Ok(())
    }

    #[tokio::test]
    async fn test_login_user_error() -> anyhow::Result<()> {
        let server = MockServer::start();

        // Simulate an incorrect username or password error
        server.mock(|when, then| {
            when.method(POST).path("/accounts/signin/");
            then.status(401) // Unauthorized
                .json_body(json!({
                    "error": "Invalid username or password."
                }));
        });

        let result = TradingView::new(
            ClientOptions::builder()
                .server(Some(server.url("")))
                .build(),
        )
        .login("wrong_username", "wrong_password", true, None)
        .await;
        assert!(result.is_err());

        let err = result.err().context("login should fail")?;
        assert_eq!(format!("{err}"), "Invalid username or password.");
        Ok(())
    }

    /// Mock a sign-in that asks for a two factor code.
    fn mock_two_factor_required(server: &MockServer) {
        server.mock(|when, then| {
            when.method(POST).path("/accounts/signin/");
            then.status(200)
                .header("Set-Cookie", "sessionid=abcd")
                .header("Set-Cookie", "sessionid_sign=efgh")
                .json_body(json!({ "error": "2FA_required" }));
        });
    }

    #[tokio::test]
    async fn test_login_without_two_factor_code_stores_no_user() -> anyhow::Result<()> {
        let server = MockServer::start();
        mock_two_factor_required(&server);

        let tv = TradingView::new(
            ClientOptions::builder()
                .server(Some(server.url("")))
                .build(),
        );
        let result = tv.login("username", "password", true, None).await;

        let err = result.err().context("login should fail without a code")?;
        assert_eq!(format!("{err}"), "Two factor code required");
        // A stored half-logged-in user would make later calls send an empty
        // auth token instead of falling back to the visitor token.
        assert!(tv.user_handle().lock().await.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn test_login_with_rejected_two_factor_code_stores_no_user() -> anyhow::Result<()> {
        fn wrong_code() -> String {
            "000000".to_string()
        }

        let server = MockServer::start();
        mock_two_factor_required(&server);
        server.mock(|when, then| {
            when.method(POST).path("/accounts/two-factor/signin/totp/");
            then.status(400)
                .json_body(json!({ "code": "2FA_invalid_credential" }));
        });

        let tv = TradingView::new(
            ClientOptions::builder()
                .server(Some(server.url("")))
                .build(),
        );
        let result = tv
            .login(
                "username",
                "password",
                true,
                Some(Either::Right(wrong_code)),
            )
            .await;

        let err = result
            .err()
            .context("login should fail with a wrong code")?;
        assert!(matches!(
            err.downcast_ref::<TradingViewError>(),
            Some(TradingViewError::InvalidTwoFactorCode)
        ));
        assert!(tv.user_handle().lock().await.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn test_login_user_missing_cookies() -> anyhow::Result<()> {
        // Create a mock server
        let server = MockServer::start();

        server.mock(|when, then| {
            when.method(POST).path("/accounts/signin/");
            then.status(200).json_body(json!({
                "user": {
                    "id": 123,
                    "username": "test",
                    "reputation": 5.0,
                    "following": 10,
                    "followers": 20,
                    "is_pro": true,
                    "session_hash": "ijkl",
                    "private_channel": "mnop",
                    "auth_token": "qrst",
                    "date_joined": "2023-06-01T00:00:00Z"
                }
            }));
        });

        // Make the login_user request
        let result = TradingView::new(
            ClientOptions::builder()
                .server(Some(server.url("")))
                .build(),
        )
        .login("username", "password", true, None)
        .await;

        // Missing cookies are tolerated: the user parses, session and
        // signature default to empty strings (socket auth uses auth_token).
        let user = result.context("login should succeed without cookies")?;
        assert_eq!(user.get_session(), Some(""));
        assert_eq!(user.get_signature(), Some(""));
        Ok(())
    }

    #[test]
    fn test_deserialize_datetime() -> anyhow::Result<()> {
        let json = r#"{
            "id": 123,
            "username": "test",
            "reputation": 5.0,
            "following": 10,
            "followers": 20,
            "is_pro": true,
            "session_hash": "ijkl",
            "private_channel": "mnop",
            "auth_token": "qrst",
            "date_joined": "2022-02-28T06:16:18.735255"
        }"#;

        let expected_datetime =
            DateTime::parse_from_rfc3339("2022-02-28T06:16:18.735255Z")?.with_timezone(&Utc);

        let user = serde_json::from_str::<User>(json)?;

        assert_eq!(user.date_joined, expected_datetime);
        Ok(())
    }
}
