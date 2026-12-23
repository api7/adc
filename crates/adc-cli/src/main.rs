mod cli;
mod config;
mod controller_logging;
mod error;
mod logging;
mod pipeline;
mod progress;
mod server;
mod telemetry;

use std::collections::{HashMap, HashSet};

use adc_sdk::resources::Configuration;
use adc_sdk::{BackendSyncOptions, Event, EventType, ResourceType};
use clap::Parser;
use tracing::Instrument;

use cli::{
    BackendArgs, Cli, Command, ConvertArgs, ConvertFormat, DiffArgs, DumpArgs, LintArgs, SyncArgs,
    ValidateArgs,
};
use error::CliError;
use pipeline::BackendSpec;

// The default musl allocator is slow under multithreaded load, so musl builds use mimalloc.
#[cfg(target_env = "musl")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

pub(crate) fn install_crypto_provider() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
}

#[tokio::main]
async fn main() {
    // `from_path`, not `dotenv()`: the latter walks up parent directories
    // looking for a `.env` file, which isn't the intended lookup here.
    let _ = dotenvy::from_path(".env");

    let cli = Cli::parse();

    install_crypto_provider();

    // The global tracing subscriber can only be installed once, so pick
    // which logging setup to use before dispatching below.
    let is_controller = matches!(&cli.command, Command::Controller(command) if command.run_args().is_some());
    let is_daemon = matches!(cli.command, Command::IngressServer(_)) || is_controller;
    let mode = match &cli.command {
        Command::IngressServer(_) => telemetry::Mode::IngressServer,
        Command::Controller(command) if command.run_args().is_some() => {
            telemetry::Mode::Controller { format: command.run.log_format }
        }
        _ => telemetry::Mode::Cli { verbose: cli.verbose },
    };
    let telemetry_guard = telemetry::init(mode);
    if matches!(mode, telemetry::Mode::Cli { .. }) {
        progress::set_verbose(cli.verbose);
    }

    let result = run(cli.command).await;

    // The error paths below call `process::exit`, which skips destructors.
    telemetry_guard.shutdown();

    match result {
        // The daemons log their own shutdown, skip the one-shot-command
        // "All is well" line for them.
        Ok(()) if is_daemon => {}
        Ok(()) => progress::finish_ok(),
        Err(CliError::AlreadyReported) => std::process::exit(1),
        // The exit code a shell reports for a process killed by SIGINT.
        Err(CliError::Interrupted) => std::process::exit(130),
        // The controller promises one log object per line in the JSON format,
        // so its failure goes through the logger too.
        Err(err) if is_controller => {
            tracing::error!("{err}");
            std::process::exit(1);
        }
        Err(err) => {
            eprintln!("Error: {err}");
            std::process::exit(1);
        }
    }
}

/// The name of the root span a one-shot command runs under. The daemons make
/// a root span per task instead.
fn task_name(command: &Command) -> Option<&'static str> {
    match command {
        Command::Ping(_) => Some("ping"),
        Command::Dump(_) => Some("dump"),
        Command::Diff(_) => Some("diff"),
        Command::Sync(_) => Some("sync"),
        Command::Lint(_) => Some("lint"),
        Command::Validate(_) => Some("validate"),
        Command::Convert(_) => Some("convert"),
        Command::Controller(command) if command.run_args().is_none() => Some("controller crd"),
        Command::Controller(_) | Command::IngressSync | Command::IngressServer(_) => None,
    }
}

async fn run(command: Command) -> Result<(), CliError> {
    let span = task_name(&command).map_or_else(tracing::Span::none, |task| telemetry::task_span(task, "cli"));
    // Ctrl-C closes the trace so the flush in `main` still exports it. Only
    // one-shot commands do this, the daemons handle the signal themselves.
    let interrupted = async {
        if span.is_none() {
            std::future::pending::<()>().await;
        } else {
            let _ = tokio::signal::ctrl_c().await;
        }
    };
    let result = tokio::select! {
        result = dispatch(command).instrument(span.clone()) => result,
        () = interrupted => Err(CliError::Interrupted),
    };
    if let Err(error) = &result {
        adc_backend_core::record_failure(&span, &failure_text(error));
    }
    result
}

