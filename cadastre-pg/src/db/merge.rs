//! Intégration d'un lot dans les tables versionnées
//!
//! Les tables de transit contiennent l'état complet, au millésime importé, des
//! communes du lot. La fusion compare cet état aux versions courantes :
//!
//! - objet absent du lot, ou présent avec un contenu différent → la version
//!   courante est close (`valid_to` = millésime) ;
//! - objet nouveau, ou au contenu différent → une version est créée
//!   (`valid_from` = millésime) ;
//! - objet identique → rien ne bouge.
//!
//! Tout le lot (toutes les tables, plus le registre des archives) est intégré
//! dans une seule transaction : une commune n'est jamais à moitié à jour.

use anyhow::{Context, Result};
use serde::Serialize;
use tokio_postgres::types::ToSql;
use tokio_postgres::{Client, Transaction};

use super::schema::{staging_columns, staging_name, ARCHIVES, COMMUNES, SOURCE_COLUMN};
use super::{qualified, quote};
use crate::config::{Layout, TableSpec};
use crate::date::Date;

/// Bilan de la fusion pour une table
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct TableStats {
    /// Objets apparus
    pub created: u64,
    /// Objets dont le contenu a changé (une version close, une version créée)
    pub modified: u64,
    /// Objets disparus
    pub deleted: u64,
    /// Objets identiques à la version courante
    pub unchanged: u64,
    /// Géométries invalides corrigées par PostGIS (`ST_MakeValid`)
    pub repaired: u64,
    /// Objets présents plusieurs fois dans le lot avec des contenus différents
    /// (un seul exemplaire est conservé)
    pub conflicts: u64,
    /// Versions du même millésime retirées lors d'un réimport
    pub replaced: u64,
}

impl TableStats {
    /// Cumule deux bilans
    pub fn add(&mut self, other: &Self) {
        self.created += other.created;
        self.modified += other.modified;
        self.deleted += other.deleted;
        self.unchanged += other.unchanged;
        self.repaired += other.repaired;
        self.conflicts += other.conflicts;
        self.replaced += other.replaced;
    }

    /// Le lot a-t-il modifié la table ?
    pub fn has_changes(&self) -> bool {
        self.created + self.modified + self.deleted + self.replaced > 0
    }
}

/// Archive intégrée par un lot
#[derive(Debug, Clone)]
pub struct ArchiveRecord {
    /// Code INSEE de la commune
    pub commune: String,
    /// Nom du fichier
    pub name: String,
    /// Empreinte du fichier
    pub checksum: String,
}

/// Lot à intégrer
#[derive(Debug)]
pub struct Batch<'a> {
    /// Millésime importé
    pub date: Date,
    /// Communes dont l'état complet est dans les tables de transit
    pub communes: &'a [String],
    /// Archives de ces communes
    pub archives: &'a [ArchiveRecord],
    /// Communes déjà à jour (archives inchangées), dont seul le millésime est rafraîchi
    pub unchanged_communes: &'a [String],
}

const LOT: &str = "pg_temp._cadastre_pg_lot";

