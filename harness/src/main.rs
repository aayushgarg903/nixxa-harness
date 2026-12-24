//! # nixxa
//!
//! The harness: the TUI and the composition root. Claude, local or OpenRouter models with keys
//! in the OS keychain (or `--fake` for the scripted Stage 2 brain), the sandbox chosen at start-up,
//! and sessions kept in SQLite; knowledge is CodeGraph beside a fake. See ARCHITECTURE.md § Stages.

mod accounts_view;
mod acp;
mod app;
mod audit;
mod browser;
mod checks;
mod ci;
mod cloud;
mod commands;
mod config;
mod copy;
mod doctor;
mod knowledge_view;
mod logging;
mod mcp_view;
mod network;
mod notify;
mod paste;
mod paths;
mod pins;
mod place;
mod plan_view;
mod policy;
mod policy_view;
mod ports;
mod profile_view;
mod providers;
mod replay;
mod safe;
mod serve;
mod session_lock;
mod sessions;
mod settings;
mod setup;
#[cfg(test)]
mod stress;
mod terminal;
mod tui;
mod ui;
mod undo;
mod update;
mod wire;
mod wiring;
mod worker;
mod workplace;
mod worktree;
mod worktree_view;

use std::process::ExitCode;

use settings::{Parsed, Settings};

fn main() -> ExitCode {
    // Before the TUI takes the terminal, printing is fine.
    let settings = match settings::parse(std::env::args().skip(1), &|name| std::env::var(name).ok()) {
        Ok(Parsed::Run(settings)) => settings,
        Ok(Parsed::Help) => {
            println!("{}", settings::USAGE);
            return ExitCode::SUCCESS;
        }
        Ok(Parsed::Version) => {
            println!("nixxa {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        Err(message) => {
            eprintln!("nixxa: {message}");
            return ExitCode::from(2);
        }
    };
    let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(runtime) => runtime,
        Err(err) => {
            eprintln!("nixxa: could not start: {err}");
            return ExitCode::FAILURE;
        }
    };
    // What a Windows update moved aside (`nixxa.exe.old`) is removed once it no longer runs.
    update::remove_leftovers();
    if settings.update {
        return match runtime.block_on(update::run()) {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("nixxa: {err}");
                ExitCode::FAILURE
            }
        };
    }
    if settings.doctor {
        let ready = runtime.block_on(doctor::run(&settings));
        // A container engine that never answered leaves its check's thread blocked: don't wait.
        runtime.shutdown_background();
        return if ready { ExitCode::SUCCESS } else { ExitCode::FAILURE };
    }
    if let Some(run) = &settings.run {
        return runtime.block_on(ci::run(run, &settings));
    }
    // The audit commands work without the TUI: export a session, or check an export's chain.
    let outcome: Result<(), String> = if settings.acp {
        runtime.block_on(acp::run(settings))
    } else if settings.export.is_some() || settings.verify.is_some() {
        runtime.block_on(audit_command(&settings))
    } else {
        runtime.block_on(tui::run(settings)).map_err(|err| err.to_string())
    };
    match outcome {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("nixxa: {err}");
            ExitCode::FAILURE
        }
    }
}

/// `--export <session>` and `--verify <file>` (Stage 14): the audit, without the TUI.
async fn audit_command(settings: &Settings) -> Result<(), String> {
    if let Some(file) = &settings.verify {
        let (records, head) = audit::verify_file(file)?;
        println!("verified: {records} audit records; the chain is intact; its head is {head}");
        println!("(the chain has no key: compare the head with one you kept apart from the file)");
    }
    if let Some(id) = &settings.export {
        use nixxa_contracts::Store as _;
        let db = paths::db_path().ok_or("no data directory: nowhere to read the history from")?;
        let store = nixxa_db::SqliteStore::open(db).await.map_err(|err| err.to_string())?;
        let record = store
            .load_session(&nixxa_contracts::SessionId::new(id))
            .await
            .map_err(|err| format!("session {id}: {err}"))?;
        let dir = paths::exports_dir().ok_or("no data directory: nowhere to write the export")?;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| nixxa_contracts::Timestamp(u64::try_from(d.as_millis()).unwrap_or(u64::MAX)))
            .unwrap_or(nixxa_contracts::Timestamp(0));
        let written = audit::write(&dir, &record, now)?;
        println!(
            "exported {} audit records to {} · {} · {}",
            written.records,
            written.jsonl.display(),
            written.markdown.display(),
            written.html.display()
        );
        println!("the chain's head is {}: keep it apart from the files to show a later edit", written.head);
    }
    Ok(())
}
