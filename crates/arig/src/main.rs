mod console;
mod detach;
mod platform;
mod table;
mod up;
mod update;

use arig_core::client::{self, Done};
use arig_core::{config, logs, protocol};
use clap::{Parser, Subcommand, ValueEnum};
use std::path::PathBuf;

#[derive(Parser)]
#[command(name = "arig", version, about = "Polyglot service orchestrator")]
struct Cli {
    /// Change to DIR before doing anything else (like git -C).
    #[arg(short = 'C', long = "directory", value_name = "DIR")]
    directory: Option<PathBuf>,

    /// Path to config file
    #[arg(short, long, default_value = "arig.yaml")]
    file: PathBuf,

    /// How to report the result. `json` prints one object on stdout, for
    /// the commands that talk to a running supervisor.
    #[arg(long, global = true, value_enum, default_value_t = Format::Text)]
    format: Format,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Format {
    Text,
    Json,
}

#[derive(Subcommand)]
enum Commands {
    /// Create `.arig/` and `.arig/.gitignore`
    Init,
    /// Build and start all services
    Up {
        /// Run the supervisor in the background; the CLI returns once every
        /// build has finished, not once the services are ready. Use
        /// `arig wait` for that.
        #[arg(short = 'd', long = "detach")]
        detach: bool,
        /// Start the services as they are, without running any `build:` first
        #[arg(long)]
        no_build: bool,
        /// Give up on the build stage as a whole after this long, e.g. "5m"
        #[arg(long, default_value = "10m", value_parser = humantime::parse_duration)]
        build_timeout: std::time::Duration,
        /// With --detach, return once every service has started and every
        /// readiness probe passed, as `arig wait` does
        #[arg(long, requires = "detach")]
        wait: bool,
        /// With --wait, give up after this long, counted from the end of the
        /// build stage. Without it only the limits in the config apply.
        #[arg(long, requires = "wait", value_name = "TIMEOUT", value_parser = humantime::parse_duration)]
        wait_timeout: Option<std::time::Duration>,
    },
    /// Stop all services
    Down {
        /// Give up waiting for them to stop after this long, e.g. "30s", "5m".
        /// They go on stopping regardless.
        #[arg(long, default_value = "2m", value_parser = humantime::parse_duration)]
        timeout: std::time::Duration,
    },
    /// List services tracked by the supervisor for this workspace
    Ps,
    /// Block until every service has started and every readiness probe passed
    Wait {
        /// Give up after this long, e.g. "30s", "5m"
        #[arg(long, default_value = "2m", value_parser = humantime::parse_duration)]
        timeout: std::time::Duration,
    },
    /// Stop one service and leave the rest running
    Stop {
        /// Service to stop
        service: String,
        /// Give up waiting for it to stop after this long, e.g. "30s", "5m"
        #[arg(long, default_value = "2m", value_parser = humantime::parse_duration)]
        timeout: std::time::Duration,
    },
    /// Start one service that is not running
    Start {
        /// Service to start
        service: String,
        /// Return once it has spawned, without waiting for its readiness probe
        #[arg(long)]
        no_wait: bool,
        /// Give up waiting for it to be ready after this long, e.g. "30s", "5m"
        #[arg(long, default_value = "2m", value_parser = humantime::parse_duration)]
        timeout: std::time::Duration,
    },
    /// Stop and start one service
    Restart {
        /// Service to restart
        service: String,
        /// Run the service's build first; a build that fails leaves the
        /// running instance alone
        #[arg(long)]
        build: bool,
        /// Return once it has spawned, without waiting for its readiness probe
        #[arg(long)]
        no_wait: bool,
        /// Give up waiting for it to be ready after this long, e.g. "30s", "5m"
        #[arg(long, default_value = "2m", value_parser = humantime::parse_duration)]
        timeout: std::time::Duration,
    },
    /// Run one service's build, leaving what is running alone
    Build {
        /// Service to build
        service: String,
        /// Give up waiting for the build after this long, e.g. "30s", "5m"
        #[arg(long, default_value = "2m", value_parser = humantime::parse_duration)]
        timeout: std::time::Duration,
    },
    /// Run one oneshot again, against the stack that is up
    Run {
        /// Oneshot to run
        service: String,
        /// Give up waiting for it to exit after this long, e.g. "30s", "5m"
        #[arg(long, default_value = "10m", value_parser = humantime::parse_duration)]
        timeout: std::time::Duration,
    },
    /// Show one service's row of `ps`
    Status {
        /// Service to report on
        service: String,
    },
    /// Print one service's output from the most recent session, or arig's own
    Logs {
        /// Service whose log to print. Without one, the supervisor's: what it
        /// built, started and stopped, and why
        service: Option<String>,
        /// Print only the last N lines
        #[arg(short = 'n', long, value_name = "N")]
        tail: Option<usize>,
        /// Keep printing as the service writes more
        #[arg(short, long)]
        follow: bool,
    },
    /// Print the `env:` one service is given, references resolved
    Env {
        /// Service whose environment to print
        service: String,
    },
    /// Print the JSON schema for arig.yaml to stdout
    Schema,
    /// Replace this binary with the latest GitHub release
    Update,
    /// Internal: act as a workspace supervisor. Spawned by `arig up --detach`.
    #[command(name = "__supervise", hide = true)]
    Supervise {
        /// Absolute path to the workspace this supervisor manages.
        #[arg(long)]
        workspace: PathBuf,
        #[arg(long)]
        no_build: bool,
        #[arg(long, default_value = "10m", value_parser = humantime::parse_duration)]
        build_timeout: std::time::Duration,
    },
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    let format = cli.format;
    let result = run(cli).await;
    let code = report(format, result);

