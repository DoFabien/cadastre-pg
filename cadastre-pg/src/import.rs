//! Import d'un millésime EDIGEO dans PostGIS, avec historique
//!
//! Déroulement :
//!
//! 1. les archives sont regroupées par commune, puis en lots de communes ;
//! 2. pour chaque lot, les communes dont les archives sont inchangées depuis
//!    le dernier import sont ignorées ; les autres sont relues en entier,
//!    converties en parallèle et chargées dans des tables de transit ;
//! 3. le lot est fusionné dans les tables versionnées en une transaction
//!    ([`crate::db::merge`]).
//!
//! Un import interrompu peut être relancé tel quel : les lots déjà intégrés
//! sont reconnus et ignorés.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use anyhow::{bail, Context, Result};
use bytes::Bytes;
use edigeo::ArchiveName;
use futures::{pin_mut, SinkExt, StreamExt};
use serde::Serialize;
use tokio_postgres::Client;
use tracing::{debug, info, warn};

use crate::config::{validate_identifier, Layout};
use crate::date::Date;
use crate::db::merge::{self, ArchiveRecord, Batch, TableStats};
use crate::db::schema::{self, staging_columns, staging_name};
use crate::db::{qualified, quote, DbConfig};
use crate::record::{ArchiveRows, Encoder};
use crate::reproject::{default_precision, Reprojector};

/// Paramètres d'un import
#[derive(Debug, Clone)]
pub struct ImportOptions {
    /// Archive `.tar.bz2` ou répertoire (parcouru récursivement)
    pub path: PathBuf,
    /// Millésime des données
    pub date: Date,
    /// Schéma PostgreSQL cible
    pub schema: String,
    /// Tables et colonnes à alimenter
    pub layout: Layout,
    /// Système de coordonnées des tables
    pub srid: u32,
    /// Décimales des coordonnées (défaut : selon le SRID)
    pub precision: Option<u8>,
    /// Archives traitées en parallèle
    pub jobs: usize,
    /// Supprimer le schéma avant l'import
    pub drop_schema: bool,
    /// Supprimer les tables de la configuration avant l'import
    pub drop_tables: bool,
    /// Ne pas créer les index de consultation
    pub skip_indexes: bool,
    /// Les données fournies sont complètes pour leurs départements : les
    /// communes connues mais absentes sont closes
    pub complete: bool,
    /// Retraiter aussi les communes dont les archives sont inchangées
    pub force: bool,
    /// Nombre approximatif d'archives par lot
    pub batch_archives: usize,
    /// Connexion
    pub db: DbConfig,
}

/// Archive qui n'a pas pu être importée
#[derive(Debug, Clone, Serialize)]
pub struct Failure {
    /// Fichier concerné
    pub archive: String,
    /// Raison
    pub error: String,
}

/// Bilan d'un import
#[derive(Debug, Default, Serialize)]
pub struct ImportReport {
    /// Millésime importé
    pub millesime: String,
    /// Archives trouvées
    pub archives: usize,
    /// Archives lues et intégrées
    pub archives_imported: usize,
    /// Archives ignorées car inchangées depuis le dernier import
    pub archives_unchanged: usize,
    /// Archives lisibles mais non intégrées : une autre archive de leur commune
    /// est en échec, et une commune n'est jamais mise à jour à moitié
    pub archives_not_integrated: usize,
    /// Communes intégrées
    pub communes_imported: usize,
    /// Communes ignorées car inchangées
    pub communes_unchanged: usize,
    /// Archives en échec
    pub failures: Vec<Failure>,
    /// Communes laissées en l'état parce qu'une de leurs archives est en échec
    pub communes_not_updated: Vec<String>,
    /// Objets identifiés (parcelles, sections…) dont le contour est inexploitable
    /// dans l'archive : conservés avec un simple point de position (ou sans
    /// géométrie si l'archive ne donne aucune coordonnée)
    pub objects_without_geometry: usize,
    /// Objets anonymes écartés parce que leur contour est inexploitable
    pub rejected_objects: usize,
    /// Archives intégrées sans fichier THF, lues avec l'encodage par défaut
    pub archives_without_thf: usize,
    /// Attributs non convertibles dans le type demandé (remplacés par NULL)
    pub bad_values: usize,
    /// Colonnes concernées (`table.colonne`), avec un exemple de valeur refusée
    pub bad_value_examples: BTreeMap<String, String>,
    /// Bilan par table
    pub tables: BTreeMap<String, TableStats>,
    /// Communes connues de la base mais absentes des données fournies
    pub missing_communes: Vec<String>,
    /// Les communes absentes ont-elles été closes (`--complet`) ?
    pub missing_communes_closed: bool,
    /// Durée en secondes
    pub duration_secs: f64,
}

