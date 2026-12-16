use std::env;
use std::io::{self, Write};

use chrono::DateTime;
use tradingview::{ClientOptions, Currency, TickerSymbol, Timeframe, TradingView};

fn on_two_factor() -> String {
    // A failed prompt or an unreadable stdin gives an empty code, which the
    // login rejects.
    if writeln!(io::stdout(), "Enter two factor code: ").is_err() {
        return String::new();
    }
    io::stdin()
        .lines()
        .next()
        .and_then(Result::ok)
        .unwrap_or_default()
        .trim()
        .to_string()
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut out = io::stdout();
    let client_options = ClientOptions::builder().build();

    let trading_view = TradingView::new(client_options);

    trading_view
        .login(
            "username",
            "password",
            true,
            Some(tradingview::Either::Right(on_two_factor)),
        )
        .await?;

    // Usage: fetch_historical_data <range> <currency> <ticker>...
    let mut args = env::args().skip(1);
    let range: u32 = args
        .next()
        .ok_or_else(|| anyhow::anyhow!("No range provided"))?
        .parse()?;
    let currency: Currency = args
        .next()
        .ok_or_else(|| anyhow::anyhow!("No currency provided"))?
        .parse()?;
    let tickers: Vec<TickerSymbol> = args
        .map(|symbol| {
            TickerSymbol::builder()
                .symbol(symbol)
                .currency(currency.clone())
                .build()
        })
        .collect();
    anyhow::ensure!(!tickers.is_empty(), "No tickers provided");

    // One call (and one websocket connection) for all tickers.
    let data = trading_view
        .historical_data(&tickers, Timeframe::FiveMinutes, range)
        .await?;

    for ticker in &tickers {
        writeln!(out, "== {}", ticker.get_symbol())?;

        let ohlcs = match &data[ticker] {
            Ok(ohlcs) => ohlcs,
            Err(e) => {
                writeln!(out, "error: {e}")?;
                continue;
            }
        };

        for ohlc in ohlcs {
            let timestamp = i64::try_from(ohlc.get_timestamp())?;

            writeln!(
                out,
                "date: {}",
                DateTime::from_timestamp(timestamp, 0)
                    .ok_or_else(|| anyhow::anyhow!("Invalid date"))?
                    .format("%Y-%m-%d %H:%M:%S")
            )?;
            writeln!(
                out,
                "O: {} H: {} L: {} C: {} V: {}",
                ohlc.get_open(),
                ohlc.get_high(),
                ohlc.get_low(),
                ohlc.get_close(),
                ohlc.get_volume()
            )?;
        }
    }

    Ok(())
}
