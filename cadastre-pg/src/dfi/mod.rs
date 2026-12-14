//! Documents de filiation informatisés (DFI) des parcelles, publiés en open
//! data par la DGFiP : téléchargement sur data.gouv.fr et import dans
//! PostgreSQL, avec les fonctions SQL de parcours de la filiation et de
//! géocodage par la filiation.
//!
//! Chaque millésime DFI est un historique complet : l'import remplace le
//! précédent. Les tables sont chargées et indexées dans le schéma de travail
//! `<schéma>_import`, puis basculées dans le schéma cible en une transaction ;
//! les lectures ne sont jamais interrompues.

pub mod load;
pub mod parse;
pub mod source;

use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{bail, ensure, Context, Result};
use serde_json::json;
use tokio_postgres::Client;
use tracing::{info, warn};

use crate::db::DbConfig;
pub use parse::Stats;
pub use source::Millesime;

/// Paramètres de l'import DFI
#[derive(Debug, Clone)]
pub struct DfiOptions {
    /// Connexion
    pub db: DbConfig,
    /// Schéma cible
    pub schema: String,
    /// Table historisée des parcelles (`schema.table`, colonnes `id`,
    /// `geometry`, `valid_from`, `valid_to`) utilisée par le géocodage
    pub parcelles: String,
    /// Millésime à télécharger (`AAAA-MM`) ; le plus récent par défaut
    pub millesime: Option<String>,
    /// Archives locales, à la place du téléchargement
    pub zips: Vec<PathBuf>,
    /// Répertoire des téléchargements et des extractions 7z
    pub cache_dir: PathBuf,
    /// Fichiers départementaux chargés en parallèle
    pub jobs: usize,
    /// Réimporter des archives déjà importées
    pub force: bool,
    /// Accepter un millésime où des départements manquent
    pub allow_partial: bool,
    /// Tables non journalisées
    pub unlogged: bool,
    /// Supprimer en fin d'import les archives téléchargées et les extractions 7z
    pub purge: bool,
}

/// Bilan d'un import DFI
#[derive(Debug, Clone, Default)]
pub struct DfiReport {
    /// Schéma cible
    pub schema: String,
    /// Millésime importé, `AAAA-MM`
    pub millesime: String,
    /// Archives déjà importées : rien n'a été fait
    pub already_imported: bool,
    /// Fichiers départementaux chargés
    pub files: usize,
    /// Départements attendus mais absents des archives
    pub missing_deps: Vec<String>,
    /// Compteurs du chargement
    pub stats: Stats,
    /// Table des parcelles du géocodage, si la fonction est installée
    pub geocoding: Option<String>,
    /// Durées, en secondes
    pub download_secs: f64,
    /// Durée du chargement
    pub load_secs: f64,
    /// Durée de la création des index
    pub index_secs: f64,
    /// Durée totale
    pub total_secs: f64,
}

/// Millésimes référencés sur data.gouv.fr, du plus récent au plus ancien
pub async fn millesimes() -> Result<Vec<Millesime>> {
    let client = source::http_client()?;
    source::discover(&client).await
}

/// (Ré)installe les fonctions SQL sans réimporter les données. Renvoie la
/// table des parcelles du géocodage, ou `None` si elle est absente (la
/// fonction `geocode` n'est alors pas installée).
pub async fn install_functions(
    db: &DbConfig,
    schema: &str,
    parcelles: &str,
) -> Result<Option<String>> {
    load::check_schema(schema)?;
    load::parse_parcelles(parcelles)?;
    let mut client = db.connect().await?;
    let exists: bool = client
        .query_one(
            "SELECT to_regclass($1) IS NOT NULL",
            &[&format!("{schema}.filiation")],
        )
        .await?
        .get(0);
    ensure!(
        exists,
        "aucun import DFI dans le schéma {schema} : lancez d'abord « cadastre-pg dfi import »"
    );
    let parcelles = parcelles_table(&client, parcelles).await?;
    load::install_functions(&mut client, schema, parcelles.as_deref()).await?;
    Ok(parcelles)
}

