//! Chargement dans PostgreSQL : COPY binaire en parallèle dans un schéma de
//! travail, index, puis bascule atomique dans le schéma cible.

use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use anyhow::{anyhow, bail, ensure, Context, Result};
use bytes::Bytes;
use futures::SinkExt;
use tokio_postgres::Client;
use tracing::{info, warn};

use super::parse::{self, Stats};
use super::source::{self, Member, Source};
use crate::config::validate_identifier;
use crate::db::{qualified, quote, DbConfig};

const TABLES_SQL: &str = include_str!("sql/tables.sql");
const FONCTIONS_SQL: &str = include_str!("sql/fonctions.sql");
const GEOCODAGE_SQL: &str = include_str!("sql/geocodage.sql");

/// Taille des messages CopyData envoyés au serveur.
const COPY_CHUNK: usize = 1 << 20;

/// Marque du schéma de travail : seul un schéma qui la porte est supprimé.
const STAGE_MARKER: &str = "cadastre-pg : schéma de travail des imports DFI";

/// Le schéma cible : un identifiant SQL simple, assez court pour que le
/// schéma de travail (`<schéma>_import`) en reste un. Les requêtes le citent
/// ([`quote`]) : un mot réservé (`user`) est accepté.
pub fn check_schema(schema: &str) -> Result<()> {
    validate_identifier(schema, "schéma")?;
    ensure!(
        stage_schema(schema).len() <= 63,
        "schéma « {schema} » trop long : {} caractères au plus",
        63 - "_import".len()
    );
    Ok(())
}

/// Schéma de travail où l'import est chargé avant la bascule.
pub fn stage_schema(schema: &str) -> String {
    format!("{schema}_import")
}

/// Journal des imports DFI. Ce n'est pas `_imports`, le journal de l'import
/// du cadastre : les deux imports peuvent partager un schéma.
pub const JOURNAL: &str = "_dfi_imports";

/// Verrouille l'import DFI du schéma pour la durée de la session : deux
/// imports simultanés se disputeraient le schéma de travail.
pub async fn lock(client: &Client, schema: &str) -> Result<()> {
    let locked: bool = client
        .query_one(
            "SELECT pg_try_advisory_lock(hashtextextended($1, 0))",
            &[&lock_key(schema)],
        )
        .await?
        .get(0);
    ensure!(
        locked,
        "un autre import DFI est déjà en cours sur le schéma « {schema} »"
    );
    Ok(())
}

/// Libère le verrou. Sans cela il ne tombe qu'à la fermeture de la connexion,
/// que le serveur peut constater après le retour de l'import.
pub async fn unlock(client: &Client, schema: &str) -> Result<()> {
    client
        .execute(
            "SELECT pg_advisory_unlock(hashtextextended($1, 0))",
            &[&lock_key(schema)],
        )
        .await?;
    Ok(())
}

fn lock_key(schema: &str) -> String {
    format!("cadastre-pg:dfi:{schema}")
}

/// L'import en place dans le schéma.
#[derive(Debug, Clone)]
pub struct LastImport {
    /// Ligne du journal.
    pub import_id: i64,
    /// Millésime, `AAAA-MM`.
    pub millesime: String,
    /// Empreinte BLAKE3 des archives.
    pub empreinte: String,
    /// Archives telles que le serveur les décrivait (vide pour un import
    /// d'archives locales).
    pub sources: Vec<Source>,
}

