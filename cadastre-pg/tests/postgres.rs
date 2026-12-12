//! Tests d'intégration contre une vraie base PostGIS.
//!
//! Ils sont ignorés par défaut. Pour les lancer :
//!
//! ```sh
//! docker run -d --name cadastre-pg-test -e POSTGRES_PASSWORD=test \
//!     -e POSTGRES_DB=cadastre_test -p 127.0.0.1:54329:5432 postgis/postgis:16-3.4
//! PGHOST=127.0.0.1 PGPORT=54329 PGUSER=postgres PGPASSWORD=test PGDATABASE=cadastre_test \
//!     cargo test -p cadastre-pg --test postgres -- --include-ignored
//! ```
//!
//! Chaque test travaille dans son propre schéma (`test_<nom>`), recréé à chaque exécution.

use std::path::{Path, PathBuf};

use cadastre_pg::config::Config;
use cadastre_pg::date::Date;
use cadastre_pg::db::merge::TableStats;
use cadastre_pg::db::{schema, DbConfig, SslMode};
use cadastre_pg::import::{run, ImportOptions, ImportReport};
use tokio_postgres::Client;

const AB: &str = "edigeo-39001000AB01.tar.bz2";
const AC: &str = "edigeo-39001000AC01.tar.bz2";

fn fixtures(relative: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../edigeo/tests/fixtures")
        .join(relative)
}

fn options(schema: &str, path: PathBuf, date: &str) -> ImportOptions {
    ImportOptions {
        path,
        date: Date::parse_millesime(date).unwrap(),
        schema: schema.to_string(),
        layout: Config::load("full").unwrap().layout().unwrap(),
        srid: 4326,
        precision: None,
        jobs: 2,
        drop_schema: false,
        drop_tables: false,
        skip_indexes: false,
        complete: false,
        force: false,
        batch_archives: 2000,
        db: DbConfig::from_env().unwrap(),
    }
}

/// Connexion de contrôle et schéma vierge pour un test
async fn fresh(schema: &str) -> Client {
    let client = DbConfig::from_env().unwrap().connect().await.expect(
        "base de test injoignable : définir PGHOST, PGPORT, PGUSER, PGPASSWORD et PGDATABASE",
    );
    client
        .batch_execute(&format!("DROP SCHEMA IF EXISTS {schema} CASCADE"))
        .await
        .unwrap();
    client
}

async fn import(schema: &str, path: PathBuf, date: &str) -> ImportReport {
    let report = run(&options(schema, path, date)).await.unwrap();
    assert!(report.is_success(), "{:?}", report.failures);
    report
}

/// Première colonne (texte) de chaque ligne d'une requête
async fn snapshot_query(client: &Client, sql: &str) -> Vec<String> {
    client
        .query(sql, &[])
        .await
        .unwrap()
        .iter()
        .map(|row| row.get(0))
        .collect()
}

async fn count(client: &Client, sql: &str) -> i64 {
    client.query_one(sql, &[]).await.unwrap().get(0)
}

/// Contenu d'une table, pour comparer deux états
async fn snapshot(client: &Client, schema: &str, table: &str) -> Vec<String> {
    client
        .query(
            &format!(
                "SELECT concat_ws('|', commune, id, valid_from, coalesce(valid_to::text, '-'),
                                  encode(row_hash, 'hex'), ST_AsEWKT(geometry))
                 FROM {schema}.{table} ORDER BY 1"
            ),
            &[],
        )
        .await
        .unwrap()
        .iter()
        .map(|row| row.get(0))
        .collect()
}

/// Répertoire temporaire contenant des copies (éventuellement renommées) d'archives
struct Workspace(PathBuf);

