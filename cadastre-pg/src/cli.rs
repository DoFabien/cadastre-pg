//! Interface en ligne de commande

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use anyhow::{bail, Context, Result};
use clap::{Args, Parser, Subcommand};
use tracing::{debug, warn};

use crate::config::Config;
use crate::date::Date;
use crate::db::{DbConfig, SslMode};
use crate::dfi::{self, DfiOptions};
use crate::geojson::{self, ExportOptions};
use crate::import::{self, ImportOptions, ImportReport};
use crate::reproject::Reprojector;

/// Importer le cadastre EDIGEO dans PostGIS (avec historique) ou l'exporter en GeoJSON
#[derive(Parser)]
#[command(name = "cadastre-pg", author, version)]
#[command(
    long_about = "Importe le cadastre EDIGEO (PCI vecteur) dans PostGIS en conservant l'historique \
                  des versions de chaque objet.\n\nSans sous-commande : import dans PostGIS. \
                  « to-geojson » : export GeoJSON, sans base de données. « dfi » : import des \
                  documents de filiation informatisés (DFI) des parcelles."
)]
#[command(subcommand_negates_reqs = true)]
pub struct Cli {
    /// Augmenter la verbosité (-v : détail des objets ignorés, -vv : traces)
    #[arg(short, long, action = clap::ArgAction::Count, global = true)]
    pub verbose: u8,

    /// Mode silencieux : seulement les avertissements et les erreurs
    #[arg(short, long, global = true)]
    pub quiet: bool,

    #[command(subcommand)]
    command: Option<Command>,

    #[command(flatten)]
    import: ImportArgs,
}

// Analysée une seule fois au lancement : la taille des variantes est sans effet
#[allow(clippy::large_enum_variant)]
#[derive(Subcommand)]
enum Command {
    /// Exporter des archives EDIGEO en GeoJSON (sans base de données)
    ToGeojson {
        /// Archive EDIGEO (.tar.bz2) ou répertoire
        #[arg(short, long)]
        path: PathBuf,

        /// Répertoire de sortie
        #[arg(short, long)]
        output: PathBuf,

        /// SRID de sortie (défaut : celui de l'archive ; 4326 pour du GeoJSON standard)
        #[arg(long)]
        srid: Option<u32>,

        /// Décimales des coordonnées (défaut : 7 en EPSG:4326, 2 sinon)
        #[arg(long)]
        precision: Option<u8>,

        /// Archives traitées en parallèle (défaut : nombre de cœurs)
        #[arg(short, long)]
        jobs: Option<usize>,
    },

    /// Documents de filiation informatisés (DFI) : import et fonctions SQL
    #[command(subcommand)]
    Dfi(DfiCommand),
}

/// Sous-commandes DFI
#[derive(Subcommand)]
enum DfiCommand {
    /// Télécharger un millésime DFI sur data.gouv.fr et l'importer (remplace l'import précédent)
    Import(DfiImportArgs),

    /// Lister les millésimes DFI publiés sur data.gouv.fr
    Millesimes,

    /// Réinstaller les fonctions SQL (filiation, géocodage) sans réimporter
    Fonctions(DfiSchemaArgs),
}

/// Schéma DFI et table des parcelles du géocodage
#[derive(Args)]
struct DfiSchemaArgs {
    /// Schéma PostgreSQL des DFI
    #[arg(long, default_value = "dfi")]
    schema: String,

    /// Table historisée des parcelles (colonnes id, geometry, valid_from,
    /// valid_to) utilisée par le géocodage par la filiation
    #[arg(
        long,
        default_value = "cadastre.edi_parcelles",
        value_name = "SCHEMA.TABLE"
    )]
    parcelles: String,

    #[command(flatten)]
    connection: ConnectionArgs,
}

/// Arguments de l'import DFI
#[derive(Args)]
struct DfiImportArgs {
    #[command(flatten)]
    target: DfiSchemaArgs,

    /// Millésime à télécharger (AAAA-MM, voir « dfi millesimes ») ; le plus récent par défaut
    #[arg(long, value_name = "AAAA-MM", conflicts_with = "zips")]
    millesime: Option<String>,