impl ImportReport {
    /// L'import est-il complet (aucune archive en échec) ?
    pub fn is_success(&self) -> bool {
        self.failures.is_empty()
    }
}

/// Archive à importer
#[derive(Debug, Clone)]
struct ArchiveFile {
    path: PathBuf,
    /// Nom du fichier
    name: String,
    archive: ArchiveName,
}

/// Recherche les archives EDIGEO sous `path`
pub fn find_archives(path: &Path) -> Result<Vec<PathBuf>> {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
        let entries =
            std::fs::read_dir(dir).with_context(|| format!("lecture de {}", dir.display()))?;
        for entry in entries {
            let path = entry?.path();
            if path.is_dir() {
                walk(&path, out)?;
            } else if is_archive(&path) {
                out.push(path);
            }
        }
        Ok(())
    }
    fn is_archive(path: &Path) -> bool {
        path.file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.to_ascii_lowercase().ends_with(".tar.bz2"))
    }

    let mut archives = Vec::new();
    if path.is_dir() {
        walk(path, &mut archives)?;
        archives.sort();
    } else if path.is_file() {
        archives.push(path.to_path_buf());
    } else {
        bail!("{} : fichier ou répertoire introuvable", path.display());
    }
    if archives.is_empty() {
        bail!(
            "{} : aucune archive EDIGEO (.tar.bz2) trouvée",
            path.display()
        );
    }
    Ok(archives)
}

/// Département d'une commune : 3 caractères outre-mer, 2 sinon
fn departement_of(commune: &str) -> &str {
    let len = if commune.starts_with("97") || commune.starts_with("98") {
        3
    } else {
        2
    };
    &commune[..len.min(commune.len())]
}

/// Connexions réservées au chargement, une par tâche parallèle
struct Connections(Mutex<Vec<Client>>);

impl Connections {
    fn take(&self) -> Client {
        self.0
            .lock()
            .unwrap()
            .pop()
            .expect("une connexion par tâche parallèle")
    }
    fn give_back(&self, client: Client) {
        self.0.lock().unwrap().push(client);
    }
}

/// Importe un millésime
pub async fn run(options: &ImportOptions) -> Result<ImportReport> {
    let started = Instant::now();
    validate_identifier(&options.schema, "nom de schéma")?;
    let layout = &options.layout;
    let schema = options.schema.as_str();
    let precision = options
        .precision
        .unwrap_or_else(|| default_precision(options.srid));
    if precision > 15 {
        bail!("précision {precision} invalide (15 décimales au plus)");
    }
    // Échoue tout de suite si le système cible n'est pas géré
    Reprojector::new(2154, options.srid)?;
    let jobs = options.jobs.max(1);

    let mut report = ImportReport {
        millesime: options.date.to_string(),
        tables: layout
            .tables
            .iter()
            .map(|t| (t.name.clone(), TableStats::default()))
            .collect(),
        ..Default::default()
    };

    // Inventaire des archives, par commune
    let paths = find_archives(&options.path)?;
    report.archives = paths.len();
    let mut by_commune: BTreeMap<String, Vec<ArchiveFile>> = BTreeMap::new();
    let mut sheets: HashMap<(String, String), PathBuf> = HashMap::new();
    for path in paths {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let Some(archive) = ArchiveName::from_path(&path) else {
            report.failures.push(Failure {
                archive: path.display().to_string(),
                error: "nom d'archive non reconnu (attendu : edigeo-<commune><section><feuille>.tar.bz2), \
                        la commune ne peut pas être déterminée"
                    .into(),
            });
            continue;
        };
        let key = (archive.commune.clone(), archive.feuille.clone());
        if let Some(other) = sheets.insert(key, path.clone()) {
            bail!(
                "la feuille {} est fournie deux fois ({} et {}). Un import porte sur un seul \
                 millésime et une seule variante de projection.",
                archive.feuille,
                other.display(),
                path.display()
            );
        }
        by_commune
            .entry(archive.commune.clone())
            .or_default()
            .push(ArchiveFile {
                path,
                name,
                archive,
            });
    }
    // Rien d'exploitable : inutile de toucher à la base
    if by_commune.is_empty() {
        report.duration_secs = started.elapsed().as_secs_f64();
        return Ok(report);
    }

    // Base de données : un seul import à la fois par schéma
    let mut client = options.db.connect().await?;
    schema::lock(&client, schema).await?;
    let result = import_locked(
        options,
        &mut client,
        precision,
        jobs,
        report,
        by_commune,
        started,
    )
    .await;
    // Le verrou est rendu tout de suite, sans attendre que le serveur constate
    // la fermeture de la connexion
    if let Err(error) = schema::unlock(&client, schema).await {
        debug!("verrou du schéma non libéré explicitement : {error}");
    }
    result
}