impl Workspace {
    fn new(name: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("cadastre-pg-it-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn dir(&self, name: &str) -> PathBuf {
        let dir = self.0.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn copy(&self, dir: &str, fixture: &str, name: &str) {
        std::fs::copy(fixtures(fixture), self.dir(dir).join(name)).unwrap();
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Aucune version d'un même objet ne doit en chevaucher une autre
async fn assert_history_is_consistent(client: &Client, schema: &str, table: &str) {
    let overlaps = count(
        client,
        &format!(
            "SELECT count(*) FROM {schema}.{table} a JOIN {schema}.{table} b
               ON a.commune = b.commune AND a.id = b.id AND a.row_id < b.row_id
              AND a.valid_from < coalesce(b.valid_to, 'infinity')
              AND b.valid_from < coalesce(a.valid_to, 'infinity')"
        ),
    )
    .await;
    assert_eq!(overlaps, 0, "{table} : versions qui se chevauchent");
    let invalid = count(
        client,
        &format!(
            "SELECT count(*) FROM {schema}.{table}
             WHERE NOT ST_IsValid(geometry) OR ST_IsEmpty(geometry) OR ST_SRID(geometry) <> 4326"
        ),
    )
    .await;
    assert_eq!(invalid, 0, "{table} : géométries invalides");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "nécessite PostGIS (voir l'en-tête du fichier)"]
async fn two_millesimes_build_a_history() {
    let schema = "test_history";
    let client = fresh(schema).await;

    let first = import(schema, fixtures("2024-01"), "2024-01").await;
    assert_eq!(first.archives_imported, 2);
    assert_eq!(first.communes_imported, 1);
    assert_eq!(
        first.tables["edi_parcelles"],
        TableStats {
            created: 641,
            ..Default::default()
        }
    );
    assert_eq!(first.tables["edi_batiments"].created, 260);
    assert_eq!(first.tables["edi_communes"].created, 1);

    let second = import(schema, fixtures("2026-09"), "2026-09").await;
    assert_eq!(
        second.tables["edi_parcelles"],
        TableStats {
            created: 4,
            modified: 2,
            deleted: 2,
            unchanged: 637,
            ..Default::default()
        }
    );
    assert_eq!(second.tables["edi_batiments"].unchanged, 260);
    assert!(!second.tables["edi_batiments"].has_changes());

    // La parcelle AB 377 a été divisée en AB 408 et AB 409
    let rows = client
        .query(
            &format!(
                "SELECT id, valid_from::text, valid_to::text, contenance FROM {schema}.edi_parcelles
                 WHERE id IN ('39001000AB0377', '39001000AB0408', '39001000AB0409') ORDER BY id"
            ),
            &[],
        )
        .await
        .unwrap();
    let rows: Vec<(String, String, Option<String>, i32)> = rows
        .iter()
        .map(|r| (r.get(0), r.get(1), r.get(2), r.get(3)))
        .collect();
    assert_eq!(
        rows,
        vec![
            (
                "39001000AB0377".into(),
                "2024-01-01".into(),
                Some("2026-09-01".into()),
                3313
            ),
            ("39001000AB0408".into(), "2026-09-01".into(), None, 1987),
            ("39001000AB0409".into(), "2026-09-01".into(), None, 1356),
        ]
    );
    // Les deux parcelles filles recouvrent exactement la parcelle mère
    let difference: f64 = client
        .query_one(
            &format!(
                "SELECT ST_Area(ST_SymDifference(
                     (SELECT geometry FROM {schema}.edi_parcelles WHERE id = '39001000AB0377'),
                     (SELECT ST_Union(geometry) FROM {schema}.edi_parcelles
                      WHERE id IN ('39001000AB0408', '39001000AB0409')))::geography)"
            ),
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert!(difference < 0.5, "écart de {difference} m²");

    // Une parcelle modifiée a deux versions qui se suivent
    assert_eq!(
        count(
            &client,
            &format!("SELECT count(*) FROM {schema}.edi_parcelles WHERE id = '39001000AB0002'")
        )
        .await,
        2
    );

    // État courant et état à une date passée
    let at = |date: &str| {
        format!(
            "SELECT count(*) FROM {schema}.edi_parcelles
             WHERE valid_from <= '{date}' AND (valid_to IS NULL OR valid_to > '{date}')"
        )
    };
    assert_eq!(count(&client, &at("2023-12-31")).await, 0);
    assert_eq!(count(&client, &at("2025-06-15")).await, 641);
    assert_eq!(count(&client, &at("2026-09-01")).await, 643);
    assert_eq!(
        count(
            &client,
            &format!("SELECT count(*) FROM {schema}.edi_parcelles WHERE valid_to IS NULL")
        )
        .await,
        643
    );
    assert_eq!(
        count(
            &client,
            &format!("SELECT count(*) FROM {schema}.edi_parcelles")
        )
        .await,
        647
    );

    for table in [
        "edi_parcelles",
        "edi_batiments",
        "edi_numvoie",
        "edi_sections",
        "edi_communes",
    ] {
        assert_history_is_consistent(&client, schema, table).await;
    }

    // Journal et registre des archives
    assert_eq!(
        count(&client, &format!("SELECT count(*) FROM {schema}._imports")).await,
        2
    );
    assert_eq!(
        count(
            &client,
            &format!("SELECT count(*) FROM {schema}._archives WHERE millesime = '2026-09-01'")
        )
        .await,
        2
    );
    // Les tables de transit ne survivent pas à l'import
    assert_eq!(
        count(&client, &format!("SELECT count(*) FROM pg_tables WHERE schemaname = '{schema}' AND tablename LIKE '\\_transit%'")).await,
        0
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "nécessite PostGIS (voir l'en-tête du fichier)"]
async fn reimport_is_idempotent() {
    let schema = "test_idempotent";
    let client = fresh(schema).await;

    import(schema, fixtures("2024-01"), "2024-01").await;
    let before = snapshot(&client, schema, "edi_parcelles").await;

    // Archives inchangées : rien n'est relu
    let again = import(schema, fixtures("2024-01"), "2024-01").await;
    assert_eq!((again.archives_imported, again.archives_unchanged), (0, 2));
    assert_eq!(again.communes_unchanged, 1);
    assert!(again.tables.values().all(|t| *t == TableStats::default()));
    assert_eq!(snapshot(&client, schema, "edi_parcelles").await, before);

    // Mêmes archives à un millésime ultérieur : rien ne change non plus
    let later = import(schema, fixtures("2024-01"), "2024-06").await;
    assert_eq!(later.archives_unchanged, 2);
    assert_eq!(snapshot(&client, schema, "edi_parcelles").await, before);

    // Retraitement forcé : tout est relu, tout est reconnu identique
    let mut forced = options(schema, fixtures("2024-01"), "2024-07");
    forced.force = true;
    let forced = run(&forced).await.unwrap();
    assert_eq!(forced.archives_imported, 2);
    assert_eq!(
        forced.tables["edi_parcelles"],
        TableStats {
            unchanged: 641,
            ..Default::default()
        }
    );
    assert_eq!(snapshot(&client, schema, "edi_parcelles").await, before);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "nécessite PostGIS (voir l'en-tête du fichier)"]
async fn a_millesime_imported_with_wrong_data_can_be_corrected() {
    let schema = "test_correction";
    let client = fresh(schema).await;

    import(schema, fixtures("2024-01"), "2024-01").await;
    let reference: Vec<Vec<String>> = vec![
        snapshot(&client, schema, "edi_parcelles").await,
        snapshot(&client, schema, "edi_numvoie").await,
    ];

    // Par erreur, on importe au millésime 2025-01 des données qui ne sont pas les bonnes…
    let wrong = import(schema, fixtures("2026-09"), "2025-01").await;
    assert!(wrong.tables["edi_parcelles"].has_changes());
    assert_ne!(
        snapshot(&client, schema, "edi_parcelles").await,
        reference[0]
    );

    // … puis les bonnes (ici identiques à 2024-01) : l'erreur ne laisse aucune trace
    let fixed = import(schema, fixtures("2024-01"), "2025-01").await;
    assert_eq!(fixed.tables["edi_parcelles"].replaced, 6);
    assert_eq!(
        snapshot(&client, schema, "edi_parcelles").await,
        reference[0]
    );
    assert_eq!(snapshot(&client, schema, "edi_numvoie").await, reference[1]);
    assert_history_is_consistent(&client, schema, "edi_parcelles").await;

    // Et l'on peut réimporter les « mauvaises » données au même millésime, à l'identique
    import(schema, fixtures("2026-09"), "2025-01").await;
    let wrong_again = snapshot(&client, schema, "edi_parcelles").await;
    import(schema, fixtures("2024-01"), "2025-01").await;
    import(schema, fixtures("2026-09"), "2025-01").await;
    assert_eq!(
        snapshot(&client, schema, "edi_parcelles").await,
        wrong_again
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "nécessite PostGIS (voir l'en-tête du fichier)"]
async fn older_millesime_is_refused() {
    let schema = "test_chronology";
    let client = fresh(schema).await;

    import(schema, fixtures("2026-09"), "2026-09").await;
    let before = snapshot(&client, schema, "edi_parcelles").await;

    let error = run(&options(schema, fixtures("2024-01"), "2024-01"))
        .await
        .unwrap_err();
    assert!(
        format!("{error:#}").contains("ordre chronologique"),
        "{error:#}"
    );
    assert_eq!(snapshot(&client, schema, "edi_parcelles").await, before);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "nécessite PostGIS (voir l'en-tête du fichier)"]
async fn a_failed_archive_leaves_its_commune_untouched() {
    let schema = "test_failure";
    let client = fresh(schema).await;
    let workspace = Workspace::new("failure");

    import(schema, fixtures("2024-01"), "2024-01").await;
    let before = snapshot(&client, schema, "edi_parcelles").await;

    // Millésime suivant : une feuille de 39001 est corrompue, une autre commune est saine
    workspace.copy("next", &format!("2026-09/{AB}"), AB);
    std::fs::write(
        workspace.dir("next").join(AC),
        b"ceci n'est pas une archive",
    )
    .unwrap();
    workspace.copy(
        "next",
        "outre-mer/edigeo-97411000AB01.tar.bz2",
        "edigeo-97411000AB01.tar.bz2",
    );
    std::fs::write(workspace.dir("next").join("inconnu.tar.bz2"), b"x").unwrap();

    let report = run(&options(schema, workspace.dir("next"), "2026-09"))
        .await
        .unwrap();
    assert!(!report.is_success());
    assert_eq!(report.failures.len(), 2);
    assert_eq!(report.communes_not_updated, vec!["39001".to_string()]);
    assert_eq!(report.communes_imported, 1);
    // Le total des archives se retrouve : 1 intégrée, 2 en échec, et la feuille
    // lisible de 39001 écartée avec sa commune
    assert_eq!(
        (
            report.archives,
            report.archives_imported,
            report.archives_unchanged,
            report.archives_not_integrated
        ),
        (4, 1, 0, 1)
    );
    assert!(cadastre_pg::cli::render_report(&report).contains("1 écartées avec leur commune"));
    // Le journal porte le même bilan que celui affiché, durée comprise
    assert_eq!(
        snapshot_query(
            &client,
            &format!(
                "SELECT (report->>'duration_secs')::float8::text FROM {schema}._imports
                 ORDER BY import_id DESC LIMIT 1"
            )
        )
        .await,
        [report.duration_secs.to_string()]
    );

    // 39001 n'a pas bougé (ni fermeture ni ajout), 97411 est importée
    let after: Vec<String> = snapshot(&client, schema, "edi_parcelles")
        .await
        .into_iter()
        .filter(|row| row.starts_with("39001|"))
        .collect();
    assert_eq!(after, before);
    assert!(
        count(
            &client,
            &format!("SELECT count(*) FROM {schema}.edi_parcelles WHERE commune = '97411'")
        )
        .await
            > 0
    );

    // Une fois l'archive réparée, le même import se termine normalement
    workspace.copy("next", &format!("2026-09/{AC}"), AC);
    std::fs::remove_file(workspace.dir("next").join("inconnu.tar.bz2")).unwrap();
    let retry = import(schema, workspace.dir("next"), "2026-09").await;
    assert_eq!((retry.communes_imported, retry.communes_unchanged), (1, 1));
    assert_eq!(
        retry.tables["edi_parcelles"],
        TableStats {
            created: 4,
            modified: 2,
            deleted: 2,
            unchanged: 637,
            ..Default::default()
        }
    );
}

/// Une archive défectueuse d'une commune présente ne rend pas incertaine
/// l'absence d'une autre : `--complet` clôt quand même les communes absentes.
/// Seule une archive dont le nom ne donne pas la commune l'en empêche.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "nécessite PostGIS (voir l'en-tête du fichier)"]
async fn complete_closes_missing_communes_despite_failures_of_known_communes() {
    let schema = "test_complet_echec";
    let client = fresh(schema).await;
    let workspace = Workspace::new("complet-echec");

    workspace.copy("a", &format!("2024-01/{AB}"), AB);
    workspace.copy("a", &format!("2024-01/{AC}"), AC);
    workspace.copy("a", &format!("2024-01/{AC}"), "edigeo-39002000AC01.tar.bz2");
    import(schema, workspace.dir("a"), "2024-01").await;
    let current = |commune: &str| {
        format!("SELECT count(*) FROM {schema}.edi_parcelles WHERE commune = '{commune}' AND valid_to IS NULL")
    };
    let kept = count(&client, &current("39001")).await;

    // Millésime suivant : 39002 a disparu, une feuille de 39001 est défectueuse
    workspace.copy("b", &format!("2024-01/{AB}"), AB);
    std::fs::write(workspace.dir("b").join(AC), b"archive tronquee").unwrap();
    let mut complete = options(schema, workspace.dir("b"), "2025-01");
    complete.complete = true;
    let report = run(&complete).await.unwrap();
    assert!(!report.is_success());
    assert_eq!(report.communes_not_updated, vec!["39001".to_string()]);
    assert_eq!(report.missing_communes, vec!["39002".to_string()]);
    assert!(report.missing_communes_closed);
    assert_eq!(count(&client, &current("39002")).await, 0);
    // 39001 reste dans son état précédent, rien n'y est clos
    assert_eq!(count(&client, &current("39001")).await, kept);
    assert_history_is_consistent(&client, schema, "edi_parcelles").await;

    // Une archive au nom illisible pourrait être celle d'une commune « absente » :
    // la clôture est alors refusée
    let client = fresh(schema).await;
    import(schema, workspace.dir("a"), "2024-01").await;
    std::fs::write(workspace.dir("b").join("inconnu.tar.bz2"), b"x").unwrap();
    let report = run(&complete).await.unwrap();
    assert_eq!(report.missing_communes, vec!["39002".to_string()]);
    assert!(!report.missing_communes_closed);
    assert_eq!(count(&client, &current("39002")).await, 335);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "nécessite PostGIS (voir l'en-tête du fichier)"]
async fn missing_communes_are_reported_then_closed_on_request() {
    let schema = "test_complet";
    let client = fresh(schema).await;
    let workspace = Workspace::new("complet");

    // Deux communes du même département (la seconde est une copie renommée)
    workspace.copy("a", &format!("2024-01/{AB}"), AB);
    workspace.copy("a", &format!("2024-01/{AC}"), "edigeo-39002000AC01.tar.bz2");
    workspace.copy("b", &format!("2024-01/{AB}"), AB);

    import(schema, workspace.dir("a"), "2024-01").await;
    let initial = snapshot(&client, schema, "edi_parcelles").await;
    let current = |commune: &str| {
        format!("SELECT count(*) FROM {schema}.edi_parcelles WHERE commune = '{commune}' AND valid_to IS NULL")
    };
    assert_eq!(count(&client, &current("39002")).await, 335);

    // 39002 absente : signalée, mais laissée en l'état
    let report = import(schema, workspace.dir("b"), "2025-01").await;
    assert_eq!(report.missing_communes, vec!["39002".to_string()]);
    assert!(!report.missing_communes_closed);
    assert_eq!(count(&client, &current("39002")).await, 335);

    // Avec `complete`, ses objets sont clos à ce millésime
    let mut complete = options(schema, workspace.dir("b"), "2025-01");
    complete.complete = true;
    let report = run(&complete).await.unwrap();
    assert!(report.missing_communes_closed);
    assert_eq!(report.tables["edi_parcelles"].deleted, 335);
    assert_eq!(count(&client, &current("39002")).await, 0);
    assert_eq!(count(&client, &current("39001")).await, 306);
    assert_eq!(
        count(&client, &format!("SELECT count(*) FROM {schema}.edi_parcelles WHERE commune = '39002' AND valid_to = '2025-01-01'")).await,
        335
    );
    assert_eq!(
        count(
            &client,
            &format!("SELECT count(*) FROM {schema}._archives WHERE commune = '39002'")
        )
        .await,
        0
    );

    // La commune d'un autre département n'est jamais concernée
    let mut other = options(
        schema,
        fixtures("outre-mer/edigeo-97411000AB01.tar.bz2"),
        "2025-01",
    );
    other.complete = true;
    let report = run(&other).await.unwrap();
    assert!(report.missing_communes.is_empty());
    assert_eq!(count(&client, &current("39001")).await, 306);

    // Si la commune revient au même millésime, la clôture est annulée
    import(schema, workspace.dir("a"), "2025-01").await;
    let restored: Vec<String> = snapshot(&client, schema, "edi_parcelles")
        .await
        .into_iter()
        .filter(|row| row.starts_with("39"))
        .collect();
    assert_eq!(restored, initial);
}

/// Cas réel : entre 2025-12 et 2026-03, Vaux-sur-Poligny (39548) est absorbée
/// par Poligny (39434) ; ses parcelles passent sous le préfixe 548.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "nécessite PostGIS (voir l'en-tête du fichier)"]
async fn a_merged_commune_keeps_every_parcel_number_it_ever_had() {
    let schema = "test_fusion";
    let client = fresh(schema).await;

    import(schema, fixtures("fusion/2025-12"), "2025-12").await;
    let mut after = options(schema, fixtures("fusion/2026-03"), "2026-03");
    after.complete = true;
    let report = run(&after).await.unwrap();
    assert_eq!(report.missing_communes, vec!["39548".to_string()]);
    assert!(report.missing_communes_closed);
    assert_eq!(report.tables["edi_parcelles"].created, 186);
    assert_eq!(report.tables["edi_parcelles"].deleted, 186);

    // L'ancien et le nouveau numéro existent tous deux, avec leurs dates
    let rows: Vec<String> = client
        .query(
            &format!(
                "SELECT concat_ws(' ', id, commune, prefixe, section, numero, valid_from, coalesce(valid_to::text, '-'))
                 FROM {schema}.edi_parcelles WHERE section = 'AB' AND numero = '12' ORDER BY valid_from"
            ),
            &[],
        )
        .await
        .unwrap()
        .iter()
        .map(|r| r.get(0))
        .collect();
    let text = |s: &str| s.to_string();
    assert_eq!(
        rows,
        [
            "39548000AB0012 39548 000 AB 12 2025-12-01 2026-03-01",
            "39434548AB0012 39434 548 AB 12 2026-03-01 -",
        ]
    );

    // Chaque parcelle de l'ancienne commune se retrouve, à l'identique, sous le
    // nouveau code : nouveau préfixe = ancien code de commune
    let row = client
        .query_one(
            &format!(
                "SELECT count(*), count(n.id),
                        count(*) FILTER (WHERE ST_Equals(o.geometry, n.geometry) AND o.contenance = n.contenance)
                 FROM {schema}.edi_parcelles o
                 LEFT JOIN {schema}.edi_parcelles n
                   ON n.valid_to IS NULL AND n.prefixe = right(o.commune, 3)
                  AND n.section = o.section AND n.numero = o.numero
                 WHERE o.commune = '39548'"
            ),
            &[],
        )
        .await
        .unwrap();
    assert_eq!(
        (
            row.get::<_, i64>(0),
            row.get::<_, i64>(1),
            row.get::<_, i64>(2)
        ),
        (186, 186, 186)
    );

    // Aucune parcelle n'est « courante » deux fois
    assert_eq!(
        count(
            &client,
            &format!("SELECT count(*) FROM {schema}.edi_parcelles WHERE valid_to IS NULL")
        )
        .await,
        186
    );
    assert_eq!(
        count(
            &client,
            &format!("SELECT count(*) FROM {schema}.edi_parcelles")
        )
        .await,
        372
    );
    assert_history_is_consistent(&client, schema, "edi_parcelles").await;

    // La section suit le même chemin
    let sections: Vec<(String, String, String, Option<String>)> = client
        .query(
            &format!("SELECT id, prefixe, section, valid_to::text FROM {schema}.edi_sections ORDER BY valid_from"),
            &[],
        )
        .await
        .unwrap()
        .iter()
        .map(|r| (r.get(0), r.get(1), r.get(2), r.get(3)))
        .collect();
    assert_eq!(
        sections,
        vec![
            (
                text("39548000AB"),
                text("000"),
                text("AB"),
                Some(text("2026-03-01"))
            ),
            (text("39434548AB"), text("548"), text("AB"), None),
        ]
    );
}

/// Cas réel : la parcelle 90008000AE0404 (1 m²) a un contour de surface nulle.
/// Elle est conservée, avec un point pour la situer : aucun numéro ne manque.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "nécessite PostGIS (voir l'en-tête du fichier)"]
async fn a_parcel_with_an_unusable_outline_is_kept_as_a_point() {
    let schema = "test_sans_geometrie";
    let client = fresh(schema).await;

    let report = import(schema, fixtures("sans-geometrie"), "2026-09").await;
    assert_eq!(report.objects_without_geometry, 1);
    assert_eq!(report.rejected_objects, 0);
    assert!(report.failures.is_empty());

    let rows: Vec<String> = client
        .query(
            &format!(
                "SELECT concat_ws(' ', id, prefixe, section, numero, contenance, valid_from,
                                  coalesce(valid_to::text, '-'), ST_AsText(ST_Transform(geometry, 2154), 2))
                 FROM {schema}.edi_parcelles WHERE GeometryType(geometry) = 'POINT'"
            ),
            &[],
        )
        .await
        .unwrap()
        .iter()
        .map(|r| r.get(0))
        .collect();
    assert_eq!(
        rows,
        ["90008000AE0404 000 AE 404 1 2026-09-01 - POINT(988591.8 6732011.12)"]
    );

    // Toutes les autres parcelles sont des surfaces valides, et rien n'est sans géométrie
    let parcelles = count(
        &client,
        &format!("SELECT count(*) FROM {schema}.edi_parcelles"),
    )
    .await;
    assert!(parcelles > 100);
    assert_eq!(report.tables["edi_parcelles"].created as i64, parcelles);
    assert_eq!(
        count(
            &client,
            &format!(
                "SELECT count(*) FROM {schema}.edi_parcelles
                 WHERE ST_IsValid(geometry) AND ST_Dimension(geometry) = 2"
            )
        )
        .await,
        parcelles - 1
    );
    assert_eq!(
        count(
            &client,
            &format!("SELECT count(*) FROM {schema}.edi_parcelles WHERE geometry IS NULL")
        )
        .await,
        0
    );

    // Le point permet de retrouver les parcelles voisines
    let neighbours = count(
        &client,
        &format!(
            "SELECT count(*) FROM {schema}.edi_parcelles a JOIN {schema}.edi_parcelles b
             ON b.id <> a.id AND ST_DWithin(a.geometry::geography, b.geometry::geography, 1)
             WHERE a.id = '90008000AE0404'"
        ),
    )
    .await;
    assert!(neighbours >= 1, "{neighbours}");

    // Réimport forcé : la parcelle réduite à un point est reconnue inchangée
    let mut again = options(schema, fixtures("sans-geometrie"), "2026-09");
    again.force = true;
    let report = run(&again).await.unwrap();
    let stats = &report.tables["edi_parcelles"];
    assert_eq!(
        (
            stats.created,
            stats.modified,
            stats.deleted,
            stats.unchanged as i64
        ),
        (0, 0, 0, parcelles)
    );
    assert_history_is_consistent(&client, schema, "edi_parcelles").await;
}

/// Une commune close par `--complet` garde son dernier millésime : un import
/// antérieur est refusé, au lieu de créer des versions qui se chevauchent.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "nécessite PostGIS (voir l'en-tête du fichier)"]
async fn a_closed_commune_still_refuses_an_older_millesime() {
    let schema = "test_cloture";
    let client = fresh(schema).await;

    import(schema, fixtures("fusion/2025-12"), "2025-12").await;
    let mut after = options(schema, fixtures("fusion/2026-03"), "2026-03");
    after.complete = true;
    run(&after).await.unwrap();
    assert_eq!(
        snapshot_query(
            &client,
            &format!(
                "SELECT concat_ws(' ', commune, millesime, closed) FROM {schema}._communes ORDER BY 1"
            )
        )
        .await,
        ["39434 2026-03-01 f", "39548 2026-03-01 t"]
    );
    let before = snapshot(&client, schema, "edi_parcelles").await;

    // Entre l'import et la clôture, ou avant : refusé
    for date in ["2026-01", "2025-06"] {
        let error = format!(
            "{:#}",
            run(&options(schema, fixtures("fusion/2025-12"), date))
                .await
                .unwrap_err()
        );
        assert!(
            error.contains("39548") && error.contains("close") && error.contains("chronologique"),
            "{error}"
        );
    }
    assert_eq!(snapshot(&client, schema, "edi_parcelles").await, before);

    // Au millésime de la clôture : la commune est rouverte telle qu'elle était
    let report = import(schema, fixtures("fusion/2025-12"), "2026-03").await;
    assert_eq!(report.tables["edi_parcelles"].created, 0);
    assert_eq!(
        count(
            &client,
            &format!(
                "SELECT count(*) FROM {schema}.edi_parcelles WHERE commune = '39548' AND valid_to IS NULL"
            )
        )
        .await,
        186
    );
    // Plus tard : la commune réapparaît normalement
    import(schema, fixtures("fusion/2025-12"), "2026-06").await;
    assert_history_is_consistent(&client, schema, "edi_parcelles").await;
    assert_eq!(
        count(
            &client,
            &format!("SELECT count(*) FROM {schema}._communes WHERE closed")
        )
        .await,
        0
    );
}

/// Importer un autre département au même millésime n'est pas un « réimport » :
/// seules les communes déjà vues à ce millésime sont réexaminées.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "nécessite PostGIS (voir l'en-tête du fichier)"]
async fn same_millesime_in_several_runs() {
    let schema = "test_plusieurs_passes";
    let client = fresh(schema).await;

    import(schema, fixtures("2024-01"), "2024-01").await;
    import(schema, fixtures("outre-mer"), "2024-01").await;
    let first = snapshot(&client, schema, "edi_parcelles").await;

    // Millésime suivant, en deux passes : le Jura, puis l'outre-mer (inchangé)
    let jura = import(schema, fixtures("2026-09"), "2026-09").await;
    assert_eq!(jura.tables["edi_parcelles"].replaced, 0);
    let dom = import(schema, fixtures("outre-mer"), "2026-09").await;
    assert_eq!(dom.communes_unchanged, 4);
    assert_eq!(
        snapshot_query(
            &client,
            &format!("SELECT DISTINCT millesime::text FROM {schema}._communes")
        )
        .await,
        ["2026-09-01"]
    );

    // La seconde passe n'a touché à aucune ligne du Jura ni de l'outre-mer
    let after = snapshot(&client, schema, "edi_parcelles").await;
    let dom_rows = |rows: &[String]| -> Vec<String> {
        rows.iter()
            .filter(|r| r.starts_with("97"))
            .cloned()
            .collect()
    };
    assert_eq!(dom_rows(&after), dom_rows(&first));
    assert_history_is_consistent(&client, schema, "edi_parcelles").await;

    // Corriger le Jura au même millésime reste possible
    let mut forced = options(schema, fixtures("2026-09"), "2026-09");
    forced.force = true;
    let report = run(&forced).await.unwrap();
    assert!(!report.tables["edi_parcelles"].has_changes());
}

/// Colonnes nommées comme les noms internes d'avant (`source`, `valide`)
#[tokio::test(flavor = "multi_thread")]
#[ignore = "nécessite PostGIS (voir l'en-tête du fichier)"]
async fn user_columns_named_source_and_valide() {
    let schema = "test_colonnes";
    let client = fresh(schema).await;
    let config = Config::from_json(
        r#"{"PARCELLE_id": {"table": "p", "fields": [
            {"source": "TEX", "target": "source"},
            {"source": "SUPF", "target": "valide", "data_type": "integer"},
            {"source": "IDU", "target": "order"}]}}"#,
    )
    .unwrap();
    let mut import_options = options(schema, fixtures("2024-01"), "2024-01");
    import_options.layout = config.layout().unwrap();
    let report = run(&import_options).await.unwrap();
    assert_eq!(report.tables["p"].created, 641);
    assert_eq!(
        snapshot_query(
            &client,
            &format!(
                "SELECT concat_ws(' ', source, valide, \"order\") FROM {schema}.p WHERE id = '39001000AB0237'"
            )
        )
        .await,
        ["237 1425 001000AB0237"]
    );
}

/// Une géométrie que la correction aplatit n'est jamais enregistrée vide
#[tokio::test(flavor = "multi_thread")]
#[ignore = "nécessite PostGIS (voir l'en-tête du fichier)"]
async fn repair_never_yields_an_empty_geometry() {
    let client = fresh("test_reparation").await;
    let repair = cadastre_pg::db::merge::repair_expression("g");
    // Type, nombre de parties, aire et, pour un point, sa position
    let repaired = |wkt: &'static str| {
        let sql = format!(
            "SELECT concat_ws(' ', GeometryType(r), ST_NumGeometries(r), ST_Area(r),
                              CASE WHEN ST_Dimension(r) = 0 THEN ST_AsText(r) END)
             FROM (SELECT {repair} AS r FROM (SELECT ST_GeomFromText('{wkt}', 2154) AS g) AS t) AS u"
        );
        let client = &client;
        async move { snapshot_query(client, &sql).await.remove(0) }
    };
    // Nœud papillon : deux triangles, de même dimension que l'original
    assert_eq!(
        repaired("POLYGON((0 0, 2 2, 2 0, 0 2, 0 0))").await,
        "MULTIPOLYGON 2 2"
    );
    // Polygone aplati en ligne par l'arrondi : un point sur ce qu'il en reste
    assert_eq!(
        repaired("POLYGON((0 0, 1 0, 2 0, 0 0))").await,
        "POINT 1 0 POINT(1 0)"
    );
    // Ligne réduite à un point
    assert_eq!(
        repaired("LINESTRING(3 4, 3 4)").await,
        "POINT 1 0 POINT(3 4)"
    );
}

