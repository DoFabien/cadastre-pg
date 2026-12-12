//! Structure de la base : tables versionnées, tables de transit, index
//!
//! Chaque table de données a la forme :
//!
//! | colonne | rôle |
//! |---------|------|
//! | `row_id` | clé technique d'une version |
//! | `id` | identifiant métier de l'objet (ex. `39001000AB0237`) |
//! | `departement`, `commune` | codes INSEE |
//! | colonnes de la configuration | attributs |
//! | `geometry` | géométrie |
//! | `valid_from` | millésime à partir duquel cette version est en vigueur |
//! | `valid_to` | millésime à partir duquel elle ne l'est plus (`NULL` = version courante) |
//! | `row_hash` | empreinte du contenu, utilisée pour détecter les changements |
//!
//! Tables internes : `_archives` (archives intégrées, par commune),
//! `_communes` (dernier millésime de chaque commune, y compris celles qui ont
//! disparu), `_imports` (journal), `_cadastre_pg` (paramètres du schéma).

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{bail, Context, Result};
use tokio_postgres::Client;

use super::{qualified, quote};
use crate::config::{Layout, TableSpec};

/// Version de la structure des tables
const FORMAT: &str = "3";

/// Table des paramètres du schéma
pub const META: &str = "_cadastre_pg";
/// Table des archives intégrées
pub const ARCHIVES: &str = "_archives";
/// Dernier millésime connu de chaque commune (importée ou close)
pub const COMMUNES: &str = "_communes";
/// Journal des imports
pub const IMPORTS: &str = "_imports";

/// Colonne des tables de transit : archive d'où vient la ligne. Le préfixe `_`
/// est interdit aux colonnes d'une configuration, d'où l'absence de collision.
pub const SOURCE_COLUMN: &str = "_source";

/// Nom de la table de transit associée à une table de données
pub fn staging_name(table: &str) -> String {
    // 63 caractères au plus : on tronque le nom d'origine si nécessaire
    let mut name = format!("_transit_{table}");
    name.truncate(63);
    name
}

/// Colonnes d'une table de transit, dans l'ordre produit par [`crate::record::Encoder`]
pub fn staging_columns(table: &TableSpec) -> Vec<String> {
    let mut columns: Vec<String> = [SOURCE_COLUMN, "id", "departement", "commune"]
        .into_iter()
        .map(String::from)
        .collect();
    columns.extend(table.columns.iter().map(|c| c.name.clone()));
    columns.extend(["geometry".to_string(), "row_hash".to_string()]);
    columns
}

/// Options de préparation du schéma
#[derive(Debug, Clone, Copy)]
pub struct Prepare {
    /// Système de coordonnées des géométries
    pub srid: u32,
    /// Nombre de décimales des coordonnées
    pub precision: u8,
    /// Supprimer le schéma au préalable
    pub drop_schema: bool,
    /// Supprimer les tables de la configuration au préalable
    pub drop_tables: bool,
}

/// Verrouille le schéma pour la durée de la session : un seul import à la fois
pub async fn lock(client: &Client, schema: &str) -> Result<()> {
    let key = format!("cadastre-pg:{schema}");
    let locked: bool = client
        .query_one(
            "SELECT pg_try_advisory_lock(hashtextextended($1, 0))",
            &[&key],
        )
        .await?
        .get(0);
    if !locked {
        bail!("un autre import est déjà en cours sur le schéma « {schema} »");
    }
    Ok(())
}

/// Libère le verrou du schéma. Sans cela il ne tombe qu'à la fermeture de la
/// connexion, que le serveur peut constater après le retour de l'import.
pub async fn unlock(client: &Client, schema: &str) -> Result<()> {
    let key = format!("cadastre-pg:{schema}");
    client
        .execute(
            "SELECT pg_advisory_unlock(hashtextextended($1, 0))",
            &[&key],
        )
        .await?;
    Ok(())
}