/// Corps de l'import, verrou du schéma tenu par `client`
async fn import_locked(
    options: &ImportOptions,
    client: &mut Client,
    precision: u8,
    jobs: usize,
    mut report: ImportReport,
    by_commune: BTreeMap<String, Vec<ArchiveFile>>,
    started: Instant,
) -> Result<ImportReport> {
    let layout = &options.layout;
    let schema = options.schema.as_str();
    let input_communes: Vec<String> = by_commune.keys().cloned().collect();
    // Archives en échec dont le nom ne donne pas la commune : les seules à rendre
    // incertaine l'absence d'une commune (les autres échecs sont rattachés à une
    // commune présente dans les données, qui n'est donc pas « absente »)
    let unattributed_failures = report.failures.len();
    let archive_count: usize = by_commune.values().map(Vec::len).sum();

    schema::prepare(
        client,
        schema,
        layout,
        schema::Prepare {
            srid: options.srid,
            precision,
            drop_schema: options.drop_schema,
            drop_tables: options.drop_tables,
        },
    )
    .await?;
    let started_at: String = client.query_one("SELECT now()::text", &[]).await?.get(0);
    let date = options.date.to_string();

    // L'historique se construit dans l'ordre chronologique. Le registre des
    // communes garde aussi le millésime de clôture de celles qui ont disparu.
    let archives_table = qualified(schema, schema::ARCHIVES);
    let communes_table = qualified(schema, schema::COMMUNES);
    let newer = client
        .query(
            &format!(
                "SELECT commune, millesime::text, closed FROM {communes_table}
                 WHERE commune = ANY($1) AND millesime > $2::text::date
                 ORDER BY commune LIMIT 1"
            ),
            &[&input_communes, &date],
        )
        .await?;
    if let Some(row) = newer.first() {
        let (commune, millesime): (String, String) = (row.get(0), row.get(1));
        let state = if row.get::<_, bool>(2) {
            format!("la commune {commune} a été close au millésime {millesime}")
        } else {
            format!("{millesime} pour la commune {commune}")
        };
        bail!(
            "le schéma « {schema} » contient déjà un millésime plus récent ({state}) : \
             les millésimes doivent être importés dans l'ordre chronologique"
        );
    }

    schema::create_staging(client, schema, layout).await?;
    let jobs = jobs.min(archive_count).max(1);
    let mut connections = Vec::with_capacity(jobs);
    for _ in 0..jobs {
        connections.push(options.db.connect().await?);
    }
    let connections = Arc::new(Connections(Mutex::new(connections)));
    let encoder = Arc::new(Encoder::new(layout.clone(), options.srid, precision));
    let copy_statements: Arc<Vec<String>> = Arc::new(
        layout
            .tables
            .iter()
            .map(|table| {
                let columns: Vec<String> =
                    staging_columns(table).iter().map(|c| quote(c)).collect();
                format!(
                    "COPY {} ({}) FROM STDIN",
                    qualified(schema, &staging_name(&table.name)),
                    columns.join(", ")
                )
            })
            .collect(),
    );

    // Lots de communes
    let mut batches: Vec<Vec<(String, Vec<ArchiveFile>)>> = vec![Vec::new()];
    let mut size = 0;
    for (commune, files) in by_commune {
        if size > 0 && size + files.len() > options.batch_archives.max(1) {
            batches.push(Vec::new());
            size = 0;
        }
        size += files.len();
        batches.last_mut().unwrap().push((commune, files));
    }
    batches.retain(|b| !b.is_empty());

    let batch_count = batches.len();
    for (batch_index, batch) in batches.into_iter().enumerate() {
        let batch_started = Instant::now();
        let files: Vec<ArchiveFile> = batch.iter().flat_map(|(_, f)| f.iter().cloned()).collect();
        let communes: Vec<String> = batch.iter().map(|(c, _)| c.clone()).collect();

        // Empreintes des fichiers
        let checksums: Vec<Result<String, String>> = futures::stream::iter(files.iter().cloned())
            .map(|file| async move {
                tokio::task::spawn_blocking(move || file_checksum(&file.path))
                    .await
                    .map_err(|e| e.to_string())
                    .and_then(|r| r.map_err(|e| format!("{e:#}")))
            })
            .buffered(jobs)
            .collect()
            .await;

        let failures_before = report.failures.len();
        let mut failed_communes: BTreeSet<String> = BTreeSet::new();
        let mut current: BTreeMap<String, BTreeSet<(String, String)>> = BTreeMap::new();
        let mut records: Vec<ArchiveRecord> = Vec::new();
        for (file, checksum) in files.iter().zip(&checksums) {
            match checksum {
                Ok(checksum) => {
                    current
                        .entry(file.archive.commune.clone())
                        .or_default()
                        .insert((file.name.clone(), checksum.clone()));
                    records.push(ArchiveRecord {
                        commune: file.archive.commune.clone(),
                        name: file.name.clone(),
                        checksum: checksum.clone(),
                    });
                }
                Err(error) => {
                    failed_communes.insert(file.archive.commune.clone());
                    report.failures.push(Failure {
                        archive: file.path.display().to_string(),
                        error: error.clone(),
                    });
                }
            }
        }

        // Communes déjà à jour
        let mut known: BTreeMap<String, BTreeSet<(String, String)>> = BTreeMap::new();
        for row in client
            .query(
                &format!(
                    "SELECT commune, name, checksum FROM {archives_table} WHERE commune = ANY($1)"
                ),
                &[&communes],
            )
            .await?
        {
            known
                .entry(row.get(0))
                .or_default()
                .insert((row.get(1), row.get(2)));
        }
        let unchanged: BTreeSet<String> = communes
            .iter()
            .filter(|c| {
                !options.force
                    && !failed_communes.contains(*c)
                    && known.get(*c).is_some_and(|k| Some(k) == current.get(*c))
            })
            .cloned()
            .collect();

        // Conversion et chargement des autres
        let to_load: Vec<ArchiveFile> = files
            .iter()
            .filter(|f| {
                !unchanged.contains(&f.archive.commune)
                    && !failed_communes.contains(&f.archive.commune)
            })
            .cloned()
            .collect();
        let mut results = futures::stream::iter(to_load)
            .map(|file| {
                let encoder = Arc::clone(&encoder);
                let connections = Arc::clone(&connections);
                let statements = Arc::clone(&copy_statements);
                async move {
                    let result = load_archive(&file, encoder, &connections, &statements).await;
                    (file, result)
                }
            })
            .buffer_unordered(jobs);

        // Une erreur de base de données arrête l'import sans attendre le reste du lot
        let mut loaded: Vec<(ArchiveFile, ArchiveRows)> = Vec::new();
        while let Some((file, result)) = results.next().await {
            match result.with_context(|| format!("chargement de {}", file.path.display()))? {
                Ok(rows) => loaded.push((file, rows)),
                Err(error) => {
                    warn!(archive = %file.path.display(), "archive en échec : {error}");
                    failed_communes.insert(file.archive.commune.clone());
                    report.failures.push(Failure {
                        archive: file.path.display().to_string(),
                        error,
                    });
                }
            }
        }
        drop(results);

        // Le bilan ne porte que sur les communes effectivement intégrées
        let read = loaded.len();
        loaded.sort_by(|a, b| a.0.name.cmp(&b.0.name));
        for (file, rows) in &loaded {
            if failed_communes.contains(&file.archive.commune) {
                continue;
            }
            report.bad_values += rows.bad_values;
            for (column, example) in &rows.bad_value_examples {
                report
                    .bad_value_examples
                    .entry(column.clone())
                    .or_insert_with(|| example.clone());
            }
            report.objects_without_geometry += rows.without_geometry.len();
            for message in &rows.without_geometry {
                debug!(archive = %file.name, "objet conservé sans son contour : {message}");
            }
            if rows.thf_missing {
                report.archives_without_thf += 1;
                debug!(archive = %file.name, "archive sans fichier THF, lue avec l'encodage par défaut");
            }
            report.rejected_objects += rows.rejected.len();
            for message in &rows.rejected {
                debug!(archive = %file.name, "objet ignoré : {message}");
            }
        }
        drop(loaded);

        // Fusion : uniquement les communes entièrement lues
        let scope: Vec<String> = communes
            .iter()
            .filter(|c| !unchanged.contains(*c) && !failed_communes.contains(*c))
            .cloned()
            .collect();
        records
            .retain(|r| !unchanged.contains(&r.commune) && !failed_communes.contains(&r.commune));
        let unchanged: Vec<String> = unchanged.into_iter().collect();
        let (stats, repaired) = merge::merge(
            client,
            schema,
            layout,
            &Batch {
                date: options.date,
                communes: &scope,
                archives: &records,
                unchanged_communes: &unchanged,
            },
        )
        .await?;

        for message in &repaired {
            debug!("géométrie corrigée : {message}");
        }
        let mut changes = TableStats::default();
        for (table, table_stats) in layout.tables.iter().zip(&stats) {
            if table_stats.conflicts > 0 {
                let examples = merge::conflict_examples(client, schema, table, &scope).await?;
                warn!(
                    table = %table.name,
                    "{} objet(s) décrit(s) plusieurs fois avec des contenus différents, un seul \
                     exemplaire conservé (ex. {})",
                    table_stats.conflicts,
                    examples.join(" ; ")
                );
            }
            report.tables.get_mut(&table.name).unwrap().add(table_stats);
            changes.add(table_stats);
        }
        schema::truncate_staging(client, schema, layout).await?;

        report.archives_imported += records.len();
        report.archives_unchanged += files
            .iter()
            .filter(|f| unchanged.contains(&f.archive.commune))
            .count();
        // Archives lisibles d'une commune écartée parce qu'une autre a échoué
        report.archives_not_integrated += files
            .iter()
            .filter(|f| failed_communes.contains(&f.archive.commune))
            .count()
            - (report.failures.len() - failures_before);
        report.communes_imported += scope.len();
        report.communes_unchanged += unchanged.len();
        report
            .communes_not_updated
            .extend(failed_communes.iter().cloned());

        info!(
            "lot {}/{} : {} communes ({} à {}), {} archives lues, {} communes inchangées ; \
             +{} créés, ~{} modifiés, -{} supprimés en {:.1?}",
            batch_index + 1,
            batch_count,
            communes.len(),
            communes.first().map(String::as_str).unwrap_or(""),
            communes.last().map(String::as_str).unwrap_or(""),
            read,
            unchanged.len(),
            changes.created,
            changes.modified,
            changes.deleted,
            batch_started.elapsed()
        );
    }

    // Communes connues de la base mais absentes des données fournies, dans
    // les départements importés (fusions de communes)
    let departements: BTreeSet<&str> = input_communes.iter().map(|c| departement_of(c)).collect();
    let input_set: BTreeSet<&str> = input_communes.iter().map(String::as_str).collect();
    report.missing_communes = client
        .query(
            &format!(
                "SELECT commune FROM {communes_table}
                 WHERE NOT closed AND millesime <= $1::text::date ORDER BY commune"
            ),
            &[&date],
        )
        .await?
        .iter()
        .map(|row| row.get::<_, String>(0))
        .filter(|c| departements.contains(departement_of(c)) && !input_set.contains(c.as_str()))
        .collect();

    report.duration_secs = started.elapsed().as_secs_f64();
    let tx = client.transaction().await?;
    if !report.missing_communes.is_empty() {
        if options.complete && unattributed_failures == 0 {
            let closed =
                merge::close_communes(&tx, schema, layout, &report.missing_communes, options.date)
                    .await?;
            for (table, closed) in layout.tables.iter().zip(closed) {
                report.tables.get_mut(&table.name).unwrap().deleted += closed;
            }
            report.missing_communes_closed = true;
        } else if options.complete {
            warn!(
                "--complet ignoré : {unattributed_failures} archive(s) au nom non reconnu, \
                 impossible d'affirmer que les {} communes absentes ont disparu",
                report.missing_communes.len()
            );
        }
    }
    let imports_table = qualified(schema, schema::IMPORTS);
    let import_id: i64 = tx
        .query_one(
            &format!(
                "INSERT INTO {imports_table} (millesime, started_at, version, report)
             VALUES ($1::text::date, $2::text::timestamptz, $3, $4::text::jsonb)
             RETURNING import_id"
            ),
            &[
                &date,
                &started_at,
                &env!("CARGO_PKG_VERSION"),
                &serde_json::to_string(&report)?,
            ],
        )
        .await?
        .get(0);
    tx.commit().await?;

    schema::drop_staging(client, schema, layout).await?;
    if !options.skip_indexes {
        info!("création des index");
        schema::create_indexes(client, schema, layout).await?;
    }

    // Le journal porte la durée complète, index compris
    report.duration_secs = started.elapsed().as_secs_f64();
    client
        .execute(
            &format!(
                "UPDATE {imports_table} SET report = $2::text::jsonb, finished_at = now()
                 WHERE import_id = $1"
            ),
            &[&import_id, &serde_json::to_string(&report)?],
        )
        .await?;
    Ok(report)
}

