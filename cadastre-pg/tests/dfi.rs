//! Import des DFI contre une vraie base PostGIS.
//!
//! Ignoré par défaut, comme les tests de `postgres.rs` (même base, mêmes
//! variables `PG*`) :
//!
//! ```sh
//! cargo test -p cadastre-pg --test dfi -- --include-ignored
//! ```

use std::io::Write;
use std::path::{Path, PathBuf};

use cadastre_pg::db::DbConfig;
use cadastre_pg::dfi::{self, DfiOptions};
use tokio_postgres::Client;

const SCHEMA: &str = "test_dfi";
const PARCELLES: &str = "test_dfi_parcelles";

/// Une ligne DFI du Territoire de Belfort, commune 90001, au format DGFiP
fn line(dfi: &str, lot: &str, nature: u8, date: &str, typ: u8, cells: &[&str]) -> String {
    let cells: String = cells.iter().map(|c| format!("{c};")).collect();
    format!(
        "900;001;000;{dfi};{nature};{date};XXXXXREDACTEURDUDOCUMENTXXXXXX;XNUMX;{lot};{typ};{cells}\r\n"
    )
}

/// Archive zip contenant un fichier départemental (le 90 seul : import partiel).
/// `suite` ajoute une division de D0300 : une autre archive, d'empreinte différente.
fn archive(dir: &Path, name: &str, suite: bool) -> PathBuf {
    let mut content = [
        // 1989 : D0095 divisée en D0212 et D0213
        line("0000150", "00001", 1, "19890807", 1, &[" D0095"]),
        line("0000150", "00001", 1, "19890807", 2, &[" D0212", " D0213"]),
        // 2001 : D0213 réunie avec D0100 en D0300
        line("0000200", "00001", 1, "20010315", 1, &[" D0100", " D0213"]),
        line("0000200", "00001", 1, "20010315", 2, &[" D0300"]),
        // 2010 : D0212 passe au domaine public
        line("0000300", "00001", 1, "20100102", 1, &[" D0212"]),
        line("0000300", "00001", 1, "20100102", 2, &[]),
        // 2012 : D0500 divisée en D0501 et D0502, puis D0502 passe au domaine public
        line("0000500", "00001", 1, "20120305", 1, &[" D0500"]),
        line("0000500", "00001", 1, "20120305", 2, &[" D0501", " D0502"]),
        line("0000501", "00001", 1, "20130610", 1, &[" D0502"]),
        line("0000501", "00001", 1, "20130610", 2, &[]),
        // 2025 : D0700 divisée en D0701 et D0702, trop récentes pour le cadastre
        line("0000700", "00001", 5, "20250115", 1, &[" D0700"]),
        line("0000700", "00001", 5, "20250115", 2, &[" D0701", " D0702"]),
    ]
    .concat();
    if suite {
        // 2015 : D0300 divisée en D0400 et D0401
        content += &line("0000400", "00001", 1, "20150601", 1, &[" D0300"]);
        content += &line("0000400", "00001", 1, "20150601", 2, &[" D0400", " D0401"]);
    }
    let path = dir.join(name);
    let mut zip = zip::ZipWriter::new(std::fs::File::create(&path).unwrap());
    zip.start_file(
        "dfiano-dep900-01102026.txt",
        zip::write::SimpleFileOptions::default(),
    )
    .unwrap();
    zip.write_all(content.as_bytes()).unwrap();
    zip.finish().unwrap();
    path
}

fn options(dir: &Path, zip: PathBuf) -> DfiOptions {
    DfiOptions {
        db: DbConfig::from_env().unwrap(),
        schema: SCHEMA.into(),
        parcelles: format!("{PARCELLES}.parcelles"),
        millesime: None,
        zips: vec![zip],
        cache_dir: dir.join("cache"),
        jobs: 2,
        force: false,
        allow_partial: true,
        unlogged: false,
        purge: false,
    }
}

async fn rows(client: &Client, sql: &str) -> Vec<String> {
    client
        .query(sql, &[])
        .await
        .unwrap()
        .iter()
        .map(|row| row.get(0))
        .collect()
}