/// Le dernier import du schéma, si ses données sont toujours là.
///
/// Seul le dernier import compte : les précédents ont été remplacés. Des
/// tables vides ne sont pas un import en place : PostgreSQL vide les tables
/// non journalisées (`--unlogged`) après un arrêt brutal.
pub async fn last_import(client: &Client, schema: &str) -> Result<Option<LastImport>> {
    let exists: bool = client
        .query_one(
            "SELECT to_regclass($1) IS NOT NULL AND to_regclass($2) IS NOT NULL \
                AND to_regclass($3) IS NOT NULL",
            &[
                &qualified(schema, JOURNAL),
                &qualified(schema, "mouvement"),
                &qualified(schema, "filiation"),
            ],
        )
        .await?
        .get(0);
    if !exists {
        return Ok(None);
    }
    let Some(row) = client
        .query_opt(
            &format!(
                "SELECT import_id, to_char(millesime, 'YYYY-MM'), empreinte, \
                        (report -> 'sources')::text \
                 FROM {} ORDER BY import_id DESC LIMIT 1",
                qualified(schema, JOURNAL)
            ),
            &[],
        )
        .await?
    else {
        return Ok(None);
    };
    let loaded: bool = client
        .query_one(
            &format!(
                "SELECT EXISTS (SELECT 1 FROM {}) AND EXISTS (SELECT 1 FROM {})",
                qualified(schema, "mouvement"),
                qualified(schema, "filiation")
            ),
            &[],
        )
        .await?
        .get(0);
    if !loaded {
        warn!("les tables du schéma {schema} sont vides (arrêt brutal du serveur après un import --unlogged ?) : réimport");
        return Ok(None);
    }
    let sources: Option<String> = row.get(3);
    Ok(Some(LastImport {
        import_id: row.get(0),
        millesime: row.get(1),
        empreinte: row.get(2),
        sources: sources
            .and_then(|json| serde_json::from_str(&json).ok())
            .unwrap_or_default(),
    }))
}

/// Note dans le journal les archives publiées qui correspondent à un import
/// déjà en place : la fois suivante, il sera reconnu sans téléchargement.
pub async fn record_sources(
    client: &Client,
    schema: &str,
    import_id: i64,
    sources: &[Source],
) -> Result<()> {
    client
        .execute(
            &format!(
                "UPDATE {} \
                 SET report = jsonb_set(report, '{{sources}}', $1::text::jsonb) \
                 WHERE import_id = $2",
                qualified(schema, JOURNAL)
            ),
            &[&serde_json::to_string(sources)?, &import_id],
        )
        .await?;
    Ok(())
}

/// (Re)crée le schéma de travail et ses tables vides.
///
/// Avec `unlogged`, les deux grandes tables ne sont pas journalisées : import
/// plus rapide, mais PostgreSQL les vide après un arrêt brutal du serveur.
///
/// Un schéma de ce nom qui ne vient pas d'un import DFI n'est pas supprimé :
/// l'import est refusé.
pub async fn prepare_stage(client: &Client, schema: &str, unlogged: bool) -> Result<()> {
    let name = stage_schema(schema);
    let foreign: bool = client
        .query_one(
            "SELECT EXISTS (SELECT 1 FROM pg_namespace n WHERE n.nspname = $1 \
                AND obj_description(n.oid, 'pg_namespace') IS DISTINCT FROM $2)",
            &[&name, &STAGE_MARKER],
        )
        .await?
        .get(0);
    ensure!(
        !foreign,
        "le schéma {name} existe et ne vient pas d'un import DFI : supprimez-le, ou \
         choisissez un autre --schema (l'import charge ses tables dans <schéma>_import)"
    );
    let stage = quote(&name);
    let mut tables = TABLES_SQL.replace("{schema}", &stage);
    if unlogged {
        for table in ["mouvement", "filiation"] {
            let create = format!("CREATE TABLE {stage}.{table} (");
            ensure!(
                tables.contains(&create),
                "définition de la table {table} introuvable"
            );
            tables = tables.replace(&create, &format!("CREATE UNLOGGED TABLE {stage}.{table} ("));
        }
    }
    client
        .batch_execute(&format!(
            "DROP SCHEMA IF EXISTS {stage} CASCADE; CREATE SCHEMA {stage};\n\
             COMMENT ON SCHEMA {stage} IS '{STAGE_MARKER}';\n{tables}"
        ))
        .await
        .context("création du schéma de travail")?;
    Ok(())
}