/// Intègre un lot ; renvoie le bilan par table, dans l'ordre de [`Layout::tables`],
/// et la description des géométries corrigées (limitée à quelques-unes par table)
pub async fn merge(
    client: &mut Client,
    schema: &str,
    layout: &Layout,
    batch: &Batch<'_>,
) -> Result<(Vec<TableStats>, Vec<String>)> {
    let date = batch.date.to_string();
    let tx = client.transaction().await?;
    let archives = qualified(schema, ARCHIVES);

    let communes_table = qualified(schema, COMMUNES);

    // Communes du lot déjà importées (ou closes) à ce même millésime : les
    // versions que cet import précédent avait créées ou closes sont remises en
    // cause. Pour les autres, aucune version ne porte ce millésime.
    let reimported: Vec<String> = tx
        .query(
            &format!(
                "SELECT commune FROM {communes_table}
                 WHERE commune = ANY($1) AND millesime = $2::text::date ORDER BY commune"
            ),
            &[&batch.communes, &date],
        )
        .await?
        .iter()
        .map(|row| row.get(0))
        .collect();

    let mut stats = Vec::with_capacity(layout.tables.len());
    let mut repaired = Vec::new();
    for table in &layout.tables {
        if batch.communes.is_empty() {
            stats.push(TableStats::default());
            continue;
        }
        let table_stats = merge_table(
            &tx,
            schema,
            table,
            batch.communes,
            &date,
            &reimported,
            &mut repaired,
        )
        .await
        .with_context(|| format!("fusion de la table « {} »", table.name))?;
        stats.push(table_stats);
    }

    tx.execute(
        &format!("DELETE FROM {archives} WHERE commune = ANY($1)"),
        &[&batch.communes],
    )
    .await?;
    let communes: Vec<&str> = batch.archives.iter().map(|a| a.commune.as_str()).collect();
    let names: Vec<&str> = batch.archives.iter().map(|a| a.name.as_str()).collect();
    let checksums: Vec<&str> = batch.archives.iter().map(|a| a.checksum.as_str()).collect();
    tx.execute(
        &format!(
            "INSERT INTO {archives} (commune, name, checksum, millesime)
             SELECT c, n, k, $4::text::date FROM unnest($1::text[], $2::text[], $3::text[]) AS a(c, n, k)"
        ),
        &[&communes, &names, &checksums, &date],
    )
    .await?;
    tx.execute(
        &format!(
            "UPDATE {archives} SET millesime = $2::text::date
             WHERE commune = ANY($1) AND millesime < $2::text::date"
        ),
        &[&batch.unchanged_communes, &date],
    )
    .await?;

    // Dernier millésime de chaque commune du lot, modifiée ou non
    let seen: Vec<&str> = batch
        .communes
        .iter()
        .chain(batch.unchanged_communes)
        .map(String::as_str)
        .collect();
    tx.execute(
        &format!(
            "INSERT INTO {communes_table} (commune, millesime, closed)
             SELECT c, $2::text::date, false FROM unnest($1::text[]) AS a(c)
             ON CONFLICT (commune) DO UPDATE SET millesime = EXCLUDED.millesime, closed = false"
        ),
        &[&seen, &date],
    )
    .await?;

    tx.commit().await?;
    Ok((stats, repaired))
}