async fn parcelles_table(client: &Client, parcelles: &str) -> Result<Option<String>> {
    let table = load::check_parcelles(client, parcelles).await?;
    if table.is_none() {
        warn!(
            "table {parcelles} absente ou sans colonnes id, geometry, valid_from, valid_to : \
             la fonction de géocodage n'est pas installée"
        );
    }
    Ok(table)
}

/// Importe un millésime DFI (téléchargé, ou fourni en archives locales) et
/// remplace l'import précédent du schéma.
pub async fn import(options: &DfiOptions) -> Result<DfiReport> {
    let schema = options.schema.as_str();
    load::check_schema(schema)?;
    load::parse_parcelles(&options.parcelles)?;
    ensure!(options.jobs >= 1, "--jobs doit valoir au moins 1");
    ensure!(
        options.zips.is_empty() || options.millesime.is_none(),
        "--millesime et --zip sont incompatibles"
    );

    let mut client = options.db.connect().await?;
    load::lock(&client, schema).await?;
    let result = import_locked(&mut client, options).await;
    if let Err(error) = load::unlock(&client, schema).await {
        warn!("verrou de l'import non libéré : {error:#}");
    }
    result
}

async fn import_locked(client: &mut Client, options: &DfiOptions) -> Result<DfiReport> {
    let total = Instant::now();
    let schema = options.schema.as_str();
    let started_at: String = client.query_one("SELECT now()::text", &[]).await?.get(0);
    let parcelles = parcelles_table(client, &options.parcelles).await?;
    let mut report = DfiReport {
        schema: schema.to_string(),
        geocoding: parcelles.clone(),
        ..DfiReport::default()
    };
    let last = if options.force {
        None
    } else {
        load::last_import(client, schema).await?
    };

    // 1. Archives
    let t = Instant::now();
    let mut sources = Vec::new();
    let (archives, download_dir) = if options.zips.is_empty() {
        let http = source::http_client()?;
        let available = source::discover(&http).await?;
        let millesime = match &options.millesime {
            None => available
                .first()
                .cloned()
                .context("aucun millésime publié")?,
            Some(label) => available
                .iter()
                .find(|m| &m.label() == label)
                .cloned()
                .with_context(|| {
                    let known: Vec<String> = available.iter().map(|m| m.label()).collect();
                    format!(
                        "millésime {label} introuvable (disponibles : {})",
                        known.join(", ")
                    )
                })?,
        };
        info!(
            "millésime {} : {} archive(s)",
            millesime.label(),
            millesime.urls.len()
        );
        let dir = options.cache_dir.join(millesime.label());
        let remotes = source::open(&http, &millesime).await?;
        sources = remotes.iter().map(|r| r.source.clone()).collect();
        // Les archives publiées sont celles de l'import en place : inutile de
        // les télécharger pour le constater
        if let Some(last) = &last {
            if source::same_sources(&last.sources, &sources) {
                report.millesime = last.millesime.clone();
                report.already_imported = true;
                if options.purge {
                    // Archives laissées par un import précédent sans --purge
                    let cached: Vec<PathBuf> = std::fs::read_dir(&dir)
                        .map(|entries| entries.flatten().map(|e| e.path()).collect())
                        .unwrap_or_default();
                    purge_or_warn(&cached, Some(&dir), &options.cache_dir.join("7z"));
                }
                report.total_secs = total.elapsed().as_secs_f64();
                return Ok(report);
            }
        }
        (source::download(remotes, &dir).await?, Some(dir))
    } else {
        (options.zips.clone(), None)
    };
    report.download_secs = t.elapsed().as_secs_f64();

    load_archives(
        client,
        options,
        &Archives {
            paths: &archives,
            sources: &sources,
            last: last.as_ref(),
        },
        parcelles.as_deref(),
        &started_at,
        &mut report,
    )
    .await?;
    if options.purge {
        purge_or_warn(
            &archives,
            download_dir.as_deref(),
            &options.cache_dir.join("7z"),
        );
    }
    report.total_secs = total.elapsed().as_secs_f64();
    Ok(report)
}

/// Les archives à charger et ce qu'on sait de leur provenance
struct Archives<'a> {
    /// Fichiers locaux
    paths: &'a [PathBuf],
    /// Leur description par le serveur (vide pour des archives `--zip`)
    sources: &'a [source::Source],
    /// L'import en place dans le schéma, sauf avec `--force`
    last: Option<&'a load::LastImport>,
}