    /// Archive DFI locale (zip ou 7z) à importer au lieu de télécharger (répétable)
    #[arg(long = "zip", value_name = "FICHIER")]
    zips: Vec<PathBuf>,

    /// Répertoire des téléchargements et des extractions 7z
    #[arg(long, default_value = "dfi-archives", value_name = "REPERTOIRE")]
    cache_dir: PathBuf,

    /// Supprimer en fin d'import les archives téléchargées et les extractions 7z
    #[arg(long)]
    purge: bool,

    /// Fichiers départementaux chargés en parallèle (défaut : nombre de cœurs, 8 au plus)
    #[arg(long)]
    jobs: Option<usize>,

    /// Réimporter des archives déjà importées
    #[arg(long)]
    force: bool,

    /// Accepter un millésime où des départements manquent
    #[arg(long)]
    allow_partial: bool,

    /// Tables non journalisées : import presque deux fois plus rapide, mais
    /// PostgreSQL les vide après un arrêt brutal du serveur (il faut alors réimporter)
    #[arg(long)]
    unlogged: bool,
}

impl DfiImportArgs {
    fn into_options(self) -> Result<DfiOptions> {
        let cores = std::thread::available_parallelism().map_or(4, usize::from);
        Ok(DfiOptions {
            db: self.target.connection.db_config()?,
            schema: self.target.schema,
            parcelles: self.target.parcelles,
            millesime: self.millesime,
            zips: self.zips,
            cache_dir: self.cache_dir,
            jobs: self.jobs.unwrap_or(cores.min(8)).clamp(1, 64),
            force: self.force,
            allow_partial: self.allow_partial,
            unlogged: self.unlogged,
            purge: self.purge,
        })
    }
}

/// Arguments de l'import PostGIS (commande par défaut)
#[derive(Args)]
struct ImportArgs {
    /// Archive EDIGEO (.tar.bz2) ou répertoire d'archives d'un même millésime
    #[arg(short, long, required = true)]
    path: Option<PathBuf>,

    /// Millésime des données : AAAA-MM ou AAAA-MM-JJ (ex. 2025-01)
    #[arg(short, long, required = true)]
    date: Option<String>,

    /// Schéma PostgreSQL cible
    #[arg(long, default_value = "cadastre")]
    schema: String,

    /// Préréglage (full, light, bati) ou fichier JSON de configuration
    #[arg(long, default_value = "full")]
    config: String,

    /// SRID des tables
    #[arg(long, default_value_t = 4326)]
    srid: u32,

    /// Décimales des coordonnées (défaut : 7 en EPSG:4326, 2 sinon)
    #[arg(long)]
    precision: Option<u8>,

    /// Les données fournies sont complètes pour leurs départements : clore les
    /// communes connues de la base mais absentes (fusions de communes)
    #[arg(long)]
    complet: bool,

    /// Retraiter aussi les communes dont les archives n'ont pas changé
    #[arg(long)]
    force: bool,

    /// Supprimer le schéma avant l'import (tout l'historique est perdu)
    #[arg(long)]
    drop_schema: bool,

    /// Supprimer les tables du cadastre avant l'import, sans toucher au reste du schéma
    #[arg(long)]
    drop_table: bool,

    /// Ne pas créer les index spatiaux et d'identifiant en fin d'import
    #[arg(long)]
    skip_indexes: bool,

    /// Archives traitées en parallèle (défaut : nombre de cœurs, 16 au plus)
    #[arg(long, alias = "threads")]
    jobs: Option<usize>,

    #[command(flatten)]
    connection: ConnectionArgs,

    /// Obsolète : le département est déduit du nom des archives
    #[arg(long, hide = true)]
    dep: Option<String>,

    /// Nombre approximatif d'archives par transaction
    #[arg(long, hide = true, default_value_t = 2000)]
    batch_size: usize,
}

/// Connexion à PostgreSQL, commune à l'import du cadastre et à celui des DFI
#[derive(Args)]
struct ConnectionArgs {
    /// Hôte PostgreSQL (défaut : $PGHOST ou localhost)
    #[arg(long)]
    host: Option<String>,