async fn table_exists(client: &Client, schema: &str, name: &str) -> Result<bool> {
    Ok(client
        .query_one(
            "SELECT to_regclass($1) IS NOT NULL",
            &[&qualified(schema, name)],
        )
        .await?
        .get(0))
}

/// Crée (ou vérifie) le schéma et ses tables
pub async fn prepare(
    client: &Client,
    schema: &str,
    layout: &Layout,
    options: Prepare,
) -> Result<()> {
    client
        .batch_execute("CREATE EXTENSION IF NOT EXISTS postgis")
        .await
        .context("l'extension PostGIS est requise et n'a pas pu être activée")?;
    let known_srid = client
        .query_opt(
            "SELECT 1 FROM spatial_ref_sys WHERE srid = $1",
            &[&(options.srid as i32)],
        )
        .await?;
    if known_srid.is_none() {
        bail!("SRID {} inconnu de PostGIS (spatial_ref_sys)", options.srid);
    }

    if options.drop_schema {
        client
            .batch_execute(&format!("DROP SCHEMA IF EXISTS {} CASCADE", quote(schema)))
            .await?;
    }
    client
        .batch_execute(&format!("CREATE SCHEMA IF NOT EXISTS {}", quote(schema)))
        .await
        .with_context(|| format!("création du schéma « {schema} »"))?;

    if options.drop_tables {
        // Les tables de la configuration demandée, et celles qu'une configuration
        // précédente a créées dans ce schéma
        let mut tables: BTreeSet<String> = layout.tables.iter().map(|t| t.name.clone()).collect();
        if table_exists(client, schema, META).await? {
            let rows = client
                .query(
                    &format!(
                        "SELECT key FROM {} WHERE key LIKE 'table:%'",
                        qualified(schema, META)
                    ),
                    &[],
                )
                .await?;
            tables.extend(rows.iter().filter_map(|row| {
                row.get::<_, String>(0)
                    .strip_prefix("table:")
                    .map(String::from)
            }));
        }
        let mut names: Vec<String> = tables.iter().map(|t| staging_name(t)).collect();
        names.extend(tables);
        names.extend([META, ARCHIVES, COMMUNES, IMPORTS].map(String::from));
        for name in names {
            client
                .batch_execute(&format!(
                    "DROP TABLE IF EXISTS {} CASCADE",
                    qualified(schema, &name)
                ))
                .await?;
        }
    }

    check_or_record_settings(client, schema, layout, options).await?;

    client
        .batch_execute(&format!(
            "CREATE TABLE IF NOT EXISTS {archives} (
                 commune TEXT NOT NULL,
                 name TEXT NOT NULL,
                 checksum TEXT NOT NULL,
                 millesime DATE NOT NULL,
                 PRIMARY KEY (commune, name)
             );
             CREATE TABLE IF NOT EXISTS {communes} (
                 commune TEXT PRIMARY KEY,
                 millesime DATE NOT NULL,
                 closed BOOLEAN NOT NULL DEFAULT false
             );
             CREATE TABLE IF NOT EXISTS {imports} (
                 import_id BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
                 millesime DATE NOT NULL,
                 started_at TIMESTAMPTZ NOT NULL,
                 finished_at TIMESTAMPTZ NOT NULL DEFAULT now(),
                 version TEXT NOT NULL,
                 report JSONB NOT NULL
             );",
            archives = qualified(schema, ARCHIVES),
            communes = qualified(schema, COMMUNES),
            imports = qualified(schema, IMPORTS),
        ))
        .await?;

    for table in &layout.tables {
        let mut columns = String::new();
        for column in &table.columns {
            columns.push_str(&format!(
                "{} {},\n",
                quote(&column.name),
                column.data_type.pg_type()
            ));
        }
        // L'index unique garantit une seule version courante par objet ; il sert
        // aussi à retrouver les versions courantes d'une commune.
        client
            .batch_execute(&format!(
                "CREATE TABLE IF NOT EXISTS {name} (
                     row_id BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
                     id TEXT NOT NULL,
                     departement TEXT NOT NULL,
                     commune TEXT NOT NULL,
                     {columns}
                     geometry geometry(Geometry, {srid}),
                     valid_from DATE NOT NULL,
                     valid_to DATE,
                     row_hash BYTEA NOT NULL,
                     CHECK (valid_to > valid_from)
                 );
                 CREATE UNIQUE INDEX IF NOT EXISTS {index} ON {name} (commune, id) WHERE valid_to IS NULL;",
                name = qualified(schema, &table.name),
                index = quote(&index_name(&table.name, "courant")),
                srid = options.srid,
            ))
            .await
            .with_context(|| format!("création de la table « {} »", table.name))?;
    }

    Ok(())
}