/// Charge tous les fichiers départementaux avec `jobs` connexions.
pub async fn load_all(
    db: &DbConfig,
    schema: &str,
    mut members: Vec<Member>,
    jobs: usize,
) -> Result<Stats> {
    let stage = quote(&stage_schema(schema));
    // Les plus gros d'abord : `pop` sert la fin du vecteur.
    members.sort_by_key(|m| m.size);
    let total = members.len();
    let queue = Arc::new(Mutex::new(members));
    let next_id = Arc::new(AtomicI32::new(1));
    let done = Arc::new(Mutex::new((0usize, Stats::default())));

    let mut workers = tokio::task::JoinSet::new();
    for _ in 0..jobs.min(total).max(1) {
        let client = db.connect().await?;
        client.batch_execute("SET synchronous_commit = off").await?;
        let (queue, next_id, done, stage) =
            (queue.clone(), next_id.clone(), done.clone(), stage.clone());
        workers.spawn(async move {
            loop {
                let Some(member) = queue.lock().unwrap().pop() else {
                    return anyhow::Ok(());
                };
                let started = Instant::now();
                let dep = member.dep.clone();
                let name = member.name.clone();
                let ids = next_id.clone();
                let batch = tokio::task::spawn_blocking(move || parse_member(&member, &ids))
                    .await?
                    .with_context(|| name.clone())?;

                let n = copy_in(
                    &client,
                    &format!("COPY {stage}.mouvement FROM STDIN (FORMAT binary)"),
                    batch.mouvements,
                )
                .await
                .with_context(|| format!("{name} : COPY mouvement"))?;
                ensure!(
                    n == batch.stats.mouvements,
                    "{name} : {n} mouvements chargés sur {}",
                    batch.stats.mouvements
                );
                let n = copy_in(
                    &client,
                    &format!("COPY {stage}.filiation FROM STDIN (FORMAT binary)"),
                    batch.filiations,
                )
                .await
                .with_context(|| format!("{name} : COPY filiation"))?;
                ensure!(
                    n == batch.stats.filiations,
                    "{name} : {n} filiations chargées sur {}",
                    batch.stats.filiations
                );

                let mut d = done.lock().unwrap();
                d.0 += 1;
                d.1.merge(&batch.stats);
                info!(
                    "[{:>3}/{total}] dép. {dep} : {:>9} mouvements, {:>9} filiations ({:.1} s)",
                    d.0,
                    batch.stats.mouvements,
                    batch.stats.filiations,
                    started.elapsed().as_secs_f64()
                );
            }
        });
    }
    // Au premier échec, l'erreur remonte aussitôt : l'abandon de `workers`
    // interrompt les autres chargements
    while let Some(joined) = workers.join_next().await {
        joined??;
    }
    let stats = done.lock().unwrap().1;
    Ok(stats)
}

fn parse_member(member: &Member, next_id: &AtomicI32) -> Result<parse::Batch> {
    let data = source::read_member(member)?;
    let lines = parse::count_lines(&data);
    ensure!(lines.is_multiple_of(2), "nombre de lignes impair ({lines})");
    let lots = i32::try_from(lines / 2)?;
    // Réserve `lots` identifiants, sans laisser le compteur déborder
    let mut current = next_id.load(Ordering::Relaxed);
    let first_id = loop {
        let next = current
            .checked_add(lots)
            .ok_or_else(|| anyhow!("dépassement de l'identifiant de mouvement"))?;
        match next_id.compare_exchange_weak(current, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => break current,
            Err(actual) => current = actual,
        }
    };
    let batch = parse::parse_file(&data, &member.dep, first_id)?;
    ensure!(
        batch.stats.mouvements == lots as u64,
        "nombre de lots incohérent"
    );
    Ok(batch)
}

async fn copy_in(client: &Client, sql: &str, data: Vec<u8>) -> Result<u64> {
    let sink = client.copy_in::<_, Bytes>(sql).await?;
    futures::pin_mut!(sink);
    let data = Bytes::from(data);
    let mut offset = 0;
    while offset < data.len() {
        let end = (offset + COPY_CHUNK).min(data.len());
        sink.feed(data.slice(offset..end)).await?;
        offset = end;
    }
    Ok(sink.finish().await?)
}

/// Le `VACUUM` d'une table qui vient d'être chargée n'a aucune ligne morte à
/// retirer des index : le faire en parallèle n'apporterait rien, et réserve de
/// la mémoire partagée qu'un conteneur limite souvent à 64 Mo (`/dev/shm`).
const NO_PARALLEL_VACUUM: &str = "SET max_parallel_maintenance_workers = 0";