    /// Port PostgreSQL (défaut : $PGPORT ou 5432)
    #[arg(long)]
    port: Option<u16>,

    /// Base de données (défaut : $PGDATABASE ou cadastre)
    #[arg(long)]
    database: Option<String>,

    /// Utilisateur (défaut : $PGUSER ou postgres)
    #[arg(long)]
    user: Option<String>,

    /// Mot de passe (préférer la variable $PGPASSWORD)
    #[arg(long)]
    password: Option<String>,

    /// Chiffrement : disable, prefer ou require (défaut : $PGSSLMODE ou disable).
    /// Dès que la connexion est chiffrée (require, ou prefer si le serveur le
    /// propose), le certificat du serveur est vérifié.
    #[arg(long)]
    ssl: Option<String>,

    /// Autorité de certification du serveur, au format PEM (défaut : $PGSSLROOTCERT)
    #[arg(long, value_name = "FICHIER")]
    sslrootcert: Option<PathBuf>,
}

impl ConnectionArgs {
    /// Paramètres de connexion : variables `PG*` surchargées par les options
    fn db_config(self) -> Result<DbConfig> {
        let mut db = DbConfig::from_env()?;
        if let Some(host) = self.host {
            db.host = host;
        }
        if let Some(port) = self.port {
            db.port = port;
        }
        if let Some(database) = self.database {
            db.dbname = database;
        }
        if let Some(user) = self.user {
            db.user = user;
        }
        if self.password.is_some() {
            db.password = self.password;
        }
        if let Some(ssl) = &self.ssl {
            db.ssl = SslMode::parse(ssl).context("--ssl")?;
        }
        if self.sslrootcert.is_some() {
            db.ssl_root_cert = self.sslrootcert;
        }
        Ok(db)
    }
}

impl Cli {
    /// Analyse la ligne de commande du programme (et quitte en cas d'erreur)
    pub fn from_command_line() -> Self {
        Self::try_from_args(std::env::args_os()).unwrap_or_else(|error| error.exit())
    }

    /// Analyse une ligne de commande.
    ///
    /// Une option de l'import placée avant une sous-commande (`--srid 4326
    /// to-geojson …`) serait acceptée puis ignorée : elle est refusée.
    pub fn try_from_args<I, T>(args: I) -> Result<Self, clap::Error>
    where
        I: IntoIterator<Item = T>,
        T: Into<std::ffi::OsString> + Clone,
    {
        use clap::parser::ValueSource;
        use clap::{CommandFactory, FromArgMatches};

        let command = Self::command();
        let matches = command.clone().try_get_matches_from(args)?;
        if let Some((subcommand, _)) = matches.subcommand() {
            let misplaced: Vec<String> = command
                .get_arguments()
                .filter(|arg| !arg.is_global_set())
                .filter(|arg| {
                    matches.value_source(arg.get_id().as_str()) == Some(ValueSource::CommandLine)
                })
                .map(|arg| match arg.get_long() {
                    Some(long) => format!("--{long}"),
                    None => arg.get_id().to_string(),
                })
                .collect();
            if !misplaced.is_empty() {
                return Err(command.clone().error(
                    clap::error::ErrorKind::ArgumentConflict,
                    format!(
                        "{} : option(s) de l'import, sans effet sur « {subcommand} ». Les \
                         options de « {subcommand} » se placent après son nom.",
                        misplaced.join(", ")
                    ),
                ));
            }
        }
        Self::from_arg_matches(&matches)
    }

    /// Exécute la commande demandée
    pub async fn run(self) -> Result<ExitCode> {
        match self.command {
            Some(Command::ToGeojson {
                path,
                output,
                srid,
                precision,
                jobs,
            }) => export(
                &path,
                &output,
                ExportOptions { srid, precision },
                jobs,
                self.quiet,
            ),
            Some(Command::Dfi(command)) => run_dfi(command, self.quiet).await,
            None => {
                let options = self.import.into_options()?;
                let report = import::run(&options).await?;
                if !self.quiet {
                    print!("{}", render_report(&report));
                }
                for failure in &report.failures {
                    warn!("échec : {} : {}", failure.archive, failure.error);
                }
                Ok(if report.is_success() {
                    ExitCode::SUCCESS
                } else {
                    ExitCode::FAILURE
                })
            }
        }
    }
}