/// Toulouse (même section sous plusieurs préfixes) et Moselle (sections numériques)
#[tokio::test(flavor = "multi_thread")]
#[ignore = "nécessite PostGIS (voir l'en-tête du fichier)"]
async fn prefixes_and_numeric_sections_are_columns() {
    let schema = "test_prefixes";
    let client = fresh(schema).await;
    let workspace = Workspace::new("prefixes");
    for archive in [
        "toulouse/edigeo-31555829AB01",
        "toulouse/edigeo-31555831AB01",
        "moselle/edigeo-570010001901",
    ] {
        let name = format!("{}.tar.bz2", archive.split('/').next_back().unwrap());
        workspace.copy("in", &format!("{archive}.tar.bz2"), &name);
    }
    import(schema, workspace.dir("in"), "2026-09").await;

    let rows: Vec<(String, String, String, i64)> = client
        .query(
            &format!(
                "SELECT commune, prefixe, section, count(*) FROM {schema}.edi_parcelles
                 WHERE id = departement || right(commune, 3) || prefixe || section || lpad(numero, 4, '0')
                 GROUP BY 1, 2, 3 ORDER BY 1, 2, 3"
            ),
            &[],
        )
        .await
        .unwrap()
        .iter()
        .map(|r| (r.get(0), r.get(1), r.get(2), r.get(3)))
        .collect();
    let text = |s: &str| s.to_string();
    assert_eq!(
        rows,
        vec![
            (text("31555"), text("829"), text("AB"), 4),
            (text("31555"), text("831"), text("AB"), 55),
            (text("57001"), text("000"), text("19"), 18),
        ]
    );
    assert_eq!(
        count(
            &client,
            &format!("SELECT count(*) FROM {schema}.edi_parcelles")
        )
        .await,
        77
    );
    assert_eq!(
        count(
            &client,
            &format!("SELECT count(*) FROM {schema}.edi_sections WHERE section IN ('AB', '19')")
        )
        .await,
        3
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "nécessite PostGIS (voir l'en-tête du fichier)"]
async fn incompatible_settings_and_legacy_tables_are_refused() {
    let schema = "test_settings";
    let client = fresh(schema).await;

    import(schema, fixtures("2024-01"), "2024-01").await;

    let mut other_srid = options(schema, fixtures("2026-09"), "2026-09");
    other_srid.srid = 2154;
    let error = format!("{:#}", run(&other_srid).await.unwrap_err());
    assert!(
        error.contains("SRID") && error.contains("--drop-schema"),
        "{error}"
    );

    let mut other_precision = options(schema, fixtures("2026-09"), "2026-09");
    other_precision.precision = Some(5);
    assert!(run(&other_precision).await.is_err());

    let mut other_config = options(schema, fixtures("2026-09"), "2026-09");
    other_config.layout = Config::load("light").unwrap().layout().unwrap();
    let error = format!("{:#}", run(&other_config).await.unwrap_err());
    assert!(error.contains("configuration"), "{error}");

    // Une configuration qui ajoute une table, ou n'en garde qu'une partie, est
    // refusée aussi : toutes les tables d'un schéma avancent ensemble
    let light_schema = "test_settings_light";
    let light_client = fresh(light_schema).await;
    let mut light = options(light_schema, fixtures("2024-01"), "2024-01");
    light.layout = Config::load("light").unwrap().layout().unwrap();
    run(&light).await.unwrap();
    let settings = || async {
        snapshot_query(
            &light_client,
            &format!("SELECT key || '=' || value FROM {light_schema}._cadastre_pg ORDER BY key"),
        )
        .await
    };
    let before = settings().await;
    for preset in ["bati", "full"] {
        let mut other = options(light_schema, fixtures("2026-09"), "2026-09");
        other.layout = Config::load(preset).unwrap().layout().unwrap();
        let error = format!("{:#}", run(&other).await.unwrap_err());
        assert!(
            error.contains("mêmes tables") && error.contains("--drop-table"),
            "{preset} : {error}"
        );
    }
    let subset = Config::from_json(
        r#"{"COMMUNE_id": {"table": "edi_communes", "fields": [{"source": "TEX2", "target": "nom"}]}}"#,
    )
    .unwrap();
    let mut other = options(light_schema, fixtures("2026-09"), "2026-09");
    other.layout = subset.layout().unwrap();
    assert!(run(&other).await.is_err());
    // Aucune de ces tentatives n'a modifié les paramètres ni le registre
    assert_eq!(settings().await, before);
    assert_eq!(
        count(
            &light_client,
            &format!(
                "SELECT count(*) FROM {light_schema}._archives WHERE millesime > '2024-01-01'"
            )
        )
        .await,
        0
    );
    // `drop_tables` supprime aussi les tables d'une configuration précédente
    let mut bati = options(light_schema, fixtures("2026-09"), "2026-09");
    bati.layout = Config::load("bati").unwrap().layout().unwrap();
    bati.drop_tables = true;
    run(&bati).await.unwrap();
    assert_eq!(
        snapshot_query(
            &light_client,
            &format!(
                "SELECT tablename::text FROM pg_tables WHERE schemaname = '{light_schema}' ORDER BY 1"
            )
        )
        .await,
        ["_archives", "_cadastre_pg", "_communes", "_imports", "edi_batiments"]
    );

    // Rien n'a été touché par ces tentatives
    assert_eq!(
        count(
            &client,
            &format!("SELECT count(*) FROM {schema}.edi_parcelles")
        )
        .await,
        641
    );

    // `drop_tables` repart de zéro sans supprimer le reste du schéma
    client
        .batch_execute(&format!("CREATE TABLE {schema}.autre (x int)"))
        .await
        .unwrap();
    other_config.drop_tables = true;
    run(&other_config).await.unwrap();
    assert_eq!(
        count(
            &client,
            &format!("SELECT count(*) FROM {schema}.edi_parcelles")
        )
        .await,
        643
    );
    assert_eq!(
        count(&client, &format!("SELECT count(*) FROM {schema}.autre")).await,
        0
    );

    // Tables d'une ancienne version de l'outil (sans table de paramètres)
    client
        .batch_execute(&format!(
            "DROP SCHEMA {schema} CASCADE; CREATE SCHEMA {schema};
             CREATE TABLE {schema}.edi_parcelles (id text, geometry geometry, valid_from date, valid_to date)"
        ))
        .await
        .unwrap();
    let error = format!(
        "{:#}",
        run(&options(schema, fixtures("2024-01"), "2024-01"))
            .await
            .unwrap_err()
    );
    assert!(
        error.contains("ancien format") && error.contains("--drop-schema"),
        "{error}"
    );

    let mut drop_schema = options(schema, fixtures("2024-01"), "2024-01");
    drop_schema.drop_schema = true;
    run(&drop_schema).await.unwrap();
    assert_eq!(
        count(
            &client,
            &format!("SELECT count(*) FROM {schema}.edi_parcelles")
        )
        .await,
        641
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "nécessite PostGIS (voir l'en-tête du fichier)"]
async fn only_one_import_at_a_time_per_schema() {
    let schema = "test_lock";
    let holder = fresh(schema).await;
    schema::lock(&holder, schema).await.unwrap();

    let error = format!(
        "{:#}",
        run(&options(schema, fixtures("2024-01"), "2024-01"))
            .await
            .unwrap_err()
    );
    assert!(error.contains("déjà en cours"), "{error}");

    schema::unlock(&holder, schema).await.unwrap();

    // Un import rend le verrou dès qu'il se termine, qu'il réussisse ou non :
    // des imports enchaînés ne se gênent jamais
    for _ in 0..5 {
        run(&options(schema, fixtures("2024-01"), "2024-01"))
            .await
            .unwrap();
        assert!(run(&options(schema, fixtures("2024-01"), "2023-01"))
            .await
            .is_err());
    }
    schema::lock(&holder, schema).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "nécessite PostGIS (voir l'en-tête du fichier)"]
async fn outre_mer_is_reprojected_like_postgis_does() {
    let client = fresh("test_dom").await;
    client
        .batch_execute("DROP SCHEMA IF EXISTS test_dom_natif CASCADE")
        .await
        .unwrap();

    // Un lot par commune : le découpage ne doit rien changer au résultat
    let mut wgs84 = options("test_dom", fixtures("outre-mer"), "2025-01");
    wgs84.batch_archives = 1;
    let report = run(&wgs84).await.unwrap();
    assert!(report.is_success());
    assert_eq!((report.archives_imported, report.communes_imported), (4, 4));

    let departements: Vec<String> = client
        .query(
            "SELECT DISTINCT departement FROM test_dom.edi_parcelles ORDER BY 1",
            &[],
        )
        .await
        .unwrap()
        .iter()
        .map(|r| r.get(0))
        .collect();
    assert_eq!(departements, ["971", "973", "974", "976"]);

    // Référence : les coordonnées natives de chaque territoire, reprojetées par PostGIS (PROJ)
    for (commune, epsg) in [
        ("97101", 5490),
        ("97302", 2972),
        ("97411", 2975),
        ("97611", 4471),
    ] {
        let schema = "test_dom_natif";
        let archive = fixtures(&format!("outre-mer/edigeo-{commune}000AB01.tar.bz2"));
        let mut native = options(schema, archive, "2025-01");
        native.srid = epsg;
        native.drop_schema = true;
        run(&native).await.unwrap();

        let row = client
            .query_one(
                &format!(
                    "SELECT count(*), max(ST_HausdorffDistance(
                         ST_Transform(w.geometry, {epsg}), n.geometry))
                     FROM test_dom.edi_parcelles w JOIN {schema}.edi_parcelles n USING (id)"
                ),
                &[],
            )
            .await
            .unwrap();
        let (parcelles, distance): (i64, f64) = (row.get(0), row.get(1));
        assert!(parcelles > 50, "{commune} : {parcelles} parcelles");
        // 7 décimales en degrés : arrondi inférieur à 1 cm
        assert!(
            distance < 0.012,
            "{commune} : écart de {distance} m avec PROJ"
        );
    }
    client
        .batch_execute("DROP SCHEMA test_dom_natif CASCADE")
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "nécessite PostGIS (voir l'en-tête du fichier)"]
async fn conic_conformal_archives_give_the_same_parcels_as_lambert_93() {
    let client = fresh("test_cc").await;
    client
        .batch_execute("DROP SCHEMA IF EXISTS test_l93 CASCADE")
        .await
        .unwrap();

    let mut cc = options("test_cc", fixtures("cc"), "2026-09");
    cc.srid = 2154;
    run(&cc).await.unwrap();
    let mut lambert = options("test_l93", fixtures(&format!("2026-09/{AB}")), "2026-09");
    lambert.srid = 2154;
    run(&lambert).await.unwrap();

    // En Lambert 93 natif, les coordonnées sont celles du fichier, au centimètre
    let first: String = client
        .query_one(
            "SELECT ST_AsText(ST_PointN(ST_ExteriorRing(geometry), 1)) FROM test_l93.edi_parcelles
             WHERE id = '39001000AB0237'",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(first, "POINT(878742.89 6666481.24)");

    let row = client
        .query_one(
            "SELECT count(*), max(ST_HausdorffDistance(a.geometry, b.geometry))
             FROM test_cc.edi_parcelles a JOIN test_l93.edi_parcelles b USING (id)",
            &[],
        )
        .await
        .unwrap();
    let (parcelles, distance): (i64, f64) = (row.get(0), row.get(1));
    assert_eq!(parcelles, 307);
    assert!(
        distance < 0.02,
        "écart de {distance} m entre CC47 et Lambert 93"
    );
    client
        .batch_execute("DROP SCHEMA test_l93 CASCADE")
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "nécessite PostGIS (voir l'en-tête du fichier)"]
async fn bati_preset_links_buildings_to_parcels() {
    let schema = "test_bati";
    let client = fresh(schema).await;

    let mut bati = options(schema, fixtures("2026-09"), "2026-09");
    bati.layout = Config::load("bati").unwrap().layout().unwrap();
    bati.skip_indexes = true;
    run(&bati).await.unwrap();

    assert_eq!(
        count(
            &client,
            &format!("SELECT count(*) FROM {schema}.edi_batiments")
        )
        .await,
        260
    );
    // Chaque parcelle référencée existe et touche bien le bâtiment
    let row = client
        .query_one(
            &format!(
                "SELECT count(*), count(*) FILTER (WHERE cardinality(parcelle_ids) > 1),
                        count(*) FILTER (WHERE dur IS NULL)
                 FROM {schema}.edi_batiments WHERE cardinality(parcelle_ids) > 0"
            ),
            &[],
        )
        .await
        .unwrap();
    let (linked, several, without_dur): (i64, i64, i64) = (row.get(0), row.get(1), row.get(2));
    assert!(linked >= 250, "{linked} bâtiments rattachés");
    assert!(several > 10, "{several} bâtiments sur plusieurs parcelles");
    assert_eq!(without_dur, 0);
    // Sans index de consultation demandé, seul l'index d'unicité existe
    assert_eq!(
        count(&client, &format!("SELECT count(*) FROM pg_indexes WHERE schemaname = '{schema}' AND tablename = 'edi_batiments'")).await,
        2
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "nécessite PostGIS (voir l'en-tête du fichier)"]
async fn ssl_require_is_enforced() {
    // Le serveur de test ne propose pas TLS : `require` doit échouer, `prefer` passer
    let mut config = DbConfig::from_env().unwrap();
    config.ssl = SslMode::Require;
    assert!(config.connect().await.is_err());
    config.ssl = SslMode::Prefer;
    assert!(config.connect().await.is_ok());
    config.ssl = SslMode::Disable;
    config.password = Some("mauvais mot de passe".into());
    let error = format!("{:#}", config.connect().await.unwrap_err());
    assert!(
        error.contains("connexion à PostgreSQL impossible"),
        "{error}"
    );
}

/// Ce test n'a pas besoin de base : l'erreur survient avant toute connexion
#[tokio::test]
async fn two_millesimes_in_one_run_are_refused() {
    let mut options = options("inutile", fixtures(""), "2026-09");
    options.db.host = "hote.invalide".into();
    let error = format!("{:#}", run(&options).await.unwrap_err());
    assert!(error.contains("fournie deux fois"), "{error}");
}
