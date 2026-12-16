use std::env;
use std::io::{self, Write};

use chrono::DateTime;
use tradingview::{ClientOptions, Currency, TickerSymbol, TradingView};

fn date(timestamp: u64) -> String {
    i64::try_from(timestamp)
        .ok()
        .and_then(|timestamp| DateTime::from_timestamp(timestamp, 0))
        .map_or_default(|date| date.format("%Y-%m-%d").to_string())
}

/// Format a value with `decimals` decimals and `unit`, or `-` when it's
/// missing.
fn value(value: Option<f64>, decimals: usize, unit: &str) -> String {
    value.map_or_else(
        || "-".to_string(),
        |value| format!("{value:.decimals$}{unit}"),
    )
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut out = io::stdout();
    let client_options = ClientOptions::builder().build();

    // Earnings work without logging in, so this example skips `login`.
    let trading_view = TradingView::new(client_options);

    // Usage: fetch_earnings <currency> <ticker>...
    let mut args = env::args().skip(1);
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
    let earnings = trading_view.earnings(&tickers).await?;

    for ticker in &tickers {
        writeln!(out, "== {}", ticker.get_symbol())?;

        let reports = match &earnings[ticker] {
            Ok(reports) => reports,
            Err(e) => {
                writeln!(out, "error: {e}")?;
                continue;
            }
        };

        for report in reports {
            writeln!(
                out,
                "{} (period ending {}): EPS {} (est {}), revenue {} (est {})",
                date(report.get_release_date()),
                date(report.get_fiscal_period_end()),
                value(report.get_eps(), 2, ""),
                value(report.get_eps_estimate(), 2, ""),
                value(report.get_revenue(), 0, "M"),
                value(report.get_revenue_estimate(), 0, "M"),
            )?;
        }
    }

    Ok(())
}