async fn run_dfi(command: DfiCommand, quiet: bool) -> Result<ExitCode> {
    match command {
        DfiCommand::Import(args) => {
            let report = dfi::import(&args.into_options()?).await?;
            if !quiet {
                print!("{}", dfi::render_report(&report));
            }
        }
        DfiCommand::Millesimes => {
            for millesime in dfi::millesimes().await? {
                println!("{}", millesime.label());
                for url in &millesime.urls {
                    println!("  {url}");
                }
            }
        }
        DfiCommand::Fonctions(args) => {
            let db = args.connection.db_config()?;
            let geocoding = dfi::install_functions(&db, &args.schema, &args.parcelles).await?;
            if !quiet {
                println!(
                    "Fonctions installées dans le schéma {}{}",
                    args.schema,
                    match geocoding {
                        Some(table) => format!(" (géocodage sur {table})"),
                        None => " (sans le géocodage)".to_string(),
                    }
                );
            }
        }
    }
    Ok(ExitCode::SUCCESS)
}

impl ImportArgs {
    fn into_options(self) -> Result<ImportOptions> {
        let db = self.connection.db_config()?;
        if self.dep.is_some() {
            warn!("--dep est obsolète et ignoré : le département est déduit du nom des archives");
        }

        let cores = std::thread::available_parallelism().map_or(4, usize::from);
        Ok(ImportOptions {
            path: self.path.context("--path est requis")?,
            date: Date::parse_millesime(&self.date.context("--date est requis")?)?,
            schema: self.schema,
            layout: Config::load(&self.config)?.layout()?,
            srid: self.srid,
            precision: self.precision,
            jobs: self.jobs.unwrap_or(cores.min(16)).clamp(1, 64),
            drop_schema: self.drop_schema,
            drop_tables: self.drop_table,
            skip_indexes: self.skip_indexes,
            complete: self.complet,
            force: self.force,
            batch_archives: self.batch_size,
            db,
        })
    }
}