/// The status description of a failed task. An error whose text was already
/// printed per event has no message of its own.
fn failure_text(error: &CliError) -> String {
    match error {
        CliError::AlreadyReported => "failed, details were reported as they happened".to_string(),
        other => other.to_string(),
    }
}

async fn dispatch(command: Command) -> Result<(), CliError> {
    match command {
        Command::Ping(args) => cmd_ping(args).await,
        Command::Dump(args) => cmd_dump(args).await,
        Command::Diff(args) => cmd_diff(args).await,
        Command::Sync(args) => cmd_sync(args).await,
        Command::Lint(args) => cmd_lint(args).await,
        Command::Validate(args) => cmd_validate(args).await,
        Command::Convert(args) => cmd_convert(args).await,
        Command::IngressSync => Err(CliError::msg("adc ingress-sync: deprecated")),
        Command::IngressServer(args) => server::run(args).await,
        Command::Controller(command) => adc_controller::run_command(command)
            .await
            .map_err(|error| CliError::msg(error.to_string())),
    }
}

async fn cmd_ping(args: BackendArgs) -> Result<(), CliError> {
    let backend = pipeline::init_backend(BackendSpec::try_from(&args)?, None)?;
    progress::stage("Connecting to backend...", backend.ping()).await?;
    println!(
        "Connected to the \"{}\" backend successfully!",
        args.backend.as_str()
    );
    Ok(())
}

async fn cmd_dump(args: DumpArgs) -> Result<(), CliError> {
    let backend = pipeline::init_backend(BackendSpec::try_from(&args.backend)?, None)?;
    let (include, exclude) = pipeline::resource_type_sets(&args.backend);
    let label_selector = pipeline::label_selector_map(&args.backend)?;
    let remote = progress::stage(
        "Fetching remote configuration...",
        pipeline::load_remote(backend.as_ref(), &include, &exclude, &label_selector),
    )
    .await?;

    let mut value = serde_json::to_value(&remote)?;
    if !args.with_id {
        config::strip_ids(&mut value);
    }
    config::sort_keys_recursively(&mut value);
    tokio::fs::write(&args.output, adc_sdk::yaml::to_string(&value)?).await?;
    println!(
        "Dump backend configuration to {} successfully!",
        args.output.display()
    );
    Ok(())
}

async fn cmd_diff(args: DiffArgs) -> Result<(), CliError> {
    let backend = pipeline::init_backend(BackendSpec::try_from(&args.backend)?, None)?;
    let (include, exclude) = pipeline::resource_type_sets(&args.backend);
    let label_selector = pipeline::label_selector_map(&args.backend)?;

    let (local, remote) = progress::stage_pair(
        "Loading local configuration...",
        pipeline::load_local(
            &args.files,
            &include,
            &exclude,
            &label_selector,
            args.backend.managed_by_label,
            args.lint,
        ),
        "Fetching remote configuration...",
        pipeline::load_remote(backend.as_ref(), &include, &exclude, &label_selector),
    )
    .await?;
    let events = progress::stage(
        "Computing diff...",
        pipeline::diff(backend.as_ref(), &local, &remote),
    )
    .await?;

    print_diff_summary(&events);
    tokio::fs::write("diff.yaml", adc_sdk::yaml::to_string(&events)?).await?;
    println!("Detail diff result has been written to diff.yaml");
    Ok(())
}