/// Vérifie que le schéma existant est compatible avec la demande, ou enregistre
/// les paramètres d'un schéma neuf.
///
/// Rien n'est écrit tant que tout n'est pas vérifié, et la comparaison est
/// stricte dans les deux sens : ni table en plus, ni table en moins.
async fn check_or_record_settings(
    client: &Client,
    schema: &str,
    layout: &Layout,
    options: Prepare,
) -> Result<()> {
    let hint = format!(
        "Importez dans un autre schéma (--schema), ou repartez de zéro avec --drop-schema \
         (supprime le schéma « {schema} ») ou --drop-table (supprime ses tables cadastre)."
    );
    let meta = qualified(schema, META);

    if !table_exists(client, schema, META).await? {
        for table in &layout.tables {
            if table_exists(client, schema, &table.name).await? {
                bail!(
                    "la table « {schema}.{} » existe déjà mais n'a pas été créée par cette version \
                     de cadastre-pg (ancien format sans historique fiable). {hint}",
                    table.name
                );
            }
        }
        client
            .batch_execute(&format!(
                "CREATE TABLE {meta} (key TEXT PRIMARY KEY, value TEXT NOT NULL)"
            ))
            .await?;
    }

    let mut expected: BTreeMap<String, String> = BTreeMap::from([
        ("format".to_string(), FORMAT.to_string()),
        ("srid".to_string(), options.srid.to_string()),
        ("precision".to_string(), options.precision.to_string()),
    ]);
    for (index, table) in layout.tables.iter().enumerate() {
        expected.insert(
            format!("table:{}", table.name),
            layout.table_signature(index),
        );
    }

    let stored: BTreeMap<String, String> = client
        .query(&format!("SELECT key, value FROM {meta}"), &[])
        .await?
        .iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect();

    if stored.is_empty() {
        let keys: Vec<&str> = expected.keys().map(String::as_str).collect();
        let values: Vec<&str> = expected.values().map(String::as_str).collect();
        client
            .execute(
                &format!(
                    "INSERT INTO {meta} (key, value) SELECT * FROM unnest($1::text[], $2::text[])"
                ),
                &[&keys, &values],
            )
            .await?;
        return Ok(());
    }

    // Mêmes tables ?
    let tables = |settings: &BTreeMap<String, String>| -> BTreeSet<String> {
        settings
            .keys()
            .filter_map(|key| key.strip_prefix("table:").map(String::from))
            .collect()
    };
    let (wanted, existing) = (tables(&expected), tables(&stored));
    if wanted != existing {
        let list = |names: Vec<&String>| {
            if names.is_empty() {
                "aucune".to_string()
            } else {
                names.into_iter().cloned().collect::<Vec<_>>().join(", ")
            }
        };
        bail!(
            "la configuration (--config) ne définit pas les mêmes tables que celle qui a servi \
             à créer le schéma « {schema} » (tables du schéma absentes de la configuration : {} ; \
             tables de la configuration absentes du schéma : {}). Toutes les tables d'un schéma \
             doivent avancer ensemble. {hint}",
            list(existing.difference(&wanted).collect()),
            list(wanted.difference(&existing).collect()),
        );
    }

    // Mêmes paramètres ?
    let ordered = ["format", "srid", "precision"]
        .into_iter()
        .map(String::from)
        .chain(wanted.iter().map(|table| format!("table:{table}")));
    for key in ordered {
        let value = &expected[&key];
        let what = match key.as_str() {
            "format" => "le format des tables",
            "srid" => "le SRID (--srid)",
            "precision" => "la précision (--precision)",
            _ => "la configuration des colonnes (--config)",
        };
        match stored.get(&key) {
            Some(stored) if stored == value => {}
            Some(stored) => bail!(
                "{what} diffère de ce qui a servi à créer le schéma « {schema} » \
                 ({key} : « {stored} » en base, « {value} » demandé). {hint}"
            ),
            None => {
                bail!("{what} n'est pas enregistré dans le schéma « {schema} » ({key}). {hint}")
            }
        }
    }
    Ok(())
}