async fn merge_table(
    tx: &Transaction<'_>,
    schema: &str,
    table: &TableSpec,
    communes: &[String],
    date: &str,
    reimported: &[String],
    repaired: &mut Vec<String>,
) -> Result<TableStats> {
    let target = qualified(schema, &table.name);
    let staging = qualified(schema, &staging_name(&table.name));
    let scope: &[&(dyn ToSql + Sync)] = &[&communes];
    let scope_and_date: &[&(dyn ToSql + Sync)] = &[&communes, &date];
    let count = |row: &tokio_postgres::Row, i: usize| row.get::<_, i64>(i) as u64;
    let mut stats = TableStats::default();

    // État du lot, un exemplaire par objet. La commune elle-même, par exemple,
    // est décrite à l'identique dans chacune de ses feuilles.
    tx.batch_execute(&format!(
        "DROP TABLE IF EXISTS {LOT};
         CREATE TEMP TABLE _cadastre_pg_lot (LIKE {staging}) ON COMMIT DROP;"
    ))
    .await?;
    tx.execute(
        &format!(
            "INSERT INTO {LOT}
             SELECT DISTINCT ON (commune, id) * FROM {staging}
             WHERE commune = ANY($1)
             ORDER BY commune, id, {SOURCE_COLUMN}, row_hash"
        ),
        scope,
    )
    .await?;
    tx.batch_execute(&format!(
        "CREATE INDEX ON {LOT} (commune, id); ANALYZE {LOT};"
    ))
    .await?;

    stats.conflicts = count(
        &tx.query_one(
            &format!(
                "SELECT count(DISTINCT (s.commune, s.id)) FROM {staging} s
                 JOIN {LOT} m ON m.commune = s.commune AND m.id = s.id
                 WHERE s.commune = ANY($1) AND s.row_hash <> m.row_hash"
            ),
            scope,
        )
        .await?,
        0,
    );

    const MATCH: &str = "m.commune = t.commune AND m.id = t.id AND m.row_hash = t.row_hash";

    if !reimported.is_empty() {
        let scope_and_date: &[&(dyn ToSql + Sync)] = &[&reimported, &date];
        // Versions créées par un import précédent du même millésime et qui ne
        // correspondent plus : elles n'ont jamais été valides.
        stats.replaced = tx
            .execute(
                &format!(
                    "DELETE FROM {target} t
                     WHERE t.valid_to IS NULL AND t.commune = ANY($1) AND t.valid_from = $2::text::date
                       AND NOT EXISTS (SELECT 1 FROM {LOT} m WHERE {MATCH})"
                ),
                scope_and_date,
            )
            .await?;
        // Versions closes à tort par cet import précédent : elles sont rouvertes.
        tx.execute(
            &format!(
                "UPDATE {target} t SET valid_to = NULL
                 WHERE t.valid_to = $2::text::date AND t.commune = ANY($1)
                   AND EXISTS (SELECT 1 FROM {LOT} m WHERE {MATCH})"
            ),
            scope_and_date,
        )
        .await?;
    }

    let row = tx
        .query_one(
            &format!(
                "SELECT count(*) FILTER (WHERE t.id IS NULL),
                        count(*) FILTER (WHERE t.row_hash <> m.row_hash),
                        count(*) FILTER (WHERE m.id IS NULL),
                        count(*) FILTER (WHERE t.row_hash = m.row_hash)
                 FROM (SELECT commune, id, row_hash FROM {target}
                       WHERE valid_to IS NULL AND commune = ANY($1)) t
                 FULL JOIN {LOT} m ON m.commune = t.commune AND m.id = t.id"
            ),
            scope,
        )
        .await?;
    stats.created = count(&row, 0);
    stats.modified = count(&row, 1);
    stats.deleted = count(&row, 2);
    stats.unchanged = count(&row, 3);

    if stats.modified + stats.deleted > 0 {
        tx.execute(
            &format!(
                "UPDATE {target} t SET valid_to = $2::text::date
                 WHERE t.valid_to IS NULL AND t.commune = ANY($1)
                   AND NOT EXISTS (SELECT 1 FROM {LOT} m WHERE {MATCH})"
            ),
            scope_and_date,
        )
        .await?;
    }

    if stats.created + stats.modified > 0 {
        let columns: Vec<String> = staging_columns(table)
            .into_iter()
            .filter(|c| c != SOURCE_COLUMN)
            .collect();
        let insert_columns: Vec<String> = columns.iter().map(|c| quote(c)).collect();
        let select_columns: Vec<String> = columns
            .iter()
            .map(|c| match c.as_str() {
                // Une géométrie absente (objet sans aucune coordonnée) le reste
                "geometry" => format!(
                    "CASE WHEN _valide THEN geometry ELSE {} END",
                    repair_expression("geometry")
                ),
                other => quote(other),
            })
            .collect();
        let row = tx
            .query_one(
                &format!(
                    "WITH nouveau AS MATERIALIZED (
                         SELECT m.*, coalesce(ST_IsValid(m.geometry), true) AS _valide FROM {LOT} m
                         WHERE NOT EXISTS (SELECT 1 FROM {target} t
                                           WHERE t.valid_to IS NULL AND t.commune = m.commune AND t.id = m.id)
                     ), insere AS (
                         INSERT INTO {target} ({insert_columns}, valid_from)
                         SELECT {select_columns}, $1::text::date FROM nouveau
                         RETURNING 1
                     )
                     SELECT (SELECT count(*) FROM insere),
                            (SELECT count(*) FROM nouveau WHERE NOT _valide),
                            ARRAY(SELECT id || ' : ' || ST_IsValidReason(geometry)
                                  FROM nouveau WHERE NOT _valide ORDER BY id LIMIT 20)",
                    insert_columns = insert_columns.join(", "),
                    select_columns = select_columns.join(", "),
                ),
                &[&date],
            )
            .await?;
        let inserted = count(&row, 0);
        stats.repaired = count(&row, 1);
        let examples: Vec<String> = row.get(2);
        repaired.extend(examples.into_iter().map(|e| format!("{} {e}", table.name)));
        anyhow::ensure!(
            inserted == stats.created + stats.modified,
            "incohérence : {inserted} versions insérées pour {} attendues",
            stats.created + stats.modified
        );
    }

    tx.batch_execute(&format!("DROP TABLE {LOT}")).await?;
    Ok(stats)
}

