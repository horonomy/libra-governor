//! `libra-governor dashboard` (HORO-2822, ADR-0028 D1): a foreground,
//! loopback-only, read-only local dashboard.
//!
//! Thin by design. HTTP, security gates and the embedded front end live in
//! `crates/local-ui`; the figures come from [`crate::dashboard_model`]. This
//! file only parses arguments, prints the launch URL once and maps the exit
//! reason to a process status. It never opens a browser, never spawns the
//! daemon and never writes the ledger, the state directory or configuration.

use std::io::Write;
use std::sync::Arc;
use std::time::Duration;

use libra_governor_local_ui::serve;
use libra_governor_local_ui::ServerConfig;

use crate::dashboard_model::LedgerReadModel;

const USAGE: &str = "Usage: libra-governor dashboard [--ipv6] [--idle-minutes <n>]\n\n\
Serves a read-only local dashboard on the loopback address until Ctrl-C or\n\
until no request arrives for 30 minutes (default). The launch URL carries a\n\
per-run token in its fragment; open it in a browser on this machine. Nothing\n\
is opened for you and nothing leaves this machine.";

struct Options {
    ipv6: bool,
    idle: Option<Duration>,
}

fn parse(args: &[String]) -> Result<Option<Options>, String> {
    let mut opts = Options {
        ipv6: false,
        idle: None,
    };
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "-h" | "--help" => return Ok(None),
            "--ipv6" => opts.ipv6 = true,
            "--idle-minutes" => {
                let n = it
                    .next()
                    .and_then(|v| v.parse::<u64>().ok())
                    .filter(|n| (1..=24 * 60).contains(n))
                    .ok_or("--idle-minutes needs a whole number from 1 to 1440")?;
                opts.idle = Some(Duration::from_secs(n * 60));
            }
            other => return Err(format!("unknown argument {other}")),
        }
    }
    Ok(Some(opts))
}

/// Entry point; returns the process exit code.
pub fn run(args: &[String]) -> i32 {
    let opts = match parse(args) {
        Ok(Some(o)) => o,
        Ok(None) => {
            println!("{USAGE}");
            return 0;
        }
        Err(e) => {
            eprintln!("libra-governor dashboard: {e}\n\n{USAGE}");
            return 2;
        }
    };
    let mut config = if opts.ipv6 {
        ServerConfig::loopback_v6()
    } else {
        ServerConfig::loopback_v4()
    };
    if let Some(idle) = opts.idle {
        config.idle_timeout = idle;
    }
    let model = Arc::new(LedgerReadModel::live());
    let outcome = serve::launch(
        config,
        model,
        libra_governor_local_ui::assets::ASSETS,
        |url| {
            // The token is a per-run capability: shown once here, never logged.
            println!("Libra dashboard (read-only, this machine only):");
            println!("{url}");
            println!("Press Ctrl-C to stop. It also stops after the idle timeout.");
            let _ = std::io::stdout().flush();
        },
    );
    match outcome {
        Ok(serve::ExitReason::Shutdown) => {
            eprintln!("libra-governor dashboard: stopped");
            end(0)
        }
        Ok(serve::ExitReason::Idle) => {
            eprintln!("libra-governor dashboard: stopped after the idle timeout");
            end(0)
        }
        Err(e) => {
            eprintln!("libra-governor dashboard: {e}");
            end(1)
        }
    }
}

/// Reads still pinned on a slow ledger must not hold the process, so the
/// status is returned through an explicit exit rather than a normal unwind.
fn end(code: i32) -> i32 {
    let _ = std::io::stderr().flush();
    std::process::exit(code)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn parses_flags_and_rejects_the_rest() {
        assert!(parse(&a(&[])).unwrap().is_some());
        let o = parse(&a(&["--ipv6", "--idle-minutes", "5"]))
            .unwrap()
            .unwrap();
        assert!(o.ipv6);
        assert_eq!(o.idle, Some(Duration::from_secs(300)));
        assert!(parse(&a(&["--help"])).unwrap().is_none());
        for bad in [
            &["--idle-minutes"][..],
            &["--idle-minutes", "0"],
            &["--idle-minutes", "x"],
            &["--bind", "0.0.0.0"],
            &["--port", "80"],
        ] {
            assert!(parse(&a(bad)).is_err(), "{bad:?}");
        }
    }
}
