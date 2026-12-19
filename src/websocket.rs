use anyhow::anyhow;
use either::Either;
use futures::lock::Mutex;
use futures::stream::SplitSink;
use futures::stream::SplitStream;
use futures::SinkExt;
use futures::Stream;
use futures::StreamExt;
use rand::RngExt;
use regex::Regex;
use reqwest::Url;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::hash::Hash;
use std::str;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpStream;
use tokio::time::{sleep, timeout_at, Instant};
use tokio_tungstenite::tungstenite;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::handshake::client::Request;
use tokio_tungstenite::tungstenite::http::{HeaderValue, StatusCode};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{connect_async, MaybeTlsStream, WebSocketStream};

use crate::TickerSymbol;
use crate::Timeframe;
use crate::{parse_earnings, parse_timescale_update, Earnings, Ohlc, TradingViewError, User};

/// Handshake attempts (including the first) before giving up on HTTP 429.
const CONNECT_MAX_ATTEMPTS: u32 = 5;
/// First delay after a 429 handshake, doubled on each further attempt.
const CONNECT_INITIAL_BACKOFF: Duration = Duration::from_secs(1);
/// Upper bound for a server-provided `Retry-After`.
const CONNECT_MAX_RETRY_AFTER: Duration = Duration::from_secs(60);
/// Chart sessions kept open at once on one socket by `historical_data` and
/// `earnings`.
const MAX_CONCURRENT_CHART_SESSIONS: usize = 10;
/// Fail outstanding chart sessions if the socket stays silent this long.
const CHART_SESSION_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
/// Fail one chart session that hasn't finished this long after it was
/// started. Heartbeats and other sessions' packets keep the socket from
/// going idle, so without this a session that never gets its completion or
/// error packet would hold up the batch forever.
const CHART_SESSION_TIMEOUT: Duration = Duration::from_secs(60);
/// TradingView's built-in study behind the earnings markers on its charts.
/// A wrong version fails each symbol with a `study_error`.
const EARNINGS_STUDY: &str = "Earnings@tv-basicstudies-148";
/// Id of the earnings study within its chart session. Its rows arrive keyed
/// by this id.
const EARNINGS_STUDY_ID: &str = "st1";
/// Daily bars requested under the earnings study. The study returns less
/// history when the series is very short (from 2002 instead of 1994 for
/// AAPL with 1 bar), and a few hundred bars returned all of it.
const EARNINGS_SERIES_RANGE: u32 = 300;
/// The token TradingView's own charts send for a visitor who isn't logged in.
pub(crate) const ANONYMOUS_AUTH_TOKEN: &str = "unauthorized_user_token";

type WsStream = WebSocketStream<MaybeTlsStream<TcpStream>>;

#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct TradingViewPacket {
    #[serde(rename = "m")]
    pub packet_type: String,
    #[serde(rename = "p")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Vec<Value>>,
}

fn generate_session_id(type_: &str) -> String {
    let mut rng = rand::rng();
    let characters: Vec<char> = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789"
        .chars()
        .collect();

    let mut session_id = String::new();

    for _ in 0..12 {
        let random_index = rng.random_range(0..characters.len());
        session_id.push(characters[random_index]);
    }

    format!("{type_}_{session_id}")
}

/// Drop repeated symbols by `key`, keeping the first occurrence of each.
///
/// TradingView answers a symbol added twice to one session with a
/// `critical_error` that closes the socket, so a single duplicate would
/// otherwise fail every symbol in the request (and loop forever in
/// `subscribe_to_symbols`, which reconnects with the same list).
pub(crate) fn dedupe_symbols<K: Eq + Hash>(
    ticker_symbols: &[TickerSymbol],
    key: impl Fn(&TickerSymbol) -> K,
) -> Vec<TickerSymbol> {
    let mut seen = HashSet::new();
    let mut unique = Vec::with_capacity(ticker_symbols.len());
    for symbol in ticker_symbols {
        if seen.insert(key(symbol)) {
            unique.push(symbol.clone());
        } else {
            log::warn!("Ignoring duplicate symbol in request: {symbol:?}");
        }
    }
    unique
}

/// Ids of the chart sessions in `in_flight` whose deadline is at or before
/// `now`.
fn expired_sessions<S>(
    in_flight: &HashMap<String, (TickerSymbol, Instant, S)>,
    now: Instant,
) -> Vec<String> {
    in_flight
        .iter()
        .filter(|(_, (_, deadline, _))| *deadline <= now)
        .map(|(chart_session, _)| chart_session.clone())
        .collect()
}

/// Fold the earnings study rows of `packet` into `reports`, keyed by row
/// index. Rows arrive in `timescale_update` and later `du` packets, and a
/// row sent again replaces the earlier copy, so updated values win.
fn collect_earnings(packet: &TradingViewPacket, reports: &mut BTreeMap<i64, Earnings>) {
    if packet.packet_type == "timescale_update" || packet.packet_type == "du" {
        reports.extend(parse_earnings(packet, EARNINGS_STUDY_ID));
    }
}

/// A symbol's earnings reports, oldest release first.
fn finish_earnings(reports: BTreeMap<i64, Earnings>) -> Vec<Earnings> {
    let mut reports: Vec<_> = reports.into_values().collect();
    reports.sort_by_key(Earnings::get_release_date);
    reports
}