/// Expression SQL qui rend valide une géométrie invalide (auto-intersection
/// après arrondi, anomalie de saisie) sans en changer la dimension.
///
/// Si la correction ne laisse rien de cette dimension (un polygone si étroit que
/// l'arrondi l'aplatit en ligne), l'objet est réduit à un point situé sur ce
/// qu'il en reste, plutôt que d'être enregistré avec une géométrie vide.
pub fn repair_expression(geometry: &str) -> String {
    format!(
        "(SELECT CASE WHEN NOT ST_IsEmpty(r.conservee) THEN r.conservee
                      WHEN NOT ST_IsEmpty(r.corrigee) THEN ST_PointOnSurface(r.corrigee)
                 END
          FROM (SELECT c.corrigee,
                       ST_CollectionExtract(c.corrigee, ST_Dimension({geometry}) + 1) AS conservee
                FROM (SELECT ST_MakeValid({geometry}) AS corrigee) AS c) AS r)"
    )
}

/// Exemples d'objets présents plusieurs fois avec des contenus différents dans
/// les tables de transit (pour le diagnostic)
pub async fn conflict_examples(
    client: &Client,
    schema: &str,
    table: &TableSpec,
    communes: &[String],
) -> Result<Vec<String>> {
    let staging = qualified(schema, &staging_name(&table.name));
    let rows = client
        .query(
            &format!(
                "SELECT id || ' (' || count(DISTINCT row_hash) || ' variantes, dont '
                        || min({SOURCE_COLUMN}) || ' et ' || max({SOURCE_COLUMN}) || ')' FROM {staging}
                 WHERE commune = ANY($1)
                 GROUP BY commune, id HAVING count(DISTINCT row_hash) > 1
                 ORDER BY 1 LIMIT 5"
            ),
            &[&communes],
        )
        .await?;
    Ok(rows.iter().map(|r| r.get(0)).collect())
}

/// Clôt, au millésime donné, toutes les versions courantes de communes qui ont
/// disparu (fusion de communes), et les retire du registre des archives. Leur
/// dernier millésime reste connu : un import antérieur sera refusé.
pub async fn close_communes(
    tx: &Transaction<'_>,
    schema: &str,
    layout: &Layout,
    communes: &[String],
    date: Date,
) -> Result<Vec<u64>> {
    let date = date.to_string();
    let mut closed = Vec::with_capacity(layout.tables.len());
    for table in &layout.tables {
        let target = qualified(schema, &table.name);
        // Versions créées à ce même millésime : elles n'ont jamais été valides
        tx.execute(
            &format!(
                "DELETE FROM {target}
                 WHERE valid_to IS NULL AND commune = ANY($1) AND valid_from = $2::text::date"
            ),
            &[&communes, &date],
        )
        .await?;
        closed.push(
            tx.execute(
                &format!(
                    "UPDATE {target} SET valid_to = $2::text::date
                     WHERE valid_to IS NULL AND commune = ANY($1)"
                ),
                &[&communes, &date],
            )
            .await?,
        );
    }
    tx.execute(
        &format!(
            "DELETE FROM {} WHERE commune = ANY($1)",
            qualified(schema, ARCHIVES)
        ),
        &[&communes],
    )
    .await?;
    tx.execute(
        &format!(
            "INSERT INTO {} (commune, millesime, closed)
             SELECT c, $2::text::date, true FROM unnest($1::text[]) AS a(c)
             ON CONFLICT (commune) DO UPDATE SET millesime = EXCLUDED.millesime, closed = true",
            qualified(schema, COMMUNES)
        ),
        &[&communes, &date],
    )
    .await?;
    Ok(closed)
}
