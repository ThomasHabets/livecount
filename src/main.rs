// Allow single element loop to make metric initialization consistent.
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{bail, Context, Result};
use clap::Parser;
use log::info;
use warp::Filter;
//use prometheus

mod filters;
mod handoff;
mod registry;
mod server;

use registry::Registry;

#[derive(Clone, Copy, Debug, clap::ValueEnum)]
enum Timestamp {
    Sec,
    Ms,
    Us,
    Ns,
    #[value(alias = "off")]
    None,
}

#[derive(Parser, Debug)]
#[command(version)]
struct Opt {
    /// Silence all output
    #[arg(short, long)]
    quiet: bool,

    /// Verbose mode.
    #[arg(short, default_value = "info")]
    verbose: log::LevelFilter,

    /// Timestamp precision
    #[arg(short, long = "timestamp", default_value = "sec")]
    ts: Timestamp,

    /// Listen for plain HTTP directly on TCP at this address.
    #[arg(long)]
    listen: Option<std::net::SocketAddr>,

    /// Listen for plain HTTP socket handoffs on this Unix socket.
    #[arg(long)]
    unix_listen: Option<PathBuf>,

    /// Change the Unix socket group after binding.
    #[arg(long, requires = "unix_listen")]
    unix_listen_group: Option<String>,

    /// Change the Unix socket mode after binding, parsed as octal.
    #[arg(long, value_parser = parse_octal_mode, requires = "unix_listen")]
    unix_listen_mode: Option<u32>,

    /// Track up to N active pages individually, plus one overflow series. Use 0 for unlimited.
    #[arg(long, value_name = "N", default_value_t = 10_000)]
    max_pages: usize,

    /// Sustained count updates per page per second across subscribers, excluding initial counts. Use 0 for unlimited.
    #[arg(long, value_name = "N", default_value_t = 1_000)]
    max_updates_per_second: usize,
}

fn parse_octal_mode(value: &str) -> std::result::Result<u32, String> {
    let mode =
        u32::from_str_radix(value, 8).map_err(|_| format!("invalid octal mode {value:?}"))?;
    if mode > 0o7777 {
        return Err(format!("mode {value:?} is larger than 7777"));
    }
    Ok(mode)
}

async fn metrics_handler() -> Result<impl warp::Reply, warp::Rejection> {
    use prometheus::Encoder;
    let encoder = prometheus::TextEncoder::new();

    let mut buffer = Vec::new();
    if let Err(e) = encoder.encode(&registry::REGISTRY.gather(), &mut buffer) {
        eprintln!("could not encode custom metrics: {}", e);
    };
    let mut res = match String::from_utf8(buffer.clone()) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("custom metrics could not be from_utf8'd: {}", e);
            String::default()
        }
    };
    buffer.clear();

    let mut buffer = Vec::new();
    if let Err(e) = encoder.encode(&prometheus::gather(), &mut buffer) {
        eprintln!("could not encode prometheus metrics: {}", e);
    };
    let res_custom = match String::from_utf8(buffer.clone()) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("prometheus metrics could not be from_utf8'd: {}", e);
            String::default()
        }
    };
    buffer.clear();

    res.push_str(&res_custom);
    Ok(res)
}

fn git_version() -> String {
    let git = env!("GIT_VERSION");
    if git.is_empty() {
        "".to_string()
    } else {
        format!(" ({git})")
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    println!(
        "Livecount {}{} built with {} ({})",
        env!("CARGO_PKG_VERSION"),
        git_version(),
        env!("RUSTC_VERSION"),
        env!("BUILD_PROFILE")
    );

    let opt = Opt::parse();
    use env_logger::fmt::TimestampPrecision;
    let precision = match opt.ts {
        Timestamp::Sec => Some(TimestampPrecision::Seconds),
        Timestamp::Ms => Some(TimestampPrecision::Millis),
        Timestamp::Us => Some(TimestampPrecision::Micros),
        Timestamp::Ns => Some(TimestampPrecision::Nanos),
        Timestamp::None => None,
    };
    env_logger::Builder::new()
        .filter_module(
            module_path!(),
            if opt.quiet {
                log::LevelFilter::Off
            } else {
                opt.verbose
            },
        )
        .format_timestamp(precision)
        .init();
    info!("Running");

    let reg = Arc::new(Registry::new(
        std::num::NonZero::new(opt.max_pages),
        std::num::NonZero::new(opt.max_updates_per_second),
    ));
    let api = filters::livecount(reg.clone())
        .or(warp::path!("livecount" / "metrics").and_then(metrics_handler));
    let routes = api.with(warp::log("livecount"));

    if opt.unix_listen.is_none() && opt.listen.is_none() {
        bail!("at least one of --unix-listen or --listen must be specified");
    }

    let tcp = match opt.listen {
        Some(addr) => Some(
            tokio::net::TcpListener::bind(addr)
                .await
                .with_context(|| format!("failed to bind TCP listener {addr}"))?,
        ),
        None => None,
    };

    let unix = opt
        .unix_listen
        .as_ref()
        .map(|path| {
            let listener =
                handoff::bind(path, opt.unix_listen_group.as_deref(), opt.unix_listen_mode)
                    .with_context(|| format!("failed to bind Unix socket {}", path.display()))?;
            Ok::<_, anyhow::Error>((path.clone(), listener))
        })
        .transpose()?;

    match (unix, tcp) {
        (Some((path, listener)), Some(tcp)) => {
            info!("Listening for socket handoffs on {}", path.display());
            info!("Listening directly on plain HTTP at {}", tcp.local_addr()?);
            let unix_server = server::run(routes.clone(), handoff::incoming(listener));
            let tcp_server = server::run(routes, server::tcp_incoming(tcp));
            tokio::join!(unix_server, tcp_server);
        }
        (Some((path, listener)), None) => {
            info!("Listening for socket handoffs on {}", path.display());
            server::run(routes, handoff::incoming(listener)).await;
        }
        (None, Some(tcp)) => {
            info!("Listening directly on plain HTTP at {}", tcp.local_addr()?);
            server::run(routes, server::tcp_incoming(tcp)).await;
        }
        (None, None) => unreachable!("listener configuration was already validated"),
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{parse_octal_mode, Opt};
    use clap::Parser;

    #[test]
    fn parses_update_budget() {
        assert_eq!(
            Opt::try_parse_from(["livecount"])
                .unwrap()
                .max_updates_per_second,
            1_000
        );
        for n in ["0", "25"] {
            let opt = Opt::try_parse_from(["livecount", "--max-updates-per-second", n]).unwrap();
            assert_eq!(opt.max_updates_per_second, n.parse::<usize>().unwrap());
        }
    }

    #[test]
    fn parses_page_limit() {
        assert_eq!(
            Opt::try_parse_from(["livecount"]).unwrap().max_pages,
            10_000
        );
        for n in ["0", "42"] {
            let opt = Opt::try_parse_from(["livecount", "--max-pages", n]).unwrap();
            assert_eq!(opt.max_pages, n.parse::<usize>().unwrap());
        }
    }

    #[test]
    fn parses_unix_socket_mode_as_octal() {
        assert_eq!(parse_octal_mode("660").unwrap(), 0o660);
        assert_eq!(parse_octal_mode("0660").unwrap(), 0o660);
        assert_eq!(parse_octal_mode("1777").unwrap(), 0o1777);
    }

    #[test]
    fn rejects_invalid_unix_socket_modes() {
        assert!(parse_octal_mode("668").is_err());
        assert!(parse_octal_mode("10000").is_err());
    }
}
