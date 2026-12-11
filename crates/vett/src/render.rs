//! Terminal rendering of a vetting result.

use vett_core::engine::{Action, Status, Vetting};

pub fn print_vetting(v: &Vetting) {
    let action = match v.decision.action {
        Action::Buy => "BUY-ELIGIBLE",
        Action::Watch => "WATCH",
        Action::Skip => "SKIP",
    };
    println!(
        "{} ({})  {}  score {}/100  [{:?} preset, {:?} stage, table row {}]",
        v.name.as_deref().unwrap_or("?"),
        v.symbol.as_deref().unwrap_or("?"),
        action,
        v.score,
        v.preset,
        v.stage,
        v.decision.row
    );
    println!("mint {}  pool {} ({})", v.mint, v.pool_address.as_deref().unwrap_or("?"), v.dex.as_deref().unwrap_or("?"));
    for r in &v.decision.reasons {
        println!("  → {r}");
    }
    println!();
    for c in &v.checks {
        let mark = match c.status {
            Status::Pass => "ok  ",
            Status::Warn => "warn",
            Status::Fail if c.hard => "DROP",
            Status::Fail => "fail",
            Status::Unknown => " ?  ",
            Status::Info => "info",
        };
        let pts = if c.points != 0 { format!(" ({})", c.points) } else { String::new() };
        let refs = if c.evidence.is_empty() { String::new() } else { format!("  [{}]", c.evidence.join(",")) };
        println!("  {mark} {:<22} {}{pts}{refs}", c.label, c.detail);
    }
    if let Some(j) = &v.judgments {
        println!(
            "\n  Jev: scam_language={:?} impersonation={:?} own_links={:?} narrative={:?} ({} ms)",
            j.scam_language, j.impersonation, j.own_project_links, j.narrative, j.latency_ms
        );
    }
    println!("\n  Facts:");
    for f in v.facts.all() {
        println!("    [{}] {} = {}  <{}>", f.id, f.key, f.value, f.source.url);
    }
    if !v.errors.is_empty() {
        println!("\n  Unavailable: {}", v.errors.join("; "));
    }
    println!("\n  Data: CoinGecko / GeckoTerminal, Solana RPC, Jev.");
}