async fn load_archives(
    client: &mut Client,
    options: &DfiOptions,
    input: &Archives<'_>,
    parcelles: Option<&str>,
    started_at: &str,
    report: &mut DfiReport,
) -> Result<()> {
    let schema = options.schema.as_str();
    let archives = input.paths;

    // 2. Inventaire
    let empreinte = {
        let archives = archives.to_vec();
        tokio::task::spawn_blocking(move || source::fingerprint(&archives)).await??
    };
    if let Some(last) = input.last.filter(|last| last.empreinte == empreinte) {
        // Même contenu sous une autre description (archives locales, en-têtes
        // du serveur modifiés) : la prochaine fois, pas de téléchargement
        if !input.sources.is_empty() && last.sources != input.sources {
            load::record_sources(client, schema, last.import_id, input.sources).await?;
        }
        report.millesime = last.millesime.clone();
        report.already_imported = true;
        return Ok(());
    }
    let members = {
        let (archives, work_dir) = (archives.to_vec(), options.cache_dir.join("7z"));
        tokio::task::spawn_blocking(move || source::list_members(&archives, &work_dir)).await??
    };
    let (annee, mois) = source::millesime_of_members(&members)?;
    report.millesime = format!("{annee:04}-{mois:02}");
    let millesime = format!("{annee:04}-{mois:02}-01");
    report.missing_deps = source::missing_deps(&members);
    report.files = members.len();
    let size: u64 = members.iter().map(|m| m.size).sum();
    info!(
        "situation {annee:04}-{mois:02} : {} fichiers départementaux, {:.2} Go décompressés",
        members.len(),
        size as f64 / 1e9
    );
    if !report.missing_deps.is_empty() {
        let message = format!(
            "départements absents des archives : {}",
            report.missing_deps.join(", ")
        );
        if options.allow_partial {
            warn!("{message}");
        } else {
            bail!("{message} (--allow-partial pour importer quand même)");
        }
    }

    // 3. Chargement
    let t = Instant::now();
    load::prepare_stage(client, schema, options.unlogged).await?;
    info!("chargement ({} connexions)…", options.jobs);
    report.stats = load::load_all(&options.db, schema, members, options.jobs).await?;
    report.load_secs = t.elapsed().as_secs_f64();

    // 4. Index
    let t = Instant::now();
    info!("index et statistiques…");
    load::build_indexes(&options.db, schema).await?;
    report.index_secs = t.elapsed().as_secs_f64();

    // 5. Bascule
    let stats = &report.stats;
    let journal = json!({
        "archives": archives.iter().map(|p| p.file_name().map(|n| n.to_string_lossy())).collect::<Vec<_>>(),
        "fichiers": report.files,
        "departements_absents": report.missing_deps,
        "lignes": stats.lignes,
        "mouvements": stats.mouvements,
        "filiations": stats.filiations,
        "mouvements_sans_mere": stats.sans_mere,
        "mouvements_sans_fille": stats.sans_fille,
        "mouvements_vides": stats.vides,
        "max_parcelles_par_ligne": stats.max_cellules,
        "date_min": stats.date_min.map(parse::format_pg_date),
        "date_max": stats.date_max.map(parse::format_pg_date),
        "geocodage": parcelles,
        "sources": input.sources,
        "unlogged": options.unlogged,
        "secondes": {
            "telechargement": round1(report.download_secs),
            "chargement": round1(report.load_secs),
            "index": round1(report.index_secs),
        },
    });
    load::swap(
        client,
        schema,
        parcelles,
        &load::ImportRecord {
            millesime: &millesime,
            empreinte: &empreinte,
            started_at,
            report: &journal,
        },
    )
    .await
}

/// Purge après un import en place : un échec du ménage ne le remet pas en cause.
fn purge_or_warn(archives: &[PathBuf], download_dir: Option<&Path>, seven_zip_dir: &Path) {
    if let Err(error) = purge(archives, download_dir, seven_zip_dir) {
        warn!("archives non supprimées : {error:#}");
    }
}