    // Exit here rather than by returning. Returning shuts the runtime down,
    // which waits for its blocking threads, and on Windows a service's output
    // is read on one: a supervisor that had finished shutting down would stay
    // alive for as long as anything a service left behind held its pipe open.
    // Everything that needed to happen before exit has, by this point.
    use std::io::Write;
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
    std::process::exit(code);
}

/// Print how the command went, and say what to exit with.
fn report(format: Format, result: anyhow::Result<Option<Done>>) -> i32 {
    match format {
        Format::Text => match result {
            Ok(Some(Done::Message(message))) => println!("arig: {message}"),
            Ok(Some(Done::Services { rows, config })) => {
                // On stderr, so that stdout is the table and nothing else.
                if let Some(config) = config {
                    eprintln!("arig: started from {config}");
                }
                table::print_ps(&rows, &rows)
            }
            Ok(Some(Done::Service { row, all })) => table::print_ps(&[row], &all),
            Ok(None) => {}
            Err(err) => {
                // What returning the error from main would print.
                eprintln!("Error: {err:?}");
                return 1;
            }
        },
        // The shape the supervisor answers in, so there is one to document.
        // A failure is reported here too rather than on stderr: a caller
        // asking for json reads one stream.
        Format::Json => {
            let failed = result.is_err();
            let response = match result {
                Ok(Some(Done::Services { rows, config })) => protocol::Response::ps(rows, config),
                Ok(Some(Done::Service { row, .. })) => protocol::Response::ps(vec![row], None),
                Ok(_) => protocol::Response::ok(),
                Err(err) => {
                    let failed = err
                        .downcast_ref::<client::NotReady>()
                        .map(|not_ready| not_ready.failed.clone())
                        .unwrap_or_default();
                    protocol::Response::err(format!("{err:#}")).about(failed)
                }
            };
            match serde_json::to_string(&response) {
                Ok(body) => println!("{body}"),
                Err(err) => {
                    eprintln!("Error: serialize response: {err}");
                    return 1;
                }
            }
            if failed {
                return 1;
            }
        }
    }
    0
}

/// Run the command. `None` is a command that has already printed whatever it
/// had to say.
async fn run(cli: Cli) -> anyhow::Result<Option<Done>> {
    if cli.format == Format::Json
        && matches!(
            cli.command,
            Commands::Init
                | Commands::Schema
                | Commands::Update
                | Commands::Logs { .. }
                | Commands::Env { .. }
                | Commands::Up { .. }
                | Commands::Supervise { .. }
        )
    {
        anyhow::bail!("--format json applies to the commands that talk to a running supervisor");
    }

    if let Some(dir) = &cli.directory {
        std::env::set_current_dir(dir)
            .map_err(|e| anyhow::anyhow!("failed to chdir to {}: {e}", dir.display()))?;
    }

    match cli.command {
        Commands::Schema => {
            let schema = config::ArigConfig::schema();
            println!("{}", serde_json::to_string_pretty(&schema)?);
            Ok(None)
        }
        Commands::Update => tokio::task::spawn_blocking(update::run)
            .await?
            .map(|()| None),
        Commands::Init => init().map(|()| None),
        Commands::Supervise {
            workspace,
            no_build,
            build_timeout,
        } => {
            std::env::set_current_dir(&workspace)
                .map_err(|e| anyhow::anyhow!("failed to chdir to {}: {e}", workspace.display()))?;
            let config = config::ArigConfig::load(&cli.file)?;
            let opts = up::UpOptions {
                detached: true,
                no_build,
                build_timeout,
            };
            up::up(config, cli.file, opts).await.map(|()| None)
        }
        Commands::Up {
            detach,
            no_build,
            build_timeout,
            wait,
            wait_timeout,
        } => {
            let config = load(&cli.file)?;
            let opts = up::UpOptions {
                detached: detach,
                no_build,
                build_timeout,
            };
            if detach {
                let wait = wait.then_some(detach::WaitReady {
                    timeout: wait_timeout,
                });
                detach::detach_and_exit(&cli.file, &opts, wait)
                    .await
                    .map(|()| None)
            } else {
                up::up(config, cli.file, opts).await.map(|()| None)
            }
        }
        Commands::Down { timeout } => {
            let cwd = std::env::current_dir()?;
            client::down(&cwd, timeout).await.map(Some)
        }
        Commands::Run { service, timeout } => {
            let cwd = std::env::current_dir()?;
            client::run(&cwd, &service, timeout).await.map(Some)
        }
        Commands::Status { service } => {
            let cwd = std::env::current_dir()?;
            client::status(&cwd, &service).await.map(Some)
        }
        Commands::Logs {
            service,
            tail,
            follow,
        } => {
            let config = load(&cli.file)?;
            logs::logs(&config, service.as_deref(), tail, follow).map(|()| None)
        }
        Commands::Env { service } => {
            let config = load(&cli.file)?;
            let Some(spec) = config.services.get(&service) else {
                anyhow::bail!("no service '{service}' in this stack");
            };
            // Sorted, so the output is the same from one run to the next.
            let mut vars: Vec<_> = spec.env.iter().collect();
            vars.sort();
            for (key, value) in vars {
                println!("{key}={value}");
            }
            Ok(None)
        }
        Commands::Ps => {
            let cwd = std::env::current_dir()?;
            client::ps(&cwd).await.map(Some)
        }
        Commands::Wait { timeout } => {
            let cwd = std::env::current_dir()?;
            client::wait(&cwd, timeout).await.map(Some)
        }
        Commands::Stop { service, timeout } => {
            let cwd = std::env::current_dir()?;
            client::stop(&cwd, &service, timeout).await.map(Some)
        }
        Commands::Start {
            service,
            no_wait,
            timeout,
        } => {
            let cwd = std::env::current_dir()?;
            client::start(&cwd, &service, no_wait, timeout)
                .await
                .map(Some)
        }
        Commands::Restart {
            service,
            build,
            no_wait,
            timeout,
        } => {
            let cwd = std::env::current_dir()?;
            client::restart(&cwd, &service, build, no_wait, timeout)
                .await
                .map(Some)
        }
        Commands::Build { service, timeout } => {
            let cwd = std::env::current_dir()?;
            client::build(&cwd, &service, timeout).await.map(Some)
        }
    }
}

/// Load the config and show what it warns about. The detached supervisor
/// loads without this: whoever started it has shown the warnings already.
fn load(path: &std::path::Path) -> anyhow::Result<config::ArigConfig> {
    let config = config::ArigConfig::load(path)?;
    for warning in &config.warnings {
        eprintln!("arig: warning: {warning}");
    }
    Ok(config)
}

fn init() -> anyhow::Result<()> {
    let arig_dir = std::path::Path::new(".arig");
    std::fs::create_dir_all(arig_dir)?;
    let gitignore = arig_dir.join(".gitignore");
    if !gitignore.exists() {
        std::fs::write(&gitignore, "var/\n")?;
    }
    println!("arig: initialized {}", arig_dir.display());
    Ok(())
}
