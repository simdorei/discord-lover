use std::process::ExitCode;
use std::time::Duration;

use cdr_app_server::APP_SERVER_STARTUP_TIMEOUT;
use cdr_runtime::config::RuntimeConfig;
use cdr_runtime::discord_runtime;
use cdr_runtime::runtime_paths::RuntimePaths;
use cdr_runtime::startup::{
    StartupArgs, config_summary, default_env_path, help_text, load_environment,
};

fn main() -> ExitCode {
    let raw_args: Vec<_> = std::env::args_os().skip(1).collect();
    if raw_args
        .first()
        .is_some_and(|arg| arg == cdr_runtime::local_computer::browser_host::ENTRYPOINT)
    {
        return match cdr_runtime::local_computer::browser_host::run(&raw_args[1..]) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("ERROR: {error}");
                ExitCode::FAILURE
            }
        };
    }
    run_bot()
}

#[tokio::main]
async fn run_bot() -> ExitCode {
    match Box::pin(run()).await {
        Ok(()) => ExitCode::SUCCESS,
        Err((code, error)) => {
            eprintln!("ERROR: {error}");
            ExitCode::from(code)
        }
    }
}

async fn run() -> Result<(), (u8, String)> {
    let raw_args: Vec<_> = std::env::args_os().skip(1).collect();
    if raw_args.len() == 1 && raw_args[0] == "--build-info" {
        println!("{}", cdr_runtime::build_info::JSON);
        return Ok(());
    }
    #[cfg(windows)]
    if raw_args.len() == 1 && raw_args[0] == "--agy-control" {
        return cdr_runtime::agy::control::cli()
            .await
            .map_err(|error| (1, error.to_string()));
    }
    if raw_args.first().is_some_and(|arg| arg == "--admin") {
        let output = cdr_runtime::admin::run(raw_args.into_iter().skip(1))
            .await
            .map_err(|error| (1, error))?;
        println!("{output}");
        return Ok(());
    }
    let args = StartupArgs::parse(raw_args).map_err(|error| (2, error.to_string()))?;
    if args.help {
        println!("{}", help_text());
        return Ok(());
    }
    let executable = std::env::current_exe().map_err(|error| {
        (
            1,
            format!("could not resolve runtime executable path: {error}"),
        )
    })?;
    let env_path = args
        .env_path
        .clone()
        .unwrap_or_else(|| default_env_path(&executable));
    let environment =
        load_environment(&args, &executable).map_err(|error| (1, error.to_string()))?;
    if args.restart_readiness {
        let root = std::env::current_dir().map_err(|error| {
            (
                1,
                format!("could not determine the working directory: {error}"),
            )
        })?;
        let startup_deadline = std::time::Instant::now() + APP_SERVER_STARTUP_TIMEOUT;
        let paths = RuntimePaths::discover(
            &environment,
            &root,
            startup_deadline,
            Duration::from_secs(8),
        )
        .map_err(|error| (1, error.to_string()))?;
        cdr_runtime::restart_readiness::wait_for_restart_before(
            &paths,
            cdr_runtime::restart_readiness::RestartReadinessOptions {
                quiet: Duration::from_secs(args.restart_quiet_seconds),
                wait_timeout: Duration::from_secs(args.restart_wait_timeout_seconds),
                poll_interval: Duration::from_secs(5),
                request_timeout: Duration::from_secs(8),
                startup_timeout: APP_SERVER_STARTUP_TIMEOUT,
                close_timeout: Duration::from_secs(8),
            },
            startup_deadline,
        )
        .await
        .map_err(|error| (1, error.to_string()))?;
        println!("restart_readiness_ok");
        return Ok(());
    }
    let config =
        RuntimeConfig::from_map(&environment, args.cli).map_err(|error| (1, error.to_string()))?;
    if args.cli.check_config {
        let root = std::env::current_dir().map_err(|error| (1, error.to_string()))?;
        let agy = cdr_runtime::agy::config::AgyConfig::from_environment(&environment, &root)
            .map_err(|error| (1, error.to_string()))?;
        if agy.is_some() && config.guild_id.is_none() {
            return Err((1, "DISCORD_GUILD_ID is required for AGY".into()));
        }
        println!("{}", config_summary(&config));
        println!("agy_enabled={}", agy.is_some());
        return Ok(());
    }
    if args.backup_store {
        let root = std::env::current_dir().map_err(|error| {
            (
                1,
                format!("could not determine the working directory: {error}"),
            )
        })?;
        let database = RuntimePaths::store_database(&environment, &root)
            .map_err(|error| (1, error.to_string()))?;
        let backup =
            cdr_store::backup::snapshot(&database).map_err(|error| (1, error.to_string()))?;
        println!("backup_created path={}", backup.display());
        return Ok(());
    }
    discord_runtime::run(config, &environment, &env_path)
        .await
        .map_err(|error| (1, error.to_string()))
}