fn file_checksum(path: &Path) -> Result<String> {
    let mut hasher = blake3::Hasher::new();
    let mut file =
        std::fs::File::open(path).with_context(|| format!("ouverture de {}", path.display()))?;
    std::io::copy(&mut file, &mut hasher)
        .with_context(|| format!("lecture de {}", path.display()))?;
    Ok(hasher.finalize().to_hex().to_string())
}

/// Convertit une archive et charge ses lignes dans les tables de transit.
///
/// Erreur externe : problème de base de données (fatal). Erreur interne :
/// archive inexploitable (l'import continue sans sa commune).
async fn load_archive(
    file: &ArchiveFile,
    encoder: Arc<Encoder>,
    connections: &Connections,
    copy_statements: &[String],
) -> Result<Result<ArchiveRows, String>> {
    let (path, archive, name) = (file.path.clone(), file.archive.clone(), file.name.clone());
    let converted = tokio::task::spawn_blocking(move || -> Result<ArchiveRows> {
        let parsed = edigeo::parse(&path)?;
        encoder.encode(&parsed, &archive, &name)
    })
    .await;
    let mut rows = match converted {
        Ok(Ok(rows)) => rows,
        Ok(Err(error)) => return Ok(Err(format!("{error:#}"))),
        Err(panic) => return Ok(Err(format!("erreur interne : {panic}"))),
    };

    let client = connections.take();
    let mut outcome = Ok(());
    for (table, statement) in rows.tables.iter_mut().zip(copy_statements) {
        if table.rows == 0 {
            continue;
        }
        let data = Bytes::from(std::mem::take(&mut table.data));
        outcome = copy(&client, statement, data).await;
        if outcome.is_err() {
            break;
        }
    }
    connections.give_back(client);
    outcome.map(|()| Ok(rows))
}

async fn copy(client: &Client, statement: &str, data: Bytes) -> Result<()> {
    let sink = client.copy_in::<_, Bytes>(statement).await?;
    pin_mut!(sink);
    sink.send(data).await?;
    sink.finish().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn departement_from_commune_code() {
        assert_eq!(departement_of("39001"), "39");
        assert_eq!(departement_of("2A004"), "2A");
        assert_eq!(departement_of("97302"), "973");
        assert_eq!(departement_of("9"), "9");
    }

    #[test]
    fn archives_are_found_recursively_and_sorted() {
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../edigeo/tests/fixtures");
        let all = find_archives(&fixtures).unwrap();
        assert_eq!(all.len(), 16);
        assert!(all.windows(2).all(|w| w[0] < w[1]));
        assert_eq!(find_archives(&all[0]).unwrap(), vec![all[0].clone()]);
        assert!(find_archives(&fixtures.join("absent")).is_err());
        assert!(
            find_archives(Path::new(env!("CARGO_MANIFEST_DIR")).join("src").as_path()).is_err()
        );
    }
}