async fn cmd_sync(args: SyncArgs) -> Result<(), CliError> {
    let backend = pipeline::init_backend(BackendSpec::try_from(&args.backend)?, None)?;
    let (include, exclude) = pipeline::resource_type_sets(&args.backend);
    let label_selector = pipeline::label_selector_map(&args.backend)?;

    let (local, remote) = progress::stage_pair(
        "Loading local configuration...",
        pipeline::load_local(
            &args.files,
            &include,
            &exclude,
            &label_selector,
            args.backend.managed_by_label,
            args.lint,
        ),
        "Fetching remote configuration...",
        pipeline::load_remote(backend.as_ref(), &include, &exclude, &label_selector),
    )
    .await?;
    let events = progress::stage(
        "Computing diff...",
        pipeline::diff(backend.as_ref(), &local, &remote),
    )
    .await?;

    let opts = BackendSyncOptions {
        concurrent: Some(args.backend.request_concurrent),
        exit_on_failure: Some(true),
    };

    let total = events.len();
    if progress::interactive() && progress::verbose() > 0 {
        logging::sync_slots::start(total as u64);
    } else if progress::verbose() == 1 {
        logging::sync_report::start(total as u64);
    }
    let sync_result = adc_backend_core::in_sync_phase(backend.sync(events, opts)).await;
    logging::sync_slots::finish();
    logging::sync_report::finish();
    let results = sync_result.map_err(|err| {
        if progress::verbose() > 0 {
            CliError::AlreadyReported
        } else {
            err.into()
        }
    })?;

    // Successes already had their moment; only failures get a final
    // scroll-back-friendly list here.
    let mut failed = 0;
    for result in &results {
        if !result.success {
            failed += 1;
            match &result.event {
                Some(event) => println!(
                    "[FAILED] {} {}: \"{}\"",
                    event_verb(event),
                    event.resource_type,
                    event.resource_name
                ),
                // A backend whose sync granularity is per-server rather
                // than per-event (apisix-standalone) has no single event to
                // blame for the failure — report which server instead.
                None => println!(
                    "[FAILED] sync{}",
                    result
                        .server
                        .as_deref()
                        .map(|server| format!(" to {server}"))
                        .unwrap_or_default()
                ),
            }
            if let Some(err) = &result.error {
                println!("  {err}");
            }
        }
    }
    // `progress::info`, not `stage`: a fact, not a start/finish task.
    // Counted from the events, not the results: a delete cascaded by its
    // parent's is applied without having a result of its own.
    let applied = total - failed;
    let replaced = results.iter().filter(|result| result.replaced_existing()).count();
    progress::info(&sync_summary(applied, failed, replaced));
    // Said once here, so the warning for each resource can stay short. It
    // goes through `progress` because a `tracing` warning at this point
    // erases the summary lines on an interactive terminal.
    if replaced > 0 {
        progress::info("Check label selector and resource-type filters for the replaced resources");
    }
    if failed > 0 {
        return Err(CliError::msg("sync completed with failures"));
    }
    Ok(())
}

/// A planned create that replaced an existing resource is named in the
/// summary as the update it was. Without one the line is unchanged.
fn sync_summary(applied: usize, failed: usize, replaced: usize) -> String {
    match replaced {
        0 => format!("Sync completed: {applied} applied, {failed} failed"),
        1 => format!("Sync completed: {applied} applied (1 create applied as an update), {failed} failed"),
        _ => format!("Sync completed: {applied} applied ({replaced} creates applied as updates), {failed} failed"),
    }
}

async fn cmd_convert(args: ConvertArgs) -> Result<(), CliError> {
    match args.format {
        ConvertFormat::OpenApi(args) => {
            let config = progress::stage(
                "Converting OpenAPI documents...",
                pipeline::convert_openapi(&args.files),
            )
            .await?;
            let mut value = serde_json::to_value(&config)?;
            config::sort_keys_recursively(&mut value);
            tokio::fs::write(&args.output, adc_sdk::yaml::to_string(&value)?).await?;
            println!(
                "Converted OpenAPI file to {} successfully!",
                args.output.display()
            );
            Ok(())
        }
    }
}

async fn cmd_lint(args: LintArgs) -> Result<(), CliError> {
    let empty_types: HashSet<ResourceType> = HashSet::new();
    let empty_labels = HashMap::new();
    progress::stage(
        "Linting configuration...",
        pipeline::load_local(
            &args.files,
            &empty_types,
            &empty_types,
            &empty_labels,
            false,
            true,
        ),
    )
    .await?;
    println!("Configuration is valid.");
    Ok(())
}

