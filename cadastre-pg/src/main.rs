//! Point d'entrée de la ligne de commande `cadastre-pg`

use std::io::IsTerminal;
use std::process::ExitCode;

use cadastre_pg::cli::Cli;
use tracing::Level;
use tracing_subscriber::EnvFilter;

/// Charge un éventuel fichier `.env` (répertoire courant ou parent, sinon
/// répertoire de l'exécutable)
fn load_env() {
    if dotenvy::dotenv().is_err() {
        if let Some(dir) = std::env::current_exe()
            .ok()
            .as_deref()
            .and_then(|p| p.parent())
        {
            let _ = dotenvy::from_path(dir.join(".env"));
        }
    }
}

fn init_logging(verbose: u8, quiet: bool) {
    let level = match (quiet, verbose) {
        (true, _) => Level::WARN,
        (_, 0) => Level::INFO,
        (_, 1) => Level::DEBUG,
        _ => Level::TRACE,
    };
    // Le niveau demandé vaut pour cadastre-pg ; les bibliothèques restent discrètes
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new(format!("warn,cadastre_pg={level},edigeo={level}")));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .with_ansi(std::io::stderr().is_terminal())
        .with_writer(std::io::stderr)
        .init();
}

#[tokio::main]
async fn main() -> ExitCode {
    load_env();
    let cli = Cli::from_command_line();
    init_logging(cli.verbose, cli.quiet);

    match cli.run().await {
        Ok(code) => code,
        Err(error) => {
            eprintln!("Erreur : {error:#}");
            ExitCode::FAILURE
        }
    }
}
