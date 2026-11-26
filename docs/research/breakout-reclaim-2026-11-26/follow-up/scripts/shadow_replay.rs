//! Offline adapter for the raw timestamp/side/price CSV in the blind archive.
#[path = "../../../../../crates/jiaoyi/src/breakout_shadow/detector.rs"]
mod detector;

use std::error::Error;
use std::io::{stdin, BufRead};

fn main() -> Result<(), Box<dyn Error>> {
    let mut detector = detector::Detector::default();
    let mut lines = stdin().lock().lines();
    if lines.next().transpose()?.as_deref() != Some("ts_ms,side,price_e5") {
        return Err("unexpected raw CSV header".into());
    }
    println!("edge,pattern,side,breach_us,confirmation_us,entry_us,level,buffer,breach_bid,breach_ask,confirmation_bid,confirmation_ask,entry_bid,entry_ask");
    for line in lines {
        let line = line?;
        let mut fields = line.split(',');
        let at_ms: i64 = fields.next().ok_or("missing timestamp")?.parse()?;
        let side = fields.next().ok_or("missing side")?;
        let ticks: u64 = fields.next().ok_or("missing price")?.parse()?;
        let (bid, ask) = match side {
            "bid" => (Some(ticks), None),
            "ask" => (None, Some(ticks)),
            _ => return Err("unknown side".into()),
        };
        if fields.next().is_some() {
            return Err("unexpected extra column".into());
        }
        for s in detector.push(
            at_ms.checked_mul(1000).ok_or("timestamp overflow")?,
            bid,
            ask,
        ) {
            println!(
                "{},{},{},{},{},{},{},{},{},{},{},{},{},{}",
                s.edge,
                s.pattern,
                s.side,
                s.breach_us,
                s.confirmation_us,
                s.entry_us,
                s.level,
                s.buffer,
                s.breach_bid_e5,
                s.breach_ask_e5,
                s.confirmation_bid_e5,
                s.confirmation_ask_e5,
                s.entry_bid_e5,
                s.entry_ask_e5
            );
        }
    }
    Ok(())
}
