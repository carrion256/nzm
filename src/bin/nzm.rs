use clap::Parser;
use color_eyre::Result;
use tracing::info;

fn main() -> Result<()> {
    color_eyre::install()?;
    // Machine commands (`robot *`, `activity *`) must keep stdout
    // protocol-pure: every tracing record, including the startup banner,
    // goes to stderr. color_eyre already reports errors to stderr.
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_writer(std::io::stderr)
        .init();

    let cli = nzm::config::Cli::parse();
    info!("nzm {}", env!("CARGO_PKG_VERSION"));

    // Handle --robot-status / --robot-snapshot shortcuts.
    if cli.robot_status {
        nzm::config::robot_status()?;
        return Ok(());
    }
    if cli.robot_snapshot {
        nzm::config::robot_snapshot()?;
        return Ok(());
    }

    match cli.command {
        None => {
            println!("nzm {}", env!("CARGO_PKG_VERSION"));
            println!("Run `nzm --help` for usage.");
        }
        Some(cmd) => nzm::config::dispatch(cmd)?,
    }

    Ok(())
}