/// (Re)crée les tables de transit, vides
pub async fn create_staging(client: &Client, schema: &str, layout: &Layout) -> Result<()> {
    for table in &layout.tables {
        let mut columns = String::new();
        for column in &table.columns {
            columns.push_str(&format!(
                "{} {},\n",
                quote(&column.name),
                column.data_type.pg_type()
            ));
        }
        let name = qualified(schema, &staging_name(&table.name));
        client
            .batch_execute(&format!(
                "DROP TABLE IF EXISTS {name};
                 CREATE UNLOGGED TABLE {name} (
                     {SOURCE_COLUMN} TEXT NOT NULL,
                     id TEXT NOT NULL,
                     departement TEXT NOT NULL,
                     commune TEXT NOT NULL,
                     {columns}
                     geometry geometry,
                     row_hash BYTEA NOT NULL
                 ) WITH (autovacuum_enabled = false);"
            ))
            .await?;
    }
    Ok(())
}

/// Vide les tables de transit
pub async fn truncate_staging(client: &Client, schema: &str, layout: &Layout) -> Result<()> {
    let names: Vec<String> = layout
        .tables
        .iter()
        .map(|t| qualified(schema, &staging_name(&t.name)))
        .collect();
    client
        .batch_execute(&format!("TRUNCATE {}", names.join(", ")))
        .await?;
    Ok(())
}

/// Supprime les tables de transit
pub async fn drop_staging(client: &Client, schema: &str, layout: &Layout) -> Result<()> {
    for table in &layout.tables {
        client
            .batch_execute(&format!(
                "DROP TABLE IF EXISTS {}",
                qualified(schema, &staging_name(&table.name))
            ))
            .await?;
    }
    Ok(())
}

/// Crée les index de consultation (spatial, identifiant) et met à jour les statistiques
pub async fn create_indexes(client: &Client, schema: &str, layout: &Layout) -> Result<()> {
    for table in &layout.tables {
        let name = qualified(schema, &table.name);
        client
            .batch_execute(&format!(
                "CREATE INDEX IF NOT EXISTS {geom} ON {name} USING gist (geometry);
                 CREATE INDEX IF NOT EXISTS {id} ON {name} (id);
                 ANALYZE {name};",
                geom = quote(&index_name(&table.name, "geom")),
                id = quote(&index_name(&table.name, "id")),
            ))
            .await
            .with_context(|| format!("création des index de « {} »", table.name))?;
    }
    Ok(())
}

fn index_name(table: &str, suffix: &str) -> String {
    let mut base = table.to_string();
    base.truncate(63 - suffix.len() - 1);
    format!("{base}_{suffix}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_names_fit_postgres_limit() {
        let long = "t".repeat(63);
        assert_eq!(staging_name(&long).len(), 63);
        assert_eq!(index_name(&long, "courant").len(), 63);
        assert_eq!(index_name("edi_parcelles", "geom"), "edi_parcelles_geom");
        assert_eq!(staging_name("edi_parcelles"), "_transit_edi_parcelles");
    }
}