/// Construit clés et index, puis nettoie les tables et calcule leurs
/// statistiques. Le `VACUUM` renseigne la carte de visibilité : sans lui, les
/// index couvrants ne servent pas tant que l'autovacuum n'est pas passé.
///
/// Une file par table : les index d'une même table se construisent l'un après
/// l'autre, chacun avec plusieurs processus parallèles. Les lancer tous en
/// même temps est plus lent, les constructions se disputant les processus
/// parallèles du serveur.
pub async fn build_indexes(db: &DbConfig, schema: &str) -> Result<()> {
    let stage = quote(&stage_schema(schema));
    let lanes = [
        vec![
            format!("CREATE INDEX filiation_mere_idx ON {stage}.filiation (mere) INCLUDE (fille, mouvement_id)"),
            format!("CREATE INDEX filiation_fille_idx ON {stage}.filiation (fille) INCLUDE (mere, mouvement_id)"),
            format!("CREATE INDEX filiation_mouvement_idx ON {stage}.filiation (mouvement_id)"),
            NO_PARALLEL_VACUUM.to_string(),
            format!("VACUUM (ANALYZE) {stage}.filiation"),
        ],
        vec![
            format!("ALTER TABLE {stage}.mouvement ADD CONSTRAINT mouvement_pkey PRIMARY KEY (id)"),
            format!(
                "ALTER TABLE {stage}.mouvement ADD CONSTRAINT mouvement_lot_key \
                 UNIQUE (commune, prefixe, dfi_num, lot_num)"
            ),
            NO_PARALLEL_VACUUM.to_string(),
            format!("VACUUM (ANALYZE) {stage}.mouvement"),
        ],
    ];
    let prefix = format!("{stage}.");
    let prefix = prefix.as_str();
    let tasks = lanes.into_iter().map(|lane| async move {
        let client = db.connect().await?;
        // Le plafond de session par défaut est souvent inférieur à ce que le
        // serveur peut fournir (max_worker_processes).
        client
            .batch_execute(
                "SELECT set_config('max_parallel_workers', current_setting('max_worker_processes'), false);
                 SELECT set_config('max_parallel_maintenance_workers',
                     greatest(2, current_setting('max_worker_processes')::int / 2)::text, false);
                 SET synchronous_commit = off;",
            )
            .await?;
        for sql in lane {
            let started = Instant::now();
            client.batch_execute(&sql).await.with_context(|| sql.clone())?;
            if sql != NO_PARALLEL_VACUUM {
                info!("{} ({:.1} s)", sql.replace(prefix, ""), started.elapsed().as_secs_f64());
            }
        }
        anyhow::Ok(())
    });
    futures::future::try_join_all(tasks).await?;
    Ok(())
}

/// Décompose la table des parcelles (`schema.table`) en identifiants validés.
pub fn parse_parcelles(table: &str) -> Result<(&str, &str)> {
    let Some((schema, name)) = table.split_once('.') else {
        bail!("table des parcelles « {table} » : la forme attendue est schema.table");
    };
    validate_identifier(schema, "schéma de la table des parcelles")?;
    validate_identifier(name, "table des parcelles")?;
    Ok((schema, name))
}

/// Table de géométries utilisée par le géocodage : `Some(nom)` si elle existe
/// (table, vue ou vue matérialisée) avec les colonnes attendues.
pub async fn check_parcelles(client: &Client, table: &str) -> Result<Option<String>> {
    let (schema, name) = parse_parcelles(table)?;
    let n: i64 = client
        .query_one(
            "SELECT count(*) FROM pg_attribute \
             WHERE attrelid = to_regclass($1) AND attnum > 0 AND NOT attisdropped \
               AND attname IN ('id', 'geometry', 'valid_from', 'valid_to')",
            &[&qualified(schema, name)],
        )
        .await?
        .get(0);
    Ok((n == 4).then(|| table.to_string()))
}

fn functions_sql(schema: &str, parcelles: Option<&str>) -> String {
    let schema = quote(schema);
    let schema = schema.as_str();
    let mut sql = FONCTIONS_SQL.replace("{schema}", schema);
    match parcelles {
        Some(parcelles) => {
            let table = match parcelles.split_once('.') {
                Some((schema, name)) => qualified(schema, name),
                None => quote(parcelles),
            };
            sql.push_str(
                &GEOCODAGE_SQL
                    .replace("{schema}", schema)
                    .replace("{parcelles}", &table),
            )
        }
        // Sans table des parcelles, une fonction de géocodage installée par
        // un import précédent ne pourrait plus répondre
        None => sql.push_str(&format!(
            "\nDROP FUNCTION IF EXISTS {schema}.geocode(text, integer);\n"
        )),
    }
    sql
}