async fn cmd_validate(args: ValidateArgs) -> Result<(), CliError> {
    let backend = pipeline::init_backend(BackendSpec::try_from(&args.backend)?, None)?;
    let (include, exclude) = pipeline::resource_type_sets(&args.backend);
    let label_selector = pipeline::label_selector_map(&args.backend)?;

    let local = progress::stage(
        "Loading local configuration...",
        pipeline::load_local(
            &args.files,
            &include,
            &exclude,
            &label_selector,
            args.backend.managed_by_label,
            args.lint,
        ),
    )
    .await?;
    let events = progress::stage(
        "Computing diff...",
        pipeline::diff(backend.as_ref(), &local, &Configuration::default()),
    )
    .await?;

    let result = progress::stage("Validating...", backend.validate(&events)).await?;
    if result.success {
        println!("Configuration is valid.");
        return Ok(());
    }

    for err in &result.errors {
        let name = err.resource_name.as_deref().unwrap_or("<unknown>");
        println!("{}: \"{name}\": {}", err.resource_type, err.error);
    }
    if let Some(message) = &result.error_message {
        println!("{message}");
    }
    Err(CliError::msg("configuration validation failed"))
}

fn print_diff_summary(events: &[Event]) {
    let mut created = 0;
    let mut updated = 0;
    let mut deleted = 0;
    for event in events {
        match event.event_type() {
            EventType::Create => created += 1,
            EventType::Delete => deleted += 1,
            EventType::Update => updated += 1,
        }
        println!(
            "{} {}: \"{}\"",
            event_verb(event),
            event.resource_type,
            event.resource_name
        );
    }
    println!(
        "Summary: {created} will be created, {updated} will be updated, {deleted} will be deleted"
    );
}

fn event_verb(event: &Event) -> &'static str {
    match event.event_type() {
        EventType::Create => "create",
        EventType::Delete => "delete",
        EventType::Update => "update",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task(args: &[&str]) -> Option<&'static str> {
        let mut argv = vec!["adc"];
        argv.extend_from_slice(args);
        task_name(&Cli::try_parse_from(argv).unwrap().command)
    }

    #[test]
    fn every_one_shot_command_names_its_task() {
        assert_eq!(task(&["ping"]), Some("ping"));
        assert_eq!(task(&["dump"]), Some("dump"));
        assert_eq!(task(&["diff"]), Some("diff"));
        assert_eq!(task(&["sync"]), Some("sync"));
        assert_eq!(task(&["lint"]), Some("lint"));
        assert_eq!(task(&["validate"]), Some("validate"));
        assert_eq!(task(&["convert", "openapi", "-f", "x.yaml"]), Some("convert"));
        assert_eq!(task(&["controller", "crd"]), Some("controller crd"));
    }

    #[test]
    fn an_already_reported_failure_still_has_a_status_description() {
        assert!(!failure_text(&CliError::AlreadyReported).is_empty());
        assert_eq!(failure_text(&CliError::msg("boom")), "boom");
    }

    #[test]
    fn daemons_have_no_cli_root_span() {
        assert_eq!(task(&["ingress-server"]), None);
        assert_eq!(task(&["controller", "--lease-namespace", "ns"]), None);
    }

    #[tokio::test]
    async fn a_failing_command_still_exports_exactly_one_root_span() {
        let export = telemetry::testing::Export::start();
        let cli = Cli::try_parse_from(["adc", "lint", "-f", "does-not-exist.yaml"]).unwrap();

        assert!(run(cli.command).await.is_err());

        let spans = export.spans();
        let roots: Vec<_> = spans.iter().filter(|span| span.name == "adc lint").collect();
        assert_eq!(roots.len(), 1, "{spans:?}");
        assert!(
            matches!(roots[0].status, opentelemetry::trace::Status::Error { .. }),
            "a failed command marks its trace failed: {:?}",
            roots[0].status
        );
    }
}
