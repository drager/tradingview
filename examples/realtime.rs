use std::io::{self, Write};

use futures::StreamExt;
use tradingview::{ClientOptions, Currency, TickerSymbol, TradingView, User};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut out = io::stdout();
    let client_options = ClientOptions::builder().build();

    let trading_view = TradingView::new(client_options);

    // Connect as a visitor. Log in instead, as in the fetch_historical_data
    // example, for real-time quotes on exchanges your account has.
    trading_view.provide_user(User::anonymous()).await;

    let mut stream = trading_view
        .subscribe_to_symbols(&[
            TickerSymbol::builder()
                .symbol("CME_MINI:ES1!".to_string())
                .currency(Currency::Usd)
                .build(),
            TickerSymbol::builder()
                .symbol("OMXSTO:OMXS30".to_string())
                .currency(Currency::Sek)
                .build(),
            TickerSymbol::builder()
                .symbol("COINBASE:BTCUSD".to_string())
                .currency(Currency::Usd)
                .build(),
        ])
        .await?;

    while let Some(data) = stream.next().await {
        writeln!(
            out,
            "{} {} {:?} ({} | {}%) Volume: {} {}",
            data.get_symbol(),
            data.get_price(),
            data.get_currency(),
            data.get_change(),
            data.get_change_percent().unwrap_or_default(),
            data.get_volume(),
            match data
                .get_update_mode()
                .and_then(tradingview::UpdateMode::get_delay)
            {
                Some(delay) if delay.is_zero() => "(real-time)".to_string(),
                Some(delay) => format!("(delayed {} min)", delay.as_secs() / 60),
                None => "(update mode unknown)".to_string(),
            }
        )?;
    }

    Ok(())
}