async fn imports(client: &Client) -> i64 {
    client
        .query_one(&format!("SELECT count(*) FROM {SCHEMA}._dfi_imports"), &[])
        .await
        .unwrap()
        .get(0)
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "nécessite PostGIS (voir l'en-tête du fichier)"]
async fn dfi_import_and_sql_functions() {
    let client = DbConfig::from_env().unwrap().connect().await.expect(
        "base de test injoignable : définir PGHOST, PGPORT, PGUSER, PGPASSWORD et PGDATABASE",
    );
    client
        .batch_execute(&format!(
            "DROP SCHEMA IF EXISTS {SCHEMA} CASCADE;
             DROP SCHEMA IF EXISTS {SCHEMA}_import CASCADE;
             DROP SCHEMA IF EXISTS {PARCELLES} CASCADE;
             CREATE SCHEMA {PARCELLES};
             CREATE TABLE {PARCELLES}.parcelles (
                 id text, geometry geometry, valid_from date, valid_to date);
             -- Seules D0212 et la réunion D0300 ont une géométrie. Une version
             -- sans géométrie ne compte pas : D0213 n'en a aucune autre, et la
             -- version la plus récente de D0300 n'en a pas
             INSERT INTO {PARCELLES}.parcelles VALUES
                 ('900010000D0300', 'POLYGON((1 0,2 0,2 1,1 1,1 0))', '2017-02-13', '2020-01-01'),
                 ('900010000D0300', NULL, '2020-01-01', NULL),
                 ('900010000D0213', NULL, '2017-02-13', '2018-01-01'),
                 ('900010000D0212', 'POLYGON((0 0,1 0,1 1,0 1,0 0))', '2017-02-13', '2018-01-01'),
                 ('900010000D0501', 'POLYGON((5 0,6 0,6 1,5 1,5 0))', '2017-02-13', NULL),
                 ('900010000D0700', 'POLYGON((7 0,9 0,9 1,7 1,7 0))', '2017-02-13', NULL);
             -- Le schéma accueille déjà le journal de l'import du cadastre
             CREATE SCHEMA {SCHEMA};
             CREATE TABLE {SCHEMA}._imports (import_id bigint PRIMARY KEY, millesime date NOT NULL);"
        ))
        .await
        .unwrap();

    let dir = std::env::temp_dir().join(format!("cadastre-pg-dfi-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let zip = archive(&dir, "dfi-test.zip", false);

    // Un autre import DFI tient le verrou du schéma
    let key = format!("cadastre-pg:dfi:{SCHEMA}");
    client
        .execute("SELECT pg_advisory_lock(hashtextextended($1, 0))", &[&key])
        .await
        .unwrap();
    let error = dfi::import(&options(&dir, zip.clone())).await.unwrap_err();
    assert!(error.to_string().contains("déjà en cours"), "{error:#}");
    client
        .execute(
            "SELECT pg_advisory_unlock(hashtextextended($1, 0))",
            &[&key],
        )
        .await
        .unwrap();

    // Un schéma <schéma>_import qui ne vient pas d'un import n'est pas supprimé
    client
        .batch_execute(&format!("CREATE SCHEMA {SCHEMA}_import"))
        .await
        .unwrap();
    let error = dfi::import(&options(&dir, zip.clone())).await.unwrap_err();
    assert!(
        error.to_string().contains("ne vient pas d'un import DFI"),
        "{error:#}"
    );
    client
        .batch_execute(&format!("DROP SCHEMA {SCHEMA}_import"))
        .await
        .unwrap();

    // Sans --allow-partial, un millésime incomplet est refusé
    let mut complete = options(&dir, zip.clone());
    complete.allow_partial = false;
    let error = dfi::import(&complete).await.unwrap_err();
    assert!(
        error.to_string().contains("départements absents"),
        "{error:#}"
    );

    // Premier import
    let report = dfi::import(&options(&dir, zip.clone())).await.unwrap();
    assert!(!report.already_imported);
    assert_eq!(report.millesime, "2026-10");
    assert_eq!(report.files, 1);
    assert_eq!(report.missing_deps.len(), 100);
    assert_eq!((report.stats.mouvements, report.stats.filiations), (6, 10));
    assert_eq!(report.stats.sans_fille, 2);
    assert_eq!(
        report.geocoding.as_deref(),
        Some("test_dfi_parcelles.parcelles")
    );

    // Schéma de travail basculé puis supprimé
    let stage: bool = client
        .query_one(
            "SELECT to_regnamespace($1) IS NULL",
            &[&format!("{SCHEMA}_import")],
        )
        .await
        .unwrap()
        .get(0);
    assert!(stage);

    // Parcours de la filiation
    assert_eq!(
        rows(
            &client,
            &format!(
                "SELECT parcelle || ':' || niveau FROM {SCHEMA}.descendants('900010000D0095')"
            )
        )
        .await,
        ["900010000D0212:1", "900010000D0213:1", "900010000D0300:2"]
    );
    assert_eq!(
        rows(
            &client,
            &format!("SELECT parcelle FROM {SCHEMA}.ancetres('900010000D0300')")
        )
        .await,
        ["900010000D0100", "900010000D0213", "900010000D0095"]
    );

    // Géocodage par les descendantes : D0212 et D0300 (qui déborde, réunion)
    let row = client
        .query_one(
            &format!(
                "SELECT methode, sources, complet, deborde, ST_Area(geom)
                 FROM {SCHEMA}.geocode('900010000D0095')"
            ),
            &[],
        )
        .await
        .unwrap();
    assert_eq!(row.get::<_, String>(0), "descendants");
    assert_eq!(
        row.get::<_, Vec<String>>(1),
        ["900010000D0212", "900010000D0300"]
    );
    assert!(row.get::<_, bool>(2));
    assert!(row.get::<_, bool>(3));
    assert_eq!(row.get::<_, f64>(4), 2.0);

    // Profondeur limitée : rien à 0, les filles seules à 1
    for (profondeur, attendu) in [(0, 0), (1, 2), (2, 3)] {
        let found = rows(
            &client,
            &format!("SELECT parcelle FROM {SCHEMA}.descendants('900010000D0095', {profondeur})"),
        )
        .await;
        assert_eq!(found.len(), attendu, "profondeur {profondeur}");
    }

    // Une branche passe au domaine public : géométrie incomplète, sans débord
    let row = client
        .query_one(
            &format!(
                "SELECT methode, sources, complet, deborde, ST_Area(geom)
                 FROM {SCHEMA}.geocode('900010000D0500')"
            ),
            &[],
        )
        .await
        .unwrap();
    assert_eq!(row.get::<_, String>(0), "descendants");
    assert_eq!(row.get::<_, Vec<String>>(1), ["900010000D0501"]);
    assert!(!row.get::<_, bool>(2) && !row.get::<_, bool>(3));
    assert_eq!(row.get::<_, f64>(4), 1.0);

    // Parcelle trop récente : géométrie de la mère, qui déborde (division)
    let row = client
        .query_one(
            &format!(
                "SELECT methode, sources, complet, deborde, ST_Area(geom)
                 FROM {SCHEMA}.geocode('900010000D0701')"
            ),
            &[],
        )
        .await
        .unwrap();
    assert_eq!(row.get::<_, String>(0), "ancetres");
    assert_eq!(row.get::<_, Vec<String>>(1), ["900010000D0700"]);
    assert!(row.get::<_, bool>(2) && row.get::<_, bool>(3));
    assert_eq!(row.get::<_, f64>(4), 2.0);

    // Parcelle inconnue : rien
    let row = client
        .query_one(
            &format!(
                "SELECT methode IS NULL AND geom IS NULL AND sources IS NULL
                 FROM {SCHEMA}.geocode('900010000D9999')"
            ),
            &[],
        )
        .await
        .unwrap();
    assert!(row.get::<_, bool>(0));

    // Géocodage direct : la version la plus récente qui a une géométrie
    let row = client
        .query_one(
            &format!("SELECT methode, ST_Area(geom) FROM {SCHEMA}.geocode('900010000D0300')"),
            &[],
        )
        .await
        .unwrap();
    assert_eq!(row.get::<_, String>(0), "directe");
    assert_eq!(row.get::<_, f64>(1), 1.0);

    // Mêmes archives : rien n'est refait
    let again = dfi::import(&options(&dir, zip.clone())).await.unwrap();
    assert!(again.already_imported);
    assert_eq!(again.millesime, "2026-10");

    // Réimport forcé, sans table de parcelles : géocodage absent. Les droits
    // accordés sur les tables remplacées sont reportés sur les nouvelles.
    client
        .batch_execute(&format!("GRANT SELECT ON {SCHEMA}.filiation TO PUBLIC"))
        .await
        .unwrap();
    let mut forced = options(&dir, zip.clone());
    forced.force = true;
    forced.parcelles = format!("{PARCELLES}.absente");
    let report = dfi::import(&forced).await.unwrap();
    assert!(!report.already_imported && report.geocoding.is_none());
    assert_eq!(imports(&client).await, 2);
    let row = client
        .query_one(
            &format!(
                "SELECT to_regprocedure('{SCHEMA}.geocode(text, integer)') IS NULL,
                        EXISTS (SELECT 1 FROM pg_class c, aclexplode(c.relacl) x
                                WHERE c.oid = '{SCHEMA}.filiation'::regclass
                                  AND x.grantee = 0 AND x.privilege_type = 'SELECT')"
            ),
            &[],
        )
        .await
        .unwrap();
    assert!(row.get::<_, bool>(0), "fonction geocode périmée conservée");
    assert!(row.get::<_, bool>(1), "droit de lecture perdu");
    assert_eq!(
        rows(
            &client,
            &format!("SELECT parcelle FROM {SCHEMA}.descendants('900010000D0213')")
        )
        .await,
        ["900010000D0300"]
    );

    // Les fonctions se réinstallent sans réimport
    let geocoding = dfi::install_functions(
        &DbConfig::from_env().unwrap(),
        SCHEMA,
        &format!("{PARCELLES}.parcelles"),
    )
    .await
    .unwrap();
    assert!(geocoding.is_some());

    // Une autre archive remplace l'import…
    let descendants_of_d0300 =
        format!("SELECT parcelle FROM {SCHEMA}.descendants('900010000D0300')");
    let suite = archive(&dir, "dfi-test-suite.zip", true);
    let report = dfi::import(&options(&dir, suite)).await.unwrap();
    assert!(!report.already_imported);
    assert_eq!(report.stats.mouvements, 7);
    assert_eq!(rows(&client, &descendants_of_d0300).await.len(), 2);

    // … et revenir à la première n'est pas « déjà importé » : seul le dernier
    // import est en place
    let report = dfi::import(&options(&dir, zip.clone())).await.unwrap();
    assert!(!report.already_imported);
    assert_eq!(imports(&client).await, 4);
    assert!(rows(&client, &descendants_of_d0300).await.is_empty());

    // Des tables vidées (arrêt brutal après un import --unlogged) sont rechargées
    client
        .batch_execute(&format!("TRUNCATE {SCHEMA}.mouvement, {SCHEMA}.filiation"))
        .await
        .unwrap();
    let report = dfi::import(&options(&dir, zip)).await.unwrap();
    assert!(!report.already_imported);
    assert_eq!(imports(&client).await, 5);

    // Un schéma dont le nom est un mot réservé de SQL
    let mut reserved = options(&dir, archive(&dir, "dfi-test-order.zip", false));
    reserved.schema = "order".into();
    client
        .batch_execute(
            "DROP SCHEMA IF EXISTS \"order\" CASCADE; DROP SCHEMA IF EXISTS order_import CASCADE",
        )
        .await
        .unwrap();
    let report = dfi::import(&reserved).await.unwrap();
    assert!(report.geocoding.is_some());
    assert_eq!(
        rows(
            &client,
            "SELECT parcelle FROM \"order\".descendants('900010000D0095')"
        )
        .await
        .len(),
        3
    );
    assert!(dfi::import(&reserved).await.unwrap().already_imported);
    client
        .batch_execute("DROP SCHEMA \"order\" CASCADE")
        .await
        .unwrap();

    let _ = std::fs::remove_dir_all(&dir);
}

/// L'erreur survient avant toute connexion
#[tokio::test]
async fn invalid_schema_is_refused() {
    let mut options = options(Path::new("."), PathBuf::from("absent.zip"));
    options.schema = "Dfi; DROP".into();
    options.db.host = "hote.invalide".into();
    let error = format!("{:#}", dfi::import(&options).await.unwrap_err());
    assert!(error.contains("schéma invalide"), "{error}");

    // De même pour la table des parcelles
    options.schema = SCHEMA.into();
    options.parcelles = "sans_schema".into();
    let error = format!("{:#}", dfi::import(&options).await.unwrap_err());
    assert!(error.contains("schema.table"), "{error}");
}

/// La DGFiP a publié des 7z nommés `.zip`, contenant un zip par département
#[test]
fn seven_zip_named_zip_is_inventoried() {
    use cadastre_pg::dfi::source;

    let dir = std::env::temp_dir().join(format!("cadastre-pg-dfi-7z-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let inner = archive(&dir, "dfiano-dep900-01102026.zip", false);
    let seven = dir.join("livraison.zip");
    let mut writer = sevenz_rust2::ArchiveWriter::create(&seven).unwrap();
    writer
        .push_archive_entry(
            sevenz_rust2::ArchiveEntry::from_path(
                &inner,
                "dossier/dfiano-dep900-01102026.zip".to_string(),
            ),
            Some(std::fs::File::open(&inner).unwrap()),
        )
        .unwrap();
    writer.finish().unwrap();
    assert!(source::is_seven_zip(&seven).unwrap());
    assert!(!source::is_seven_zip(&inner).unwrap());

    let work = dir.join("7z");
    let members = source::list_members(std::slice::from_ref(&seven), &work).unwrap();
    assert_eq!(members.len(), 1);
    assert_eq!((members[0].dep.as_str(), members[0].mois), ("900", 10));
    assert_eq!(source::millesime_of_members(&members).unwrap(), (2026, 10));
    let data = source::read_member(&members[0]).unwrap();
    assert!(data.starts_with(b"900;001;000;0000150;1;19890807;"));
    // L'extraction est réutilisée d'une exécution à l'autre
    assert_eq!(source::list_members(&[seven], &work).unwrap().len(), 1);

    let _ = std::fs::remove_dir_all(&dir);
}