fn export(
    path: &std::path::Path,
    output: &std::path::Path,
    options: ExportOptions,
    jobs: Option<usize>,
    quiet: bool,
) -> Result<ExitCode> {
    // Options vérifiées avant d'ouvrir la première archive
    if options.precision.is_some_and(|p| p > 15) {
        bail!("--precision : 15 décimales au plus");
    }
    if let Some(srid) = options.srid {
        Reprojector::new(4326, srid).context("--srid")?;
    }

    let archives = import::find_archives(path)?;
    // Une archive = un sous-répertoire de sortie à son nom : deux archives de
    // même nom s'écraseraient
    let mut names: HashMap<&std::ffi::OsStr, &PathBuf> = HashMap::new();
    for archive in &archives {
        if let Some(name) = archive.file_name() {
            if let Some(other) = names.insert(name, archive) {
                bail!(
                    "deux archives portent le même nom ({} et {}) et s'écriraient au même \
                     endroit : exportez-les séparément, vers des répertoires distincts",
                    other.display(),
                    archive.display()
                );
            }
        }
    }

    // Les archives sont indépendantes : un fil d'exécution en prend une à la fois
    let jobs = jobs
        .or_else(|| std::thread::available_parallelism().ok().map(usize::from))
        .unwrap_or(1)
        .clamp(1, archives.len().max(1));
    let next = AtomicUsize::new(0);
    let done: Mutex<Vec<(usize, Result<geojson::ExportSummary>)>> = Mutex::new(Vec::new());
    std::thread::scope(|scope| {
        for _ in 0..jobs {
            scope.spawn(|| loop {
                let index = next.fetch_add(1, Ordering::Relaxed);
                let Some(archive) = archives.get(index) else {
                    break;
                };
                let result = geojson::export_archive(archive, output, &options);
                done.lock().expect("verrou d'export").push((index, result));
            });
        }
    });
    let mut done = done.into_inner().expect("verrou d'export");
    done.sort_by_key(|(index, _)| *index);

    let (mut features, mut files, mut rejected, mut failed) = (0, 0, 0, 0);
    let mut without_geometry = 0;
    for (index, result) in done {
        let archive = &archives[index];
        match result {
            Ok(summary) => {
                features += summary.features;
                files += summary.files.len();
                without_geometry += summary.without_geometry.len();
                for message in &summary.without_geometry {
                    debug!(
                        "{} : objet conservé sans son contour : {message}",
                        archive.display()
                    );
                }
                rejected += summary.rejected.len();
                for message in &summary.rejected {
                    debug!("{} : objet ignoré : {message}", archive.display());
                }
            }
            Err(error) => {
                failed += 1;
                warn!("échec : {} : {error:#}", archive.display());
            }
        }
    }
    if !quiet {
        println!(
            "{} archive(s) exportée(s) vers {} : {features} objets dans {files} fichiers",
            archives.len() - failed,
            output.display()
        );
        if without_geometry > 0 {
            println!(
                "{without_geometry} objet(s) identifié(s) au contour inexploitable, exporté(s) avec un simple point de position"
            );
        }
        if rejected > 0 {
            println!("{rejected} objet(s) ignoré(s) (sans identifiant et sans géométrie exploitable, ou hors du domaine de la projection)");
        }
        if failed > 0 {
            println!("{failed} archive(s) en échec");
        }
    }
    Ok(if failed == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

/// Met en forme le bilan d'un import
pub fn render_report(report: &ImportReport) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    let _ = writeln!(
        out,
        "Millésime {} : {} archives ({} intégrées, {} inchangées, {} en échec{}), \
         {} communes intégrées, {} inchangées, en {:.1} s",
        report.millesime,
        report.archives,
        report.archives_imported,
        report.archives_unchanged,
        report.failures.len(),
        if report.archives_not_integrated > 0 {
            format!(
                ", {} écartées avec leur commune",
                report.archives_not_integrated
            )
        } else {
            String::new()
        },
        report.communes_imported,
        report.communes_unchanged,
        report.duration_secs
    );

    let width = report
        .tables
        .keys()
        .map(String::len)
        .max()
        .unwrap_or(5)
        .max(5);
    let _ = writeln!(
        out,
        "\n  {:<width$}  {:>10}  {:>10}  {:>10}  {:>10}",
        "table", "créés", "modifiés", "supprimés", "inchangés"
    );
    for (name, stats) in &report.tables {
        let _ = writeln!(
            out,
            "  {name:<width$}  {:>10}  {:>10}  {:>10}  {:>10}",
            stats.created, stats.modified, stats.deleted, stats.unchanged
        );
    }
    out.push('\n');

    let repaired: u64 = report.tables.values().map(|s| s.repaired).sum();
    let conflicts: u64 = report.tables.values().map(|s| s.conflicts).sum();
    let replaced: u64 = report.tables.values().map(|s| s.replaced).sum();
    if replaced > 0 {
        let _ = writeln!(
            out,
            "{replaced} version(s) d'un import précédent du même millésime remplacée(s)"
        );
    }
    if repaired > 0 {
        let _ = writeln!(
            out,
            "{repaired} géométrie(s) invalide(s) corrigée(s) par PostGIS (détail avec -v)"
        );
    }
    if conflicts > 0 {
        let _ = writeln!(
            out,
            "{conflicts} objet(s) décrit(s) plusieurs fois avec des contenus différents (un exemplaire conservé)"
        );
    }
    if report.objects_without_geometry > 0 {
        let _ = writeln!(
            out,
            "{} objet(s) identifié(s) au contour inexploitable dans l'archive, conservé(s) avec un simple point de position (détail avec -v)",
            report.objects_without_geometry
        );
    }
    if report.archives_without_thf > 0 {
        let _ = writeln!(
            out,
            "{} archive(s) sans fichier THF de la DGFiP, lue(s) avec l'encodage par défaut (détail avec -v)",
            report.archives_without_thf
        );
    }
    if report.rejected_objects > 0 {
        let _ = writeln!(
            out,
            "{} objet(s) sans identifiant ignoré(s) car leur géométrie est inexploitable dans l'archive (détail avec -v)",
            report.rejected_objects
        );
    }
    if report.bad_values > 0 {
        let _ = writeln!(
            out,
            "{} valeur(s) d'attribut non convertible(s) dans le type demandé, remplacée(s) par NULL",
            report.bad_values
        );
        for (column, example) in &report.bad_value_examples {
            let _ = writeln!(out, "    {column} : par exemple « {example} »");
        }
    }
    if !report.missing_communes.is_empty() {
        let list = sample(&report.missing_communes);
        if report.missing_communes_closed {
            let _ = writeln!(
                out,
                "{} commune(s) absente(s) des données, close(s) à ce millésime : {list}",
                report.missing_communes.len()
            );
        } else {
            let _ = writeln!(
                out,
                "{} commune(s) connue(s) de la base sont absentes des données fournies ({list}). \
                 Si elles ont disparu (fusion de communes), relancez avec --complet pour clore leurs objets.",
                report.missing_communes.len()
            );
        }
    }
    if !report.failures.is_empty() {
        let _ = writeln!(
            out,
            "ATTENTION : {} archive(s) en échec ; {} commune(s) laissée(s) dans leur état précédent : {}",
            report.failures.len(),
            report.communes_not_updated.len(),
            sample(&report.communes_not_updated)
        );
    }
    out
}

fn sample(items: &[String]) -> String {
    let mut text = items.iter().take(8).cloned().collect::<Vec<_>>().join(", ");
    if items.len() > 8 {
        text.push_str(", …");
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn command_line_definition_is_consistent() {
        Cli::command().debug_assert();
    }

    #[test]
    fn import_is_the_default_command() {
        let cli = Cli::try_parse_from([
            "cadastre-pg",
            "-q",
            "--path",
            "x",
            "--date",
            "2025-01",
            "--complet",
        ])
        .unwrap();
        assert!(cli.command.is_none() && cli.quiet && cli.import.complet);
        assert_eq!(cli.import.schema, "cadastre");
        assert!(Cli::try_parse_from(["cadastre-pg", "--path", "x"]).is_err());
        assert!(Cli::try_parse_from(["cadastre-pg"]).is_err());
    }

    #[test]
    fn import_options_before_a_subcommand_are_refused() {
        let export = ["to-geojson", "--path", "x", "--output", "y"];
        let with = |before: &[&'static str]| {
            let args: Vec<&str> = ["cadastre-pg"]
                .into_iter()
                .chain(before.iter().copied())
                .chain(export)
                .collect();
            Cli::try_from_args(args)
        };
        // Sans cela, « --srid 4326 » serait accepté puis ignoré
        let error = with(&["--srid", "4326"]).err().unwrap().to_string();
        assert!(
            error.contains("--srid") && error.contains("to-geojson"),
            "{error}"
        );
        assert!(with(&["--schema", "x", "--complet"]).is_err());
        // Les options globales restent permises des deux côtés
        assert!(with(&["-v"]).is_ok());
        assert!(with(&[]).is_ok());
        // Après le nom de la sous-commande, ce sont les siennes
        let cli = Cli::try_from_args(
            ["cadastre-pg"]
                .into_iter()
                .chain(export)
                .chain(["--srid", "4326", "--jobs", "2"]),
        )
        .unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::ToGeojson {
                srid: Some(4326),
                jobs: Some(2),
                ..
            })
        ));
    }

    #[test]
    fn dfi_subcommands() {
        let parse = |args: &[&'static str]| {
            Cli::try_from_args(["cadastre-pg"].into_iter().chain(args.iter().copied()))
        };

        // Import : valeurs par défaut
        let Some(Command::Dfi(DfiCommand::Import(args))) =
            parse(&["dfi", "import"]).unwrap().command
        else {
            panic!("« dfi import » attendu");
        };
        assert_eq!(args.target.schema, "dfi");
        assert_eq!(args.target.parcelles, "cadastre.edi_parcelles");
        assert!(args.zips.is_empty() && !args.purge && !args.force && !args.unlogged);

        // Import : ses options, connexion comprise
        let Some(Command::Dfi(DfiCommand::Import(args))) = parse(&[
            "dfi",
            "import",
            "--schema",
            "x",
            "--zip",
            "a.zip",
            "--zip",
            "b.7z",
            "--jobs",
            "0",
            "--unlogged",
            "--host",
            "h",
        ])
        .unwrap()
        .command
        else {
            panic!("« dfi import » attendu");
        };
        let options = args.into_options().unwrap();
        assert_eq!(options.zips.len(), 2);
        assert_eq!(
            (options.schema.as_str(), options.jobs, options.unlogged),
            ("x", 1, true)
        );
        assert_eq!(options.db.host, "h");

        assert!(matches!(
            parse(&["dfi", "millesimes"]).unwrap().command,
            Some(Command::Dfi(DfiCommand::Millesimes))
        ));
        assert!(matches!(
            parse(&["dfi", "fonctions", "--parcelles", "a.b"])
                .unwrap()
                .command,
            Some(Command::Dfi(DfiCommand::Fonctions(_)))
        ));
        assert!(parse(&["dfi"]).is_err());
        // Un millésime se télécharge, une archive locale non
        assert!(parse(&["dfi", "import", "--millesime", "2026-10", "--zip", "a.zip"]).is_err());
        // Une option de connexion placée avant « dfi » serait acceptée puis ignorée
        let error = parse(&["--host", "h", "dfi", "import"])
            .err()
            .unwrap()
            .to_string();
        assert!(error.contains("--host") && error.contains("dfi"), "{error}");
        assert!(parse(&["-q", "dfi", "millesimes"]).is_ok());
    }

    #[test]
    fn export_checks_its_options_before_writing_anything() {
        let fixtures =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../edigeo/tests/fixtures");
        let output =
            std::env::temp_dir().join(format!("cadastre-pg-export-{}", std::process::id()));
        let run = |path: &std::path::Path, srid, precision| {
            export(
                path,
                &output,
                ExportOptions { srid, precision },
                Some(2),
                true,
            )
            .map_err(|error| format!("{error:#}"))
        };
        // Deux millésimes de la même feuille s'écriraient au même endroit
        assert!(run(&fixtures, None, None).unwrap_err().contains("même nom"));
        assert!(run(&fixtures.join("2024-01"), None, Some(16))
            .unwrap_err()
            .contains("15"));
        assert!(run(&fixtures.join("2024-01"), Some(9999), None)
            .unwrap_err()
            .contains("--srid"));
        assert!(!output.exists());

        assert!(run(&fixtures.join("2024-01"), Some(4326), None).is_ok());
        let written = std::fs::read_dir(&output).unwrap().count();
        std::fs::remove_dir_all(&output).unwrap();
        assert_eq!(written, 2);
    }

    #[test]
    fn global_flags_work_on_both_sides_of_the_subcommand() {
        for args in [
            [
                "cadastre-pg",
                "-q",
                "to-geojson",
                "--path",
                "x",
                "--output",
                "y",
            ],
            [
                "cadastre-pg",
                "to-geojson",
                "-q",
                "--path",
                "x",
                "--output",
                "y",
            ],
        ] {
            let cli = Cli::try_parse_from(args).unwrap();
            assert!(cli.quiet && cli.command.is_some());
        }
    }

    #[test]
    fn invalid_options_are_rejected_before_connecting() {
        let options = |extra: &[&str]| {
            let mut args = vec!["cadastre-pg", "--path", "x", "--date", "2025-01"];
            args.extend(extra);
            Cli::try_parse_from(args).unwrap().import.into_options()
        };
        assert!(options(&[]).is_ok());
        assert!(options(&["--ssl", "requier"]).is_err());
        assert!(options(&["--config", "inexistant.json"]).is_err());
        let bad_date = Cli::try_parse_from(["cadastre-pg", "--path", "x", "--date", "2025"])
            .unwrap()
            .import
            .into_options();
        assert!(bad_date.is_err());
    }
}