/// `msg` as it may be logged: a `set_auth_token` frame carries the user's
/// auth token, so only its type is shown.
fn loggable(msg: &str) -> &str {
    if msg.contains(r#""m":"set_auth_token""#) {
        r#"{"m":"set_auth_token","p":["<hidden>"]}"#
    } else {
        msg
    }
}

fn parse_ws_packet(data: &str) -> anyhow::Result<Vec<Either<TradingViewPacket, i32>>> {
    log::debug!("Raw packet from websocket: {data}");

    let replace_regex = Regex::new(r"~h~")?;
    let split_regex = Regex::new(r"~m~\d+~m~")?;

    // Remove heartbeat messages
    let cleaned = replace_regex.replace_all(data, "");

    // Split the cleaned data into separate packets
    let packets = split_regex.split(&cleaned);

    let data: Vec<Either<TradingViewPacket, i32>> = packets
        .filter(|p| !p.is_empty())
        .filter_map(|p| {
            let clean_packet = if !p.contains(r#""m":"#) && p.contains(r#""p":["#) {
                format!(r#"{{"m":"m",{}}}"#, &p[1..p.len().saturating_sub(1)])
            } else if p.starts_with("={") {
                p.replacen("={", "{", 1)
            } else {
                p.to_string()
            };

            match serde_json::from_str::<TradingViewPacket>(&clean_packet) {
                Ok(mut packet) => {
                    // Post-process `n` field to remove leading `=` if present
                    if let Some(Value::String(n_value)) = packet
                        .data
                        .as_mut()
                        .and_then(|p| p.get_mut(1))
                        .and_then(|v| v.get_mut("n"))
                    {
                        if n_value.starts_with('=') {
                            // Remove the leading `=`
                            *n_value = n_value[1..].to_string();
                        }
                    }
                    Some(Either::Left(packet))
                }
                Err(json_err) => match clean_packet.parse::<i32>() {
                    Ok(number) => Some(Either::Right(number)),
                    Err(err) => {
                        log::debug!(
                            "Failed to parse packet as json or number: {clean_packet}, {json_err}, {err}"
                        );
                        None
                    }
                },
            }
        })
        .collect();

    Ok(data)
}

/// The packets that open a chart session with a `$prices` series of the last
/// `range` bars at `timeframe` for `symbol`.
fn series_packets(
    chart_session: &str,
    symbol: &TickerSymbol,
    timeframe: &str,
    range: u32,
) -> Vec<TradingViewPacket> {
    let symbol_key = format!(
        "={}",
        serde_json::json!({ "symbol": symbol.symbol, "adjustment": "splits", "currency-id": symbol.currency, "session": "extended" })
    );

    vec![
        TradingViewPacket {
            packet_type: "chart_create_session".to_owned(),
            data: Some(vec![Value::String(chart_session.to_owned())]),
        },
        TradingViewPacket {
            packet_type: "resolve_symbol".to_owned(),
            data: Some(vec![
                Value::String(chart_session.to_owned()),
                Value::String("sds_sym_1".to_owned()),
                Value::String(symbol_key),
            ]),
        },
        TradingViewPacket {
            packet_type: "create_series".to_owned(),
            data: Some(vec![
                Value::String(chart_session.to_owned()),
                Value::String("$prices".to_owned()),
                Value::String("s1".to_owned()),
                Value::String("sds_sym_1".to_owned()),
                Value::String(timeframe.to_owned()),
                Value::Number(range.into()),
            ]),
        },
    ]
}

pub fn format_ws_packet(packet: &Either<TradingViewPacket, &str>) -> String {
    let packet_string = match packet {
        Either::Left(packet) => {
            if let Ok(p) = serde_json::to_string(packet) {
                p
            } else {
                return String::new();
            }
        }
        Either::Right(packet) => packet.to_string(),
    };

    format!("~m~{}~m~{}", packet_string.len(), packet_string)
}

pub struct WebSocketClient {
    read_stream: SplitStream<WsStream>,
    write_stream: SplitSink<WsStream, Message>,
    session_id: String,
    user: Arc<Mutex<Option<User>>>,
}

impl WebSocketClient {
    /// Create a new instance of the `WebSocketClient` struct
    ///
    /// # Errors
    ///
    /// Returns an error when nobody is logged in, or when connecting fails,
    /// after retrying while TradingView answers with HTTP 429.
    pub async fn new(user: Arc<Mutex<Option<User>>>) -> anyhow::Result<Self> {
        let user = user
            .lock()
            .await
            .clone()
            .ok_or_else(|| anyhow!("User not logged in"))?;

        Self::open(Some(user)).await
    }

    /// Like [`Self::new`], but connects as a visitor when nobody is logged
    /// in. Only for data TradingView shows visitors unchanged, such as
    /// earnings: a visitor's prices are delayed.
    ///
    /// # Errors
    ///
    /// Returns an error when connecting fails, after retrying while
    /// TradingView answers with HTTP 429.
    pub async fn new_or_anonymous(user: Arc<Mutex<Option<User>>>) -> anyhow::Result<Self> {
        let user = user.lock().await.clone();

        Self::open(user).await
    }

    async fn open(user: Option<User>) -> anyhow::Result<Self> {
        crate::ensure_crypto_provider();
        let ws_stream = Self::connect(user.as_ref().is_some_and(|user| user.is_pro)).await?;

        let (write_stream, read_stream) = ws_stream.split();

        Ok(Self {
            read_stream,
            write_stream,
            session_id: generate_session_id("xs"),
            user: Arc::new(Mutex::new(user)),
        })
    }

    fn build_request(is_pro: bool) -> anyhow::Result<Request> {
        let mut request = Url::parse(&format!(
            "wss://{}.tradingview.com/socket.io/websocket?type=chart",
            // TODO: More types? Premium?
            if is_pro { "prodata" } else { "data" }
        ))?
        .into_client_request()?;

        let headers = request.headers_mut();
        headers.insert(
            "Origin",
            HeaderValue::from_static("https://www.tradingview.com"),
        );
        headers.insert("Pragma", HeaderValue::from_static("no-cache"));
        headers.insert(
            "User-Agent",
            HeaderValue::from_static(crate::DEFAULT_USER_AGENT),
        );
        headers.insert(
            "Connection",
            HeaderValue::from_static("keep-alive, Upgrade"),
        );

        Ok(request)
    }

    /// Open the socket, backing off and retrying when TradingView rejects
    /// the handshake with 429 (it rate-limits new connections per IP).
    async fn connect(is_pro: bool) -> anyhow::Result<WsStream> {
        let mut backoff = CONNECT_INITIAL_BACKOFF;
        let mut attempt = 1;
        loop {
            match connect_async(Self::build_request(is_pro)?).await {
                Ok((ws_stream, _)) => return Ok(ws_stream),
                Err(tungstenite::Error::Http(response))
                    if response.status() == StatusCode::TOO_MANY_REQUESTS
                        && attempt < CONNECT_MAX_ATTEMPTS =>
                {
                    let delay = response
                        .headers()
                        .get("Retry-After")
                        .and_then(|v| v.to_str().ok())
                        .and_then(|v| v.trim().parse::<u64>().ok())
                        .map_or(backoff, |secs| {
                            Duration::from_secs(secs).min(CONNECT_MAX_RETRY_AFTER)
                        });
                    log::warn!(
                        "TradingView websocket handshake rate limited (429); retrying in {delay:?} \
                         (attempt {attempt}/{CONNECT_MAX_ATTEMPTS})"
                    );
                    sleep(delay).await;
                    backoff *= 2;
                    attempt += 1;
                }
                Err(e) => return Err(e.into()),
            }
        }
    }

    /// Subscribe to a ticker symbol
    ///
    /// This function allows subscribing to real-time price updates.
    ///
    /// # Errors
    ///
    /// Returns an error when sending the subscription fails.
    pub async fn subscribe(
        mut self,
        ticker_symbols: &[TickerSymbol],
    ) -> anyhow::Result<Box<dyn Stream<Item = anyhow::Result<TradingViewPacket>> + Unpin + Send>>
    {
        self.send_auth_message().await?;

        self.send(&format_ws_packet(&Either::Left(TradingViewPacket {
            packet_type: "quote_create_session".to_owned(),
            data: Some(vec![Value::String(self.session_id.clone())]),
        })))
        .await?;

        for ticker_symbol in &dedupe_symbols(ticker_symbols, TickerSymbol::clone) {
            let symbol_key = format!(
                "={}",
                serde_json::json!({ "symbol": ticker_symbol.symbol, "currency-id": ticker_symbol.currency })
            );

            self.send(&format_ws_packet(&Either::Left(TradingViewPacket {
                packet_type: "quote_add_symbols".to_owned(),
                data: Some(vec![
                    Value::String(self.session_id.clone()),
                    Value::String(symbol_key),
                ]),
            })))
            .await?;
        }

        Ok(self.listen_to_incoming())
    }

    /// Fetch the last `range` bars at `timeframe` for every symbol over this
    /// one socket, one chart session per symbol, then close the socket.
    ///
    /// The outer error covers failures before any series is requested
    /// (e.g. auth). Afterwards each symbol gets its own result, so a bad
    /// ticker or a dropped connection doesn't discard what already arrived.
    ///
    /// # Errors
    ///
    /// Returns an error when authenticating fails. Errors after that are
    /// reported per symbol.
    pub async fn historical_data(
        mut self,
        ticker_symbols: &[TickerSymbol],
        timeframe: Timeframe,
        range: u32,
    ) -> anyhow::Result<HashMap<TickerSymbol, anyhow::Result<Vec<Ohlc>>>> {
        // A 0-bar series is a `critical_error` that kills every session on
        // the socket, so refuse it before sending anything.
        if range == 0 {
            return Err(TradingViewError::InvalidRange.into());
        }

        self.send_auth_message().await?;

        let timeframe = timeframe.to_string();
        let results = self
            .run_chart_sessions(
                "historical data",
                ticker_symbols,
                |chart_session, symbol| series_packets(chart_session, symbol, &timeframe, range),
                |packet, bars: &mut Vec<Ohlc>| {
                    if packet.packet_type == "timescale_update" {
                        bars.extend(parse_timescale_update(packet));
                    }
                },
                "series_completed",
                |mut bars| {
                    bars.sort_by_key(super::Ohlc::get_timestamp);
                    bars.dedup_by_key(|bar| bar.get_timestamp());
                    bars
                },
            )
            .await;

        self.close().await;

        Ok(results)
    }

    /// Fetch every symbol's earnings reports over this one socket, then close
    /// the socket.
    ///
    /// Each symbol gets a chart session with TradingView's built-in earnings
    /// study on a daily series. Errors are reported per symbol, as in
    /// [`Self::historical_data`].
    ///
    /// # Errors
    ///
    /// Returns an error when authenticating fails. Errors after that are
    /// reported per symbol.
    pub async fn earnings(
        mut self,
        ticker_symbols: &[TickerSymbol],
    ) -> anyhow::Result<HashMap<TickerSymbol, anyhow::Result<Vec<Earnings>>>> {
        self.send_auth_message().await?;

        let timeframe = Timeframe::OneDay.to_string();
        let results = self
            .run_chart_sessions(
                "earnings",
                ticker_symbols,
                |chart_session, symbol| {
                    let mut packets =
                        series_packets(chart_session, symbol, &timeframe, EARNINGS_SERIES_RANGE);
                    packets.push(TradingViewPacket {
                        packet_type: "create_study".to_owned(),
                        data: Some(vec![
                            Value::String(chart_session.to_owned()),
                            Value::String(EARNINGS_STUDY_ID.to_owned()),
                            Value::String(EARNINGS_STUDY_ID.to_owned()),
                            Value::String("$prices".to_owned()),
                            Value::String(EARNINGS_STUDY.to_owned()),
                            serde_json::json!({}),
                        ]),
                    });
                    packets
                },
                collect_earnings,
                "study_completed",
                finish_earnings,
            )
            .await;

        self.close().await;

        Ok(results)
    }

    /// Run one chart session per symbol on this socket, at most
    /// `MAX_CONCURRENT_CHART_SESSIONS` at a time, and collect a result for
    /// each symbol.
    ///
    /// `start` gives the packets that open a symbol's session. `collect`
    /// folds each packet of that session into its state, and the session is
    /// done when a `completed` packet arrives, at which point `finish` turns
    /// the state into the result. A `symbol_error`, `series_error` or
    /// `study_error` fails only that symbol, and so does a session still
    /// unfinished `CHART_SESSION_TIMEOUT` after it was started. A dropped or
    /// silent socket fails every symbol that hasn't finished.
    async fn run_chart_sessions<S: Default, R>(
        &mut self,
        what: &str,
        ticker_symbols: &[TickerSymbol],
        start: impl Fn(&str, &TickerSymbol) -> Vec<TradingViewPacket>,
        collect: impl Fn(&TradingViewPacket, &mut S),
        completed: &str,
        finish: impl Fn(S) -> R,
    ) -> HashMap<TickerSymbol, anyhow::Result<R>> {
        let mut queue: VecDeque<TickerSymbol> =
            dedupe_symbols(ticker_symbols, TickerSymbol::clone).into();
        // Chart session id -> symbol, its deadline and its state so far.
        let mut in_flight: HashMap<String, (TickerSymbol, Instant, S)> = HashMap::new();
        let mut results = HashMap::new();

        let failure = 'sessions: loop {
            self.fail_expired_sessions(what, &mut in_flight, &mut results)
                .await;

            while in_flight.len() < MAX_CONCURRENT_CHART_SESSIONS {
                let Some(symbol) = queue.pop_front() else {
                    break;
                };
                let chart_session = generate_session_id("cs");
                for packet in start(&chart_session, &symbol) {
                    if let Err(e) = self.send(&format_ws_packet(&Either::Left(packet))).await {
                        queue.push_front(symbol);
                        break 'sessions Some(format!("Failed to request {what}: {e}"));
                    }
                }
                in_flight.insert(
                    chart_session,
                    (symbol, Instant::now() + CHART_SESSION_TIMEOUT, S::default()),
                );
            }
            if in_flight.is_empty() {
                break None;
            }

            let session_deadline = in_flight.values().map(|(_, deadline, _)| *deadline).min();
            let text = match self.read_chart_text(what, session_deadline).await {
                Ok(Some(text)) => text,
                Ok(None) => continue,
                Err(reason) => break Some(reason),
            };

            let packets = match parse_ws_packet(&text) {
                Ok(packets) => packets,
                Err(e) => break Some(format!("Failed to parse WebSocket message: {e}")),
            };

            for packet in packets {
                let packet = match packet {
                    Either::Left(packet) => packet,
                    Either::Right(ping_number) => {
                        if let Err(e) = Self::ping(ping_number, &mut self.write_stream).await {
                            break 'sessions Some(format!("Failed to answer ping: {e}"));
                        }
                        continue;
                    }
                };

                if packet.packet_type == "protocol_error" || packet.packet_type == "critical_error"
                {
                    break 'sessions Some(format!("Critical error: {:?}", packet.data));
                }

                let Some(chart_session) = packet
                    .data
                    .as_ref()
                    .and_then(|data| data.first())
                    .and_then(|session| session.as_str())
                    .map(str::to_owned)
                else {
                    continue;
                };

                match packet.packet_type.as_str() {
                    "symbol_error" | "series_error" | "study_error" => {
                        if let Some((symbol, _, _)) = in_flight.remove(&chart_session) {
                            log::warn!("Request for {what} for {symbol:?} failed: {packet:?}");
                            results.insert(
                                symbol,
                                Err(anyhow!("{}: {:?}", packet.packet_type, packet.data)),
                            );
                            self.end_chart_session(&chart_session).await;
                        }
                    }
                    packet_type if packet_type == completed => {
                        if let Some((symbol, _, state)) = in_flight.remove(&chart_session) {
                            results.insert(symbol, Ok(finish(state)));
                            self.end_chart_session(&chart_session).await;
                        }
                    }
                    _ => {
                        if let Some((_, _, state)) = in_flight.get_mut(&chart_session) {
                            collect(&packet, state);
                        }
                    }
                }
            }
        };

        if let Some(reason) = failure {
            log::error!("Request for {what} aborted: {reason}");
            for symbol in in_flight
                .into_values()
                .map(|(symbol, _, _)| symbol)
                .chain(queue)
            {
                results.insert(symbol, Err(anyhow!("{reason}")));
            }
        }

        results
    }

    /// Fail every session in `in_flight` that is past its deadline, and
    /// end it on the server.
    async fn fail_expired_sessions<S, R>(
        &mut self,
        what: &str,
        in_flight: &mut HashMap<String, (TickerSymbol, Instant, S)>,
        results: &mut HashMap<TickerSymbol, anyhow::Result<R>>,
    ) {
        for chart_session in expired_sessions(in_flight, Instant::now()) {
            if let Some((symbol, _, _)) = in_flight.remove(&chart_session) {
                log::warn!(
                    "Request for {what} for {symbol:?} timed out after {CHART_SESSION_TIMEOUT:?}"
                );
                results.insert(
                    symbol,
                    Err(anyhow!(
                        "Timed out after {CHART_SESSION_TIMEOUT:?} waiting for {what}"
                    )),
                );
                self.end_chart_session(&chart_session).await;
            }
        }
    }

    /// Read the next text frame for `run_chart_sessions`. Gives up at
    /// `session_deadline`, or when the socket stays silent for
    /// `CHART_SESSION_IDLE_TIMEOUT`, whichever comes first.
    ///
    /// `Ok(None)` means there is nothing to handle: a frame that isn't text,
    /// or a session deadline that passed. `Err` gives the reason the socket
    /// can't be used any more, which fails every unfinished session.
    async fn read_chart_text(
        &mut self,
        what: &str,
        session_deadline: Option<Instant>,
    ) -> Result<Option<tungstenite::Utf8Bytes>, String> {
        let idle_deadline = Instant::now() + CHART_SESSION_IDLE_TIMEOUT;
        let read_deadline = session_deadline.map_or(idle_deadline, |d| d.min(idle_deadline));

        match timeout_at(read_deadline, self.read_stream.next()).await {
            Ok(Some(Ok(Message::Text(text)))) => Ok(Some(text)),
            Ok(Some(Ok(Message::Close(reason)))) => {
                Err(format!("WebSocket closed by server: {reason:?}"))
            }
            Ok(Some(Ok(_))) => Ok(None),
            Ok(Some(Err(e))) => Err(format!("Error reading WebSocket message: {e}")),
            Ok(None) => Err("WebSocket stream ended".to_owned()),
            Err(_) if read_deadline < idle_deadline => Ok(None),
            Err(_) => Err(format!(
                "Timed out after {CHART_SESSION_IDLE_TIMEOUT:?} waiting for {what}"
            )),
        }
    }

    /// Close the socket once a batch is done. A failure only means the
    /// server already dropped it.
    async fn close(&mut self) {
        if let Err(e) = self.write_stream.close().await {
            log::debug!("Failed to close the WebSocket: {e}");
        }
    }

    /// Delete a finished chart session. Its result is already collected, so
    /// a failure is only logged, and the socket's next read reports a dead
    /// connection.
    async fn end_chart_session(&mut self, chart_session: &str) {
        if let Err(e) = self.delete_chart_session(chart_session).await {
            log::debug!("Failed to delete chart session {chart_session}: {e}");
        }
    }

    async fn delete_chart_session(&mut self, chart_session: &str) -> anyhow::Result<()> {
        self.send(&format_ws_packet(&Either::Left(TradingViewPacket {
            packet_type: "chart_delete_session".to_owned(),
            data: Some(vec![Value::String(chart_session.to_owned())]),
        })))
        .await
    }

    /// Request each symbol's instrument details and stream the socket's
    /// packets.
    ///
    /// # Errors
    ///
    /// Returns an error when sending the request fails.
    pub async fn fetch_instruments(
        mut self,
        ticker_symbols: &[TickerSymbol],
    ) -> anyhow::Result<Box<dyn Stream<Item = anyhow::Result<TradingViewPacket>> + Unpin + Send>>
    {
        self.send_auth_message().await?;

        self.send(&format_ws_packet(&Either::Left(TradingViewPacket {
            packet_type: "quote_create_session".to_owned(),
            data: Some(vec![Value::String(self.session_id.clone())]),
        })))
        .await?;

        let mut data = vec![Value::String(self.session_id.clone())];

        // Only the plain symbol is sent here, so the same symbol in two
        // currencies is still a duplicate.
        for ticker in dedupe_symbols(ticker_symbols, |ticker| ticker.symbol.clone()) {
            data.push(Value::String(ticker.symbol));
        }

        let tv_packet = TradingViewPacket {
            packet_type: "quote_add_symbols".to_owned(),
            data: Some(data),
        };

        self.send(&format_ws_packet(&Either::Left(tv_packet)))
            .await?;

        Ok(self.listen_to_incoming())
    }

    /// Turn the socket into a stream of its packets, answering
    /// TradingView's pings along the way. The stream ends after its first
    /// error, such as the server closing the connection.
    pub fn listen_to_incoming(
        self,
    ) -> Box<dyn Stream<Item = anyhow::Result<TradingViewPacket>> + Unpin + Send> {
        let Self {
            mut read_stream,
            write_stream,
            ..
        } = self;

        let write_stream = Arc::new(Mutex::new(write_stream));

        let data_stream = async_stream::stream! {
            loop {
                match read_stream.next().await {
                    Some(Ok(Message::Text(text))) => {
                        let mut write_stream = write_stream.lock().await;

                        match Self::handle_ws_package(&text, &mut write_stream).await {
                            Ok(packets) => {
                                for packet in packets {
                                    log::debug!("Received packet: {packet:?}");
                                    yield Ok(packet);
                                }
                            },
                            Err(e) => {
                                log::error!("Error handling WebSocket package: {e}");
                                yield Err(e);
                                break;
                            }
                        }
                    }
                    Some(Ok(Message::Close(reason))) => {
                        log::error!("WebSocket connection closed by server: {reason:?}");
                        yield Err(anyhow!("WebSocket connection closed by server"));
                        break;
                    }
                    Some(Ok(_)) => {
                        log::warn!("Received unhandled WebSocket message type");
                    }
                    Some(Err(e)) => {
                        log::error!("Error reading WebSocket message: {e}");
                        yield Err(anyhow!("Error reading WebSocket message"));
                        break;
                    }
                    None => {
                        log::warn!("WebSocket stream ended; caller must reconnect");
                        yield Err(anyhow!("WebSocket stream ended"));
                        break;
                    }
                }
            }
        };

        Box::new(data_stream.boxed())
    }

    async fn send_auth_message(&mut self) -> anyhow::Result<()> {
        let packet = TradingViewPacket {
            packet_type: "set_auth_token".to_owned(),
            data: Some(vec![Value::String(
                self.user
                    .lock()
                    .await
                    .clone()
                    .map_or_else(|| ANONYMOUS_AUTH_TOKEN.to_owned(), |user| user.auth_token),
            )]),
        };
        let msg = format_ws_packet(&Either::Left(packet));

        self.send(&msg).await
    }

    async fn send(&mut self, msg: &str) -> anyhow::Result<()> {
        log::debug!("Sending message to websocket: {}", loggable(msg));

        let msg = Message::Text(msg.into());

        self.write_stream
            .send(msg)
            .await
            .map_err(std::convert::Into::into)
    }

    async fn ping(
        ping_number: i32,
        write_stream: &mut SplitSink<WsStream, Message>,
    ) -> anyhow::Result<()> {
        let ping_message = format!("~h~{ping_number}");
        let packet_string = format_ws_packet(&Either::Right(&ping_message));

        log::debug!("Sending ping: {packet_string:?}");

        let msg = Message::Text(packet_string.into());

        write_stream
            .send(msg)
            .await
            .map_err(std::convert::Into::into)
    }

    async fn handle_ws_package(
        data: &str,
        write_stream: &mut SplitSink<WsStream, Message>,
    ) -> anyhow::Result<Vec<TradingViewPacket>> {
        let packets = parse_ws_packet(data)?;

        let mut processed_packets = Vec::new();

        for packet in packets {
            match packet {
                Either::Left(mut tv_packet) => {
                    if tv_packet.packet_type == "protocol_error"
                        || tv_packet.packet_type == "critical_error"
                    {
                        let p = tv_packet.data.take().unwrap_or_default();

                        log::error!("Critical error: {p:?}. Closing websocket connection...");

                        if let Err(e) = write_stream.close().await {
                            log::debug!("Failed to close the WebSocket: {e}");
                        }

                        return Err(anyhow::anyhow!(format!(
                            "Critical error: {p:?}. Closing websocket connection..."
                        )));
                    }

                    if let Some(data) = &tv_packet.data {
                        if let Some(Value::Object(obj)) = data.get(1) {
                            if let Some(Value::String(s)) = obj.get("s") {
                                if s == "error" {
                                    log::error!("Error in packet: {tv_packet:?}");

                                    return Err(anyhow::anyhow!("Error in packet: {tv_packet:?}"));
                                }
                            }
                        }
                    } else {
                        log::warn!("Packet missing expected data field: {tv_packet:?}");
                    }

                    processed_packets.push(tv_packet);
                }
                Either::Right(ping_number) => {
                    Self::ping(ping_number, write_stream).await?;
                }
            }
        }

        Ok(processed_packets)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Currency;
    use anyhow::bail;

    #[test]
    fn test_parse_ws_packet() -> anyhow::Result<()> {
        let data = r#"~m~208~m~{"m":"qsd","p":["xs_MNEYASv50aGa",{"n":"={\"currency-id\":\"USD\",\"symbol\":\"BITSTAMP:BTCUSD\"}","s":"ok","v":{"trade_loaded":true,"bid_size":0.39190755,"bid":27161.0,"ask_size":0.19131476,"ask":27162.0}}]}"#;

        let parsed = parse_ws_packet(data)?;

        // Construct the expected TradingViewPacket
        let expected_p = vec![
            Value::String("xs_MNEYASv50aGa".to_string()),
            Value::Object(serde_json::from_str(
                r#"{"n":"{\"currency-id\":\"USD\",\"symbol\":\"BITSTAMP:BTCUSD\"}","s":"ok","v":{"trade_loaded":true,"bid_size":0.39190755,"bid":27161.0,"ask_size":0.19131476,"ask":27162.0}}"#,
            )?),
        ];
        let expected_packet = TradingViewPacket {
            packet_type: "qsd".to_string(),
            data: Some(expected_p),
        };

        // Compare the first packet in parsed with the expected packet
        let Some(Either::Left(first_packet)) = parsed.first() else {
            bail!("Parsed data did not contain a TradingViewPacket, but was: {parsed:?}");
        };
        assert_eq!(first_packet, &expected_packet);
        Ok(())
    }

    #[test]
    fn test_earnings_keeps_the_latest_copy_of_each_row() {
        let packet = |packet_type: &str, rows: Value| TradingViewPacket {
            packet_type: packet_type.to_string(),
            data: Some(vec![
                Value::String("cs_session".to_string()),
                serde_json::json!({ EARNINGS_STUDY_ID: { "st": rows } }),
            ]),
        };
        let mut reports = BTreeMap::new();

        // The first snapshot has the upcoming report with estimates only, and
        // a second report released the same day.
        collect_earnings(
            &packet(
                "timescale_update",
                serde_json::json!([
                    {"i": 1536, "v": [1_801_751_400.0, 1e100, 2.9, 1_798_675_200.0,
                                      1_801_699_200_000.0, 1e100, 156_172.0, 1e100, 10.0]},
                    {"i": 1537, "v": [1_801_751_400.0, 1.0, 1.1, 1_790_726_400.0,
                                      1_801_699_200_000.0, 1.2, 100.0, 101.0, 10.0]},
                ]),
            ),
            &mut reports,
        );
        // A later update resends row 1536 with the reported values.
        collect_earnings(
            &packet(
                "du",
                serde_json::json!([
                    {"i": 1536, "v": [1_801_751_400.0, 3.0, 2.9, 1_798_675_200.0,
                                      1_801_699_200_000.0, 3.1, 156_172.0, 157_000.0, 10.0]},
                ]),
            ),
            &mut reports,
        );

        let reports = finish_earnings(reports);

        assert_eq!(reports.len(), 2, "{reports:?}");
        let updated = reports
            .iter()
            .find(|report| report.get_fiscal_period_end() == 1_798_675_200);
        assert_eq!(updated.and_then(Earnings::get_eps), Some(3.1));
        assert_eq!(updated.and_then(Earnings::get_revenue), Some(157_000.0));
    }

    #[test]
    fn test_loggable_hides_auth_token() {
        let auth = format_ws_packet(&Either::Left(TradingViewPacket {
            packet_type: "set_auth_token".to_owned(),
            data: Some(vec![Value::String("secret-token".to_owned())]),
        }));
        assert!(!loggable(&auth).contains("secret-token"));
        assert!(loggable(&auth).contains("set_auth_token"));

        let other = r#"~m~37~m~{"m":"chart_create_session","p":["cs_1"]}"#;
        assert_eq!(loggable(other), other);
    }

    #[test]
    fn test_expired_sessions_only_returns_sessions_past_their_deadline() {
        let symbol = TickerSymbol::builder()
            .symbol("NASDAQ:AAPL".to_string())
            .currency(Currency::Usd)
            .build();
        let now = Instant::now();
        let in_flight = HashMap::from([
            (
                "cs_overdue".to_string(),
                (symbol.clone(), now - Duration::from_secs(1), ()),
            ),
            ("cs_due_now".to_string(), (symbol.clone(), now, ())),
            (
                "cs_pending".to_string(),
                (symbol, now + Duration::from_secs(1), ()),
            ),
        ]);

        let mut expired = expired_sessions(&in_flight, now);
        expired.sort();

        assert_eq!(expired, vec!["cs_due_now", "cs_overdue"]);
    }

    #[test]
    fn test_dedupe_symbols_keeps_first_occurrence_in_order() {
        let symbol = |name: &str, currency: Currency| {
            TickerSymbol::builder()
                .symbol(name.to_string())
                .currency(currency)
                .build()
        };
        let nq = symbol("CME_MINI:NQ1!", Currency::Usd);
        let adv = symbol("USI:ADV", Currency::Usd);
        let nq_eur = symbol("CME_MINI:NQ1!", Currency::Eur);

        let input = [nq.clone(), adv.clone(), nq.clone(), nq_eur.clone()];

        assert_eq!(
            dedupe_symbols(&input, TickerSymbol::clone),
            vec![nq.clone(), adv.clone(), nq_eur]
        );
        assert_eq!(
            dedupe_symbols(&input, |ticker| ticker.symbol.clone()),
            vec![nq, adv]
        );
    }

    #[test]
    fn test_parse_ws_packet_ping_number() -> anyhow::Result<()> {
        let data = r"~h~1";

        let parsed = parse_ws_packet(data)?;

        // Compare the first packet in parsed with the expected packet
        let Some(Either::Right(ping_number)) = parsed.first() else {
            bail!("Parsed data did not contain a ping number, but was: {parsed:?}");
        };
        assert_eq!(ping_number, &1);
        Ok(())
    }

    #[test]
    fn test_parse_ws_packet_empty() -> anyhow::Result<()> {
        let data = "";
        let parsed = parse_ws_packet(data)?;
        assert!(
            parsed.is_empty(),
            "Parsed data should be empty for empty input"
        );
        Ok(())
    }

    #[test]
    fn test_parse_ws_packet_invalid_json() -> anyhow::Result<()> {
        let data = r#"~m~208~m~{"m":,,"p":["xs_MNEYASv50aGa",{"n":"={\"currency-id\":\"USD\",\"symbol\":\"BITSTAMP:BTCUSD\"}","s":"ok","v":{"trade_loaded":true,"bid_size":0.39190755,"bid":27161.0,"ask_size":0.19131476,"ask":27162.0}}]}"#;
        // Parsing should not fail for invalid JSON
        let parsed = parse_ws_packet(data)?;
        assert!(
            parsed.is_empty(),
            "Parsed data should be empty for invalid JSON"
        );
        Ok(())
    }

    #[test]
    fn test_parse_ws_packet_missing_p_field() -> anyhow::Result<()> {
        let data = r#"~m~208~m~{"m":"qsd"}"#; // missing "p" field
                                              // Parsing should not fail for missing fields
        let parsed = parse_ws_packet(data)?;

        // Compare the first packet in parsed with the expected packet
        let Some(Either::Left(first_packet)) = parsed.first() else {
            bail!("Parsed data did not contain a TradingViewPacket");
        };
        assert_eq!(first_packet.packet_type, "qsd".to_string());
        assert_eq!(first_packet.data, None);
        Ok(())
    }

    #[test]
    fn test_parse_ws_packet_missing_m_field() -> anyhow::Result<()> {
        let data = r#"~m~208~m~{"p":["xs_MNEYASv50aGa",{"n":"={\"currency-id\":\"USD\",\"symbol\":\"BITSTAMP:BTCUSD\"}","s":"ok","v":{"trade_loaded":true,"bid_size":0.39190755,"bid":27161.0,"ask_size":0.19131476,"ask":27162.0}}]}"#; // missing "m" field
                                                                                                                                                                                                                                         // Parsing should not fail for missing fields
        let parsed = parse_ws_packet(data)?;

        // Compare the first packet in parsed with the expected packet
        let Some(Either::Left(first_packet)) = parsed.first() else {
            bail!("Parsed data did not contain a TradingViewPacket");
        };
        assert_eq!(first_packet.packet_type, "m".to_string());
        assert_eq!(
            first_packet.data,
            Some(vec![
                Value::String("xs_MNEYASv50aGa".to_string()),
                Value::Object(serde_json::from_str(
                    r#"{"n":"{\"currency-id\":\"USD\",\"symbol\":\"BITSTAMP:BTCUSD\"}","s":"ok","v":{"trade_loaded":true,"bid_size":0.39190755,"bid":27161.0,"ask_size":0.19131476,"ask":27162.0}}"#
                )?),
            ])
        );
        Ok(())
    }

    #[test]
    fn test_parse_ws_packet_multiple() -> anyhow::Result<()> {
        let data = r#"~m~114~m~{"m":"qsd","p":["xs_kujC8txR2L01",{"n":"OMXSTO:OMXS30","s":"ok","v":{"minute_loaded":true,"lp_time":1730462340}}]}~m~92~m~{"m":"qsd","p":["xs_kujC8txR2L01",{"n":"OMXSTO:OMXS30","s":"ok","v":{"trade_loaded":true}}]}~m~3295~m~{"m":"qsd","p":["xs_kujC8txR2L01",{"n":"OMXSTO:OMXS30","s":"ok","v":{"first_bar_time_1d":528422400,"regular_close":2542.4079}}]}~m~97~m~{"m":"qsd","p":["xs_kujC8txR2L01",{"n":"OMXSTO:OMXS30","s":"ok","v":{"fundamental_data":false}}]}~m~63~m~{"m":"quote_completed","p":["xs_kujC8txR2L01","OMXSTO:OMXS30"]}"#;

        let parsed_packets = parse_ws_packet(data)?;

        // Every frame parses as a packet, in order
        let packets: Vec<&TradingViewPacket> = parsed_packets
            .iter()
            .filter_map(|packet| packet.as_ref().left())
            .collect();
        let types: Vec<&str> = packets
            .iter()
            .map(|packet| packet.packet_type.as_str())
            .collect();
        assert_eq!(types, ["qsd", "qsd", "qsd", "qsd", "quote_completed"]);
        assert_eq!(parsed_packets.len(), 5, "Expected only packets");
        assert!(packets.iter().all(|packet| packet.data.is_some()));

        // Confirm key data of the first and last packet
        let session = Value::String("xs_kujC8txR2L01".to_string());
        assert_eq!(
            packets[0].data.as_deref().and_then(<[Value]>::first),
            Some(&session)
        );
        assert_eq!(
            packets[4].data.as_deref(),
            Some(&[session, Value::String("OMXSTO:OMXS30".to_string())][..])
        );
        Ok(())
    }

    mod format_ws_packet {
        use super::*;

        #[test]
        fn test_format_ws_packet() {
            let packet = TradingViewPacket {
                packet_type: "set_auth_token".to_owned(),
                data: Some(vec![Value::String("xs".to_owned())]),
            };

            let formatted = format_ws_packet(&Either::Left(packet));

            assert_eq!(
                formatted,
                "~m~33~m~{\"m\":\"set_auth_token\",\"p\":[\"xs\"]}"
            );
        }

        #[test]
        fn test_format_ws_packet_ping_number() {
            let ping_number = "1";

            let ping_message = format!("~h~{ping_number}");
            let formatted = format_ws_packet(&Either::Right(&ping_message));

            assert_eq!(formatted, "~m~4~m~~h~1");
        }
    }
}