/// Supprime les archives téléchargées (jamais celles fournies avec `--zip`)
/// et les extractions 7z de ces archives.
fn purge(archives: &[PathBuf], download_dir: Option<&Path>, seven_zip_dir: &Path) -> Result<()> {
    for archive in archives {
        if source::is_seven_zip(archive)? {
            let dir = source::seven_zip_dir(archive, seven_zip_dir)?;
            if dir.exists() {
                std::fs::remove_dir_all(&dir)
                    .with_context(|| format!("suppression de {}", dir.display()))?;
            }
        }
    }
    if let Some(dir) = download_dir {
        if dir.exists() {
            std::fs::remove_dir_all(dir)
                .with_context(|| format!("suppression de {}", dir.display()))?;
            info!("archives téléchargées supprimées ({})", dir.display());
        }
    }
    // Répertoires devenus vides : laissés en place s'ils contiennent autre chose
    let _ = std::fs::remove_dir(seven_zip_dir);
    if let Some(cache_dir) = seven_zip_dir.parent() {
        let _ = std::fs::remove_dir(cache_dir);
    }
    Ok(())
}

fn round1(x: f64) -> f64 {
    (x * 10.0).round() / 10.0
}

/// Met en forme le bilan d'un import DFI
pub fn render_report(report: &DfiReport) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    if report.already_imported {
        let _ = writeln!(
            out,
            "DFI {} : ces archives sont déjà importées dans le schéma {} (--force pour réimporter)",
            report.millesime, report.schema
        );
        return out;
    }
    let s = &report.stats;
    let _ = writeln!(
        out,
        "DFI {} importés dans le schéma {} en {:.1} s (téléchargement {:.1} s, chargement {:.1} s, index {:.1} s)",
        report.millesime, report.schema, report.total_secs, report.download_secs, report.load_secs, report.index_secs
    );
    let _ = writeln!(
        out,
        "  {} fichiers départementaux, {} mouvements, {} liens de filiation",
        report.files, s.mouvements, s.filiations
    );
    if let (Some(min), Some(max)) = (s.date_min, s.date_max) {
        let _ = writeln!(
            out,
            "  validations du {} au {}",
            parse::format_pg_date(min),
            parse::format_pg_date(max)
        );
    }
    let _ = writeln!(
        out,
        "  {} mouvement(s) sans mère (domaine non cadastré), {} sans fille (domaine public), {} vide(s)",
        s.sans_mere, s.sans_fille, s.vides
    );
    if !report.missing_deps.is_empty() {
        let _ = writeln!(
            out,
            "  départements absents : {}",
            report.missing_deps.join(", ")
        );
    }
    match &report.geocoding {
        Some(table) => {
            let _ = writeln!(out, "  géocodage par la filiation sur {table}");
        }
        None => {
            let _ = writeln!(
                out,
                "  fonction de géocodage non installée (table des parcelles absente)"
            );
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn purge_removes_downloads_and_their_extractions_only() {
        let root =
            std::env::temp_dir().join(format!("cadastre-pg-dfi-purge-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let cache = root.join("cache");
        let (downloads, seven) = (cache.join("2026-10"), cache.join("7z"));
        std::fs::create_dir_all(&downloads).unwrap();
        // Archive 7z téléchargée et son extraction
        let archive = downloads.join("livraison_7z");
        std::fs::write(&archive, b"7z\xbc\xaf\x27\x1c suite").unwrap();
        let extraction = source::seven_zip_dir(&archive, &seven).unwrap();
        std::fs::create_dir_all(&extraction).unwrap();
        std::fs::write(extraction.join("dfiano-dep900-01102026.txt"), b"x").unwrap();
        // Archive locale (--zip), plus courte qu'une signature : jamais supprimée
        let local = root.join("local.zip");
        std::fs::write(&local, b"PK").unwrap();

        purge(&[archive, local.clone()], Some(&downloads), &seven).unwrap();
        assert!(!cache.exists(), "le cache vide devait disparaître");
        assert!(local.exists());

        // Un cache qui contient autre chose reste en place
        std::fs::create_dir_all(&downloads).unwrap();
        std::fs::write(cache.join("autre"), b"x").unwrap();
        purge(&[], Some(&downloads), &seven).unwrap();
        assert!(!downloads.exists() && cache.join("autre").exists());

        std::fs::remove_dir_all(&root).unwrap();
    }
}