/// (Ré)installe les fonctions SQL sans toucher aux données.
pub async fn install_functions(
    client: &mut Client,
    schema: &str,
    parcelles: Option<&str>,
) -> Result<()> {
    let tx = client.transaction().await?;
    tx.batch_execute(&functions_sql(schema, parcelles))
        .await
        .context("installation des fonctions SQL")?;
    tx.commit().await?;
    Ok(())
}

/// Ligne de journal d'un import (`<schéma>._dfi_imports`).
pub struct ImportRecord<'a> {
    /// Millésime, `AAAA-MM-01`.
    pub millesime: &'a str,
    /// Empreinte BLAKE3 des archives.
    pub empreinte: &'a str,
    /// Début de l'import, horloge du serveur.
    pub started_at: &'a str,
    /// Compteurs et durées.
    pub report: &'a serde_json::Value,
}

/// Remplace les tables du schéma cible par celles du schéma de travail,
/// installe les fonctions et journalise l'import, en une transaction. Les
/// droits accordés sur les anciennes tables sont reportés sur les nouvelles.
pub async fn swap(
    client: &mut Client,
    schema: &str,
    parcelles: Option<&str>,
    record: &ImportRecord<'_>,
) -> Result<()> {
    // Les noms nus servent de littéraux au bloc DO, les noms cités de cibles
    let (schema_name, stage_name) = (schema, stage_schema(schema));
    let (schema, stage) = (quote(schema), quote(&stage_name));
    let journal = qualified(schema_name, JOURNAL);
    let tx = client.transaction().await?;
    tx.batch_execute(&format!(
        "CREATE SCHEMA IF NOT EXISTS {schema};
         DO $report$
         DECLARE
             t text;
             a record;
         BEGIN
             FOREACH t IN ARRAY ARRAY['mouvement', 'filiation', 'nature'] LOOP
                 FOR a IN
                     SELECT x.privilege_type, x.is_grantable,
                            CASE WHEN x.grantee = 0 THEN 'PUBLIC'
                                 ELSE quote_ident(pg_get_userbyid(x.grantee)) END AS grantee
                     FROM pg_class c, aclexplode(c.relacl) x
                     WHERE c.oid = to_regclass(format('%I.%I', '{schema_name}', t))
                       AND x.grantee <> c.relowner
                 LOOP
                     EXECUTE format('GRANT %s ON %I.%I TO %s%s',
                         a.privilege_type, '{stage_name}', t, a.grantee,
                         CASE WHEN a.is_grantable THEN ' WITH GRANT OPTION' ELSE '' END);
                 END LOOP;
             END LOOP;
         END
         $report$;
         DROP TABLE IF EXISTS {schema}.filiation, {schema}.mouvement, {schema}.nature;
         ALTER TABLE {stage}.mouvement SET SCHEMA {schema};
         ALTER TABLE {stage}.filiation SET SCHEMA {schema};
         ALTER TABLE {stage}.nature SET SCHEMA {schema};
         DROP SCHEMA {stage};
         CREATE TABLE IF NOT EXISTS {journal} (
             import_id   bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
             millesime   date        NOT NULL,
             empreinte   text        NOT NULL,
             started_at  timestamptz NOT NULL,
             finished_at timestamptz NOT NULL,
             version     text        NOT NULL,
             report      jsonb       NOT NULL
         );"
    ))
    .await
    .context(
        "bascule des tables (si un objet dépend des anciennes tables, supprimez-le ou \
         recréez-le après l'import ; les nouvelles tables restent dans le schéma de travail)",
    )?;
    tx.batch_execute(&functions_sql(schema_name, parcelles))
        .await
        .context("installation des fonctions SQL")?;
    tx.execute(
        &format!(
            "INSERT INTO {journal} (millesime, empreinte, started_at, finished_at, version, report) \
             VALUES ($1::text::date, $2, $3::text::timestamptz, clock_timestamp(), $4, $5::text::jsonb)"
        ),
        &[
            &record.millesime,
            &record.empreinte,
            &record.started_at,
            &env!("CARGO_PKG_VERSION"),
            &record.report.to_string(),
        ],
    )
    .await?;
    tx.commit().await?;
    Ok(())
}
