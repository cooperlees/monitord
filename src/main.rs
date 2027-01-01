use std::path::PathBuf;

use clap::Parser;
use configparser::ini::Ini;
use tracing::debug;
use tracing::info;

const LONG_ABOUT: &str = "monitord: Know how happy your systemd is! 😊";
/// Clap CLI Args struct with metadata in help output
#[derive(Debug, Parser)]
#[clap(author, version, about, long_about = LONG_ABOUT)]
struct Cli {
    /// Location of your monitord config
    #[clap(
        short,
        long,
        value_parser,
        env = "MONITORD_CONFIG",
        default_value = "/etc/monitord.conf"
    )]
    config: PathBuf,

    /// Adjust the console log-level
    #[arg(long, short, value_enum, ignore_case = true, default_value = "Info")]
    log_level: monitord::logging::LogLevels,
}

/// Most tokio worker threads to start. tokio's default is one per CPU, but
/// collection mostly waits on systemd, so more only cost memory.
const MAX_WORKER_THREADS: usize = 2;

/// Make glibc malloc share one arena between all threads. By default threads get
/// their own, up to 8 per CPU, and memory freed in one is rarely given back: on
/// hosts with many CPUs that was most of our memory use. Setting
/// `MALLOC_ARENA_MAX` in the environment overrides this.
///
/// Call before starting any thread, as arenas that exist are kept.
fn limit_malloc_arenas() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    if std::env::var_os("MALLOC_ARENA_MAX").is_none() {
        // SAFETY: mallopt only sets a malloc parameter. It can fail, which
        // leaves the default in place.
        unsafe { libc::mallopt(libc::M_ARENA_MAX, 1) };
    }
}

/// Build the tokio runtime with at most [`MAX_WORKER_THREADS`] workers, unless
/// `TOKIO_WORKER_THREADS` is set in the environment.
fn build_runtime() -> std::io::Result<tokio::runtime::Runtime> {
    let mut builder = tokio::runtime::Builder::new_multi_thread();
    if std::env::var_os("TOKIO_WORKER_THREADS").is_none() {
        let cpus = std::thread::available_parallelism().map_or(1, usize::from);
        builder.worker_threads(cpus.min(MAX_WORKER_THREADS));
    }
    builder.enable_all().build()
}

fn main() -> anyhow::Result<()> {
    // monitord re-executes itself as a tiny helper inside each machine's PID
    // namespace (see monitord::varlink::machine_connector). Dispatch that
    // before clap and before starting a multi-threaded runtime it never needs.
    let argv: Vec<String> = std::env::args().collect();
    if argv.get(1).map(String::as_str) == Some(monitord::varlink::machine_connector::HELPER_ARG) {
        monitord::varlink::machine_connector::helper_main(&argv[2..]);
    }
    limit_malloc_arenas();
    build_runtime()?.block_on(async_main())
}

async fn async_main() -> anyhow::Result<()> {
    let args = Cli::parse();
    monitord::logging::setup_logging(args.log_level.into());

    info!("{}", LONG_ABOUT);
    debug!("CLI Args: {:?}", args);
    debug!("Loading {:?} config", args.config.as_os_str());
    let mut config = Ini::new();
    let _config_map = config
        .load(args.config)
        .map_err(|e| anyhow::anyhow!("Config error: {:?}", e))?;

    monitord::stat_collector(config.try_into()?, None, true, None).await?;
    Ok(())
}
