//! Conversion d'une archive EDIGEO en lignes prêtes pour `COPY`
//!
//! Tout le travail coûteux en calcul (reprojection, encodage, empreintes) est
//! fait ici, hors de la base, et peut tourner dans un thread dédié.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use anyhow::Result;
use edigeo::{ArchiveName, EdigeoError, Feature, ParseResult};
use geo::Geometry;

use crate::config::{ColumnSpec, DataType, Layout, Source};
use crate::date::Date;
use crate::reproject::{round_geometry, source_epsg, Reprojector};
use crate::wkb;

/// Taille de l'empreinte d'une ligne, en octets
pub const HASH_LEN: usize = 16;

/// Lignes d'une archive pour une table
#[derive(Debug, Default)]
pub struct TableRows {
    /// Données au format texte de `COPY`
    pub data: Vec<u8>,
    /// Nombre de lignes
    pub rows: usize,
}

/// Résultat de la conversion d'une archive
#[derive(Debug, Default)]
pub struct ArchiveRows {
    /// Lignes par table, dans l'ordre de [`Layout::tables`]
    pub tables: Vec<TableRows>,
    /// Objets identifiés (parcelles, sections…) dont le contour est inexploitable
    /// dans l'archive : conservés avec un simple point de position, ou sans
    /// géométrie si l'archive ne donne aucune coordonnée
    pub without_geometry: Vec<String>,
    /// Objets anonymes écartés parce que leur contour est inexploitable
    pub rejected: Vec<String>,
    /// L'archive n'a pas de fichier THF (lue avec l'encodage par défaut)
    pub thf_missing: bool,
    /// Valeurs d'attributs non convertibles dans le type demandé (remplacées par NULL)
    pub bad_values: usize,
    /// Pour chaque colonne concernée (`table.colonne`), un exemple de valeur non convertible
    pub bad_value_examples: BTreeMap<String, String>,
}

/// Convertit des objets EDIGEO en lignes de table
#[derive(Debug, Clone)]
pub struct Encoder {
    layout: Layout,
    srid: u32,
    precision: u8,
}

impl Encoder {
    /// `srid` : système de coordonnées des tables ; `precision` : décimales conservées
    pub fn new(layout: Layout, srid: u32, precision: u8) -> Self {
        Self {
            layout,
            srid,
            precision,
        }
    }

    /// Convertit le contenu d'une archive.
    ///
    /// `source` identifie l'archive (nom de fichier) dans la table de transit.
    pub fn encode(
        &self,
        parsed: &ParseResult,
        archive: &ArchiveName,
        source: &str,
    ) -> Result<ArchiveRows> {
        let epsg = source_epsg(parsed.projection.epsg, Some(&archive.commune));
        let reprojector = Reprojector::new(epsg, self.srid)?;
        let prefix = archive.id_prefix();
        let context = SheetContext::new(parsed);

        let (without_geometry, rejected) =
            split_geometry_errors(parsed, |t| self.layout.table_index(t).is_some());
        let mut out = ArchiveRows {
            tables: self
                .layout
                .tables
                .iter()
                .map(|_| TableRows::default())
                .collect(),
            without_geometry,
            rejected,
            thf_missing: parsed.thf_missing,
            bad_values: 0,
            bad_value_examples: BTreeMap::new(),
        };

        // Ordre déterministe : types triés, objets déjà triés par le parser
        let mut feature_types: Vec<&String> = parsed.features.keys().collect();
        feature_types.sort();

        let mut source_wkb = Vec::new();
        let mut target_wkb = Vec::new();
        let mut values: Vec<Option<String>> = Vec::new();

        for feature_type in feature_types {
            let Some(table_index) = self.layout.table_index(feature_type) else {
                continue;
            };
            let table = &self.layout.tables[table_index];
            let rows = &mut out.tables[table_index];

            for feature in &parsed.features[feature_type] {
                // Sans contour exploitable : un simple point de position pour un
                // objet identifié (rien si l'archive ne donne aucune coordonnée)
                let position;
                let source_geometry = match &feature.geometry {
                    Some(geometry) => Some(geometry),
                    None if is_identified(feature) => {
                        position = position_geometry(feature);
                        position.as_ref()
                    }
                    None => continue,
                };
                let geometry = match source_geometry.map(|g| reprojector.transform_geometry(g)) {
                    Some(Ok(g)) => Some(round_geometry(&g, self.precision)),
                    Some(Err(error)) => {
                        out.rejected
                            .push(format!("{feature_type} {} : {error}", feature.id));
                        continue;
                    }
                    None => None,
                };

                source_wkb.clear();
                if let Some(geometry) = source_geometry {
                    wkb::write(geometry, None, &mut source_wkb)?;
                }
                target_wkb.clear();
                if let Some(geometry) = &geometry {
                    wkb::write(geometry, Some(self.srid), &mut target_wkb)?;
                }

                values.clear();
                for column in &table.columns {
                    let (value, bad) = column_value(column, feature, &context, prefix);
                    if let Some(raw) = bad {
                        out.bad_values += 1;
                        out.bad_value_examples
                            .entry(format!("{}.{}", table.name, column.name))
                            .or_insert(raw);
                    }
                    values.push(value);
                }

                // L'empreinte porte sur la géométrie d'origine (indépendante de la
                // reprojection ; de longueur nulle si elle est absente) et sur les
                // valeurs des colonnes
                let mut hasher = blake3::Hasher::new();
                hasher.update(&(source_wkb.len() as u64).to_le_bytes());
                hasher.update(&source_wkb);
                for value in &values {
                    match value {
                        None => hasher.update(&[0]),
                        Some(v) => hasher
                            .update(&[1])
                            .update(&(v.len() as u64).to_le_bytes())
                            .update(v.as_bytes()),
                    };
                }
                let hash = hasher.finalize();

                // source, id, departement, commune, colonnes…, geometry, row_hash
                let buf = &mut rows.data;
                push_copy_text(buf, source);
                buf.push(b'\t');
                // Un IDU commence par les trois derniers chiffres du code commune :
                // les deux premiers suffisent à le compléter. Un identifiant
                // interne (`Objet_123`) reçoit le département entier, sinon deux
                // départements d'outre-mer partageraient le préfixe « 97 ».
                let anonymous = feature.id == feature.object_id;
                push_copy_text(
                    buf,
                    if anonymous {
                        archive.departement()
                    } else {
                        prefix
                    },
                );
                push_copy_text(buf, &feature.id);
                buf.push(b'\t');
                push_copy_text(buf, archive.departement());
                buf.push(b'\t');
                push_copy_text(buf, &archive.commune);
                buf.push(b'\t');
                for value in &values {
                    match value {
                        None => buf.extend_from_slice(b"\\N"),
                        Some(v) => push_copy_text(buf, v),
                    }
                    buf.push(b'\t');
                }
                if geometry.is_some() {
                    wkb::push_hex(&target_wkb, buf);
                } else {
                    buf.extend_from_slice(b"\\N");
                }
                buf.extend_from_slice(b"\t\\\\x");
                wkb::push_hex(&hash.as_bytes()[..HASH_LEN], buf);
                buf.push(b'\n');
                rows.rows += 1;
            }
        }

        Ok(out)
    }
}

/// Un objet porteur d'un identifiant cadastral (`IDU` : commune, section,
/// parcelle…) est conservé même si son contour est inexploitable : son
/// existence, son numéro et ses attributs restent des informations. Un objet
/// anonyme (bâtiment, borne…) dans ce cas n'apporte rien et est écarté.
pub fn is_identified(feature: &Feature) -> bool {
    feature
        .properties
        .get("IDU")
        .is_some_and(|idu| !idu.trim().is_empty())
}

/// Géométrie de remplacement d'un objet sans contour exploitable : un point
/// situé au centre du tracé présent dans l'archive, s'il y en a un.
pub fn position_geometry(feature: &Feature) -> Option<Geometry> {
    feature.approximate_position.map(Geometry::Point)
}

/// Répartit les géométries inexploitables d'une archive entre objets conservés
/// sans leur contour et objets écartés. `exported` indique les types d'objets retenus.
pub fn split_geometry_errors(
    parsed: &ParseResult,
    exported: impl Fn(&str) -> bool,
) -> (Vec<String>, Vec<String>) {
    let kept: HashSet<(&str, &str)> = parsed
        .features
        .iter()
        .flat_map(|(feature_type, features)| {
            features
                .iter()
                .filter(|f| f.geometry.is_none() && is_identified(f))
                .map(move |f| (feature_type.as_str(), f.id.as_str()))
        })
        .collect();

    let (mut without_geometry, mut rejected) = (Vec::new(), Vec::new());
    for error in &parsed.errors {
        match error {
            EdigeoError::InvalidGeometry {
                entity_id,
                feature_type,
                ..
            } => {
                if !exported(feature_type) {
                    continue;
                }
                if kept.contains(&(feature_type.as_str(), entity_id.as_str())) {
                    without_geometry.push(error.to_string());
                } else {
                    rejected.push(error.to_string());
                }
            }
            other => rejected.push(other.to_string()),
        }
    }
    (without_geometry, rejected)
}

/// Informations partagées par tous les objets d'une feuille
struct SheetContext<'a> {
    commune_idu: Option<&'a str>,
    section_idu: Option<&'a str>,
    /// (type, identifiant d'objet) → IDU des parcelles associées
    parcelles: HashMap<(&'a str, &'a str), BTreeSet<&'a str>>,
}

impl<'a> SheetContext<'a> {
    fn new(parsed: &'a ParseResult) -> Self {
        let idu_of = |feature_type: &str| {
            parsed
                .features
                .get(feature_type)
                .and_then(|features| features.first())
                .and_then(|f| f.properties.get("IDU"))
                .map(String::as_str)
                .filter(|idu| !idu.is_empty())
        };

        let mut parcelles: HashMap<(&str, &str), BTreeSet<&str>> = HashMap::new();
        for relation in &parsed.relations {
            let is_parcelle = |m: &&edigeo::RelationMember| m.feature_type == "PARCELLE_id";
            for parcelle in relation.members.iter().filter(is_parcelle) {
                for other in relation.members.iter().filter(|m| !is_parcelle(m)) {
                    parcelles
                        .entry((other.feature_type.as_str(), other.object_id.as_str()))
                        .or_default()
                        .insert(parcelle.id.as_str());
                }
            }
        }

        Self {
            commune_idu: idu_of("COMMUNE_id"),
            section_idu: idu_of("SECTION_id"),
            parcelles,
        }
    }
}

/// Valeur d'une colonne pour un objet : (valeur ou NULL, valeur d'origine si elle
/// n'a pas pu être convertie)
fn column_value(
    column: &ColumnSpec,
    feature: &Feature,
    context: &SheetContext,
    prefix: &str,
) -> (Option<String>, Option<String>) {
    let with_prefix = |value: &str| {
        if column.prefix_dep {
            format!("{prefix}{value}")
        } else {
            value.to_string()
        }
    };

    let raw = match &column.source {
        Source::Attribute(name) => feature.properties.get(name).map(String::as_str),
        Source::CommuneIdu => context.commune_idu,
        Source::SectionIdu => context.section_idu,
        Source::IduPart(part) => feature
            .properties
            .get("IDU")
            .and_then(|idu| part.extract(idu.trim())),
        Source::ParcelleIdus => {
            let key = (feature.feature_type.as_str(), feature.object_id.as_str());
            let items: Vec<String> = context
                .parcelles
                .get(&key)
                .into_iter()
                .flatten()
                .map(|idu| with_prefix(idu))
                .collect();
            return (Some(array_literal(&items)), None);
        }
    };

    let Some(raw) = raw.map(str::trim).filter(|v| !v.is_empty()) else {
        return (None, None);
    };

    let converted = match column.data_type {
        DataType::Text | DataType::TextArray => Some(with_prefix(raw)),
        DataType::Smallint => parse_integer(raw, i64::from(i16::MIN), i64::from(i16::MAX)),
        DataType::Integer => parse_integer(raw, i64::from(i32::MIN), i64::from(i32::MAX)),
        DataType::Bigint => parse_integer(raw, i64::MIN, i64::MAX),
        DataType::Float => raw
            .parse::<f64>()
            .ok()
            .filter(|v| v.is_finite())
            .map(|v| (v + 0.0).to_string()),
        DataType::Date => Date::from_attribute(raw).map(|d| d.to_string()),
    };
    let bad = converted.is_none().then(|| raw.to_string());
    (converted, bad)
}

/// Entier au format EDIGEO : `1425`, `+1425.`, `01`, `-3.0`
fn parse_integer(raw: &str, min: i64, max: i64) -> Option<String> {
    /// Au-delà de 2^53, un flottant ne représente plus tous les entiers
    const EXACT: f64 = 9_007_199_254_740_992.0;
    let value = match raw.parse::<i64>() {
        Ok(v) => v,
        Err(_) => {
            // Écriture décimale d'un entier (`+1425.`, `12.0`)
            let float = raw.parse::<f64>().ok()?;
            if float.fract() != 0.0 || float.abs() >= EXACT {
                return None;
            }
            float as i64
        }
    };
    (min..=max).contains(&value).then(|| value.to_string())
}

/// Littéral de tableau PostgreSQL : `{"a","b"}`
fn array_literal(items: &[String]) -> String {
    let mut out = String::from("{");
    for (i, item) in items.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push('"');
        for c in item.chars() {
            if c == '"' || c == '\\' {
                out.push('\\');
            }
            out.push(c);
        }
        out.push('"');
    }
    out.push('}');
    out
}

/// Ajoute `text` échappé pour le format texte de `COPY`
fn push_copy_text(buf: &mut Vec<u8>, text: &str) {
    for &byte in text.as_bytes() {
        match byte {
            b'\\' => buf.extend_from_slice(b"\\\\"),
            b'\t' => buf.extend_from_slice(b"\\t"),
            b'\n' => buf.extend_from_slice(b"\\n"),
            b'\r' => buf.extend_from_slice(b"\\r"),
            0 => {} // interdit dans un texte PostgreSQL
            other => buf.push(other),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use std::path::Path;

    fn fixture(relative: &str) -> std::path::PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../edigeo/tests/fixtures")
            .join(relative)
    }

    fn encode(relative: &str, preset: &str) -> (Layout, ArchiveRows) {
        let path = fixture(relative);
        let parsed = edigeo::parse(&path).unwrap();
        let layout = Config::load(preset).unwrap().layout().unwrap();
        let encoder = Encoder::new(layout.clone(), 4326, 7);
        let archive = parsed.archive.clone().unwrap();
        let rows = encoder.encode(&parsed, &archive, "test").unwrap();
        (layout, rows)
    }

    fn lines(layout: &Layout, rows: &ArchiveRows, table: &str) -> Vec<Vec<String>> {
        let index = layout.tables.iter().position(|t| t.name == table).unwrap();
        String::from_utf8(rows.tables[index].data.clone())
            .unwrap()
            .lines()
            .map(|l| l.split('\t').map(str::to_string).collect())
            .collect()
    }

    #[test]
    fn integers_dates_and_escaping() {
        assert_eq!(parse_integer("+1425.", -10, 5000).as_deref(), Some("1425"));
        assert_eq!(parse_integer("01", 0, 100).as_deref(), Some("1"));
        assert_eq!(parse_integer("-3.0", -10, 10).as_deref(), Some("-3"));
        assert_eq!(parse_integer("1.5", -10, 10), None);
        assert_eq!(parse_integer("70000", -32768, 32767), None);
        assert_eq!(parse_integer("abc", -10, 10), None);
        // Au-delà de 2^53 l'écriture décimale n'est plus exacte : refusée
        assert_eq!(
            parse_integer("9007199254740993", i64::MIN, i64::MAX).as_deref(),
            Some("9007199254740993")
        );
        assert_eq!(
            parse_integer("9007199254740993.0", i64::MIN, i64::MAX),
            None
        );
        assert_eq!(
            parse_integer("9007199254740991.0", i64::MIN, i64::MAX).as_deref(),
            Some("9007199254740991")
        );

        assert_eq!(array_literal(&[]), "{}");
        assert_eq!(
            array_literal(&["a".into(), "b\"c".into()]),
            r#"{"a","b\"c"}"#
        );

        let mut buf = Vec::new();
        push_copy_text(&mut buf, "a\tb\\c\nd\0");
        assert_eq!(buf, b"a\\tb\\\\c\\nd");
    }

    #[test]
    fn parcelle_row() {
        let (layout, rows) = encode("2026-09/edigeo-39001000AB01.tar.bz2", "full");
        assert!(rows.rejected.is_empty());
        assert_eq!(rows.bad_values, 0);

        let parcelles = lines(&layout, &rows, "edi_parcelles");
        assert_eq!(parcelles.len(), 307);
        let row = parcelles.iter().find(|r| r[1] == "39001000AB0237").unwrap();
        // source, id, departement, commune, numero, commune_id, section_id, contenance, indp, geometry, row_hash
        // source, id, departement, commune, prefixe, section, numero, commune_id,
        // section_id, contenance, indp, geometry, row_hash
        assert_eq!(row[0], "test");
        assert_eq!(
            &row[2..11],
            [
                "39",
                "39001",
                "000",
                "AB",
                "237",
                "39001",
                "39001000AB",
                "1425",
                "1"
            ]
        );
        assert!(row[11].starts_with("0103000020e6100000")); // polygone, SRID 4326
        assert!(row[12].starts_with("\\\\x") && row[12].len() == 3 + 2 * HASH_LEN);
    }

    /// La parcelle 90008000AE0404 est décrite par un contour de surface nulle
    #[test]
    fn identified_object_without_geometry_is_kept() {
        let (layout, rows) = encode("sans-geometrie/edigeo-90008000AE01.tar.bz2", "full");
        assert_eq!(
            rows.without_geometry,
            ["géométrie invalide pour PARCELLE_id 008000AE0404 : contour fermé de surface nulle"]
        );
        assert!(rows.rejected.is_empty());

        let parcelles = lines(&layout, &rows, "edi_parcelles");
        // Un point (EWKB, SRID 4326) à la place du polygone
        let without: Vec<_> = parcelles
            .iter()
            .filter(|row| row[11].starts_with("0101000020e6100000"))
            .collect();
        assert_eq!(without.len(), 1);
        let row = without[0];
        assert_eq!(
            &row[1..11],
            [
                "90008000AE0404",
                "90",
                "90008",
                "000",
                "AE",
                "404",
                "90008",
                "90008000AE",
                "1",
                "1"
            ]
        );
        assert!(row[12].starts_with("\\\\x") && row[12].len() == 3 + 2 * HASH_LEN);
        // Les autres parcelles ont bien leur géométrie
        assert!(parcelles.len() > 100);
        assert!(parcelles
            .iter()
            .filter(|row| row[1] != "90008000AE0404")
            .all(|row| row[11].starts_with("0103000020e6100000")));

        // Sans aucune coordonnée dans l'archive, la ligne est conservée sans géométrie
        let layout = Config::load("full").unwrap().layout().unwrap();
        let mut parsed =
            edigeo::parse(&fixture("sans-geometrie/edigeo-90008000AE01.tar.bz2")).unwrap();
        for feature in parsed.features.get_mut("PARCELLE_id").unwrap() {
            feature.approximate_position = None;
        }
        let archive = parsed.archive.clone().unwrap();
        let rows = Encoder::new(layout.clone(), 4326, 7)
            .encode(&parsed, &archive, "test")
            .unwrap();
        let parcelles = lines(&layout, &rows, "edi_parcelles");
        let row = parcelles
            .iter()
            .find(|row| row[1] == "90008000AE0404")
            .unwrap();
        assert_eq!(row[11], "\\N");
    }

    #[test]
    fn prefixes_and_numeric_sections() {
        // Toulouse : la même section AB existe sous plusieurs préfixes (quartiers)
        let mut ids = std::collections::HashSet::new();
        for (prefixe, archive) in [
            ("829", "edigeo-31555829AB01"),
            ("831", "edigeo-31555831AB01"),
        ] {
            let (layout, rows) = encode(&format!("toulouse/{archive}.tar.bz2"), "full");
            let parcelles = lines(&layout, &rows, "edi_parcelles");
            assert!(parcelles.len() >= 4, "{}", parcelles.len());
            for row in &parcelles {
                assert!(row[1].starts_with(&format!("31555{prefixe}AB")) && row[1].len() == 14);
                assert_eq!(&row[3..6], ["31555", prefixe, "AB"]);
                assert_eq!(row[8], format!("31555{prefixe}AB"));
                assert!(
                    ids.insert(row[1].clone()),
                    "identifiant en double : {}",
                    row[1]
                );
            }
            let sections = lines(&layout, &rows, "edi_sections");
            assert_eq!(sections.len(), 1);
            // source, id, departement, commune, prefixe, section, code, commune_id
            assert_eq!(
                &sections[0][1..6],
                [&format!("31555{prefixe}AB"), "31", "31555", prefixe, "AB"]
            );
        }

        // Moselle : sections numériques
        let (layout, rows) = encode("moselle/edigeo-570010001901.tar.bz2", "full");
        let parcelles = lines(&layout, &rows, "edi_parcelles");
        assert_eq!(parcelles.len(), 18);
        for row in &parcelles {
            assert!(
                row[1].starts_with("5700100019") && row[1].len() == 14,
                "{}",
                row[1]
            );
            assert_eq!(&row[4..6], ["000", "19"]);
            // Le numéro affiché correspond aux quatre derniers caractères de l'identifiant
            assert_eq!(format!("{:0>4}", row[6]), row[1][10..]);
        }
        let sections = lines(&layout, &rows, "edi_sections");
        assert_eq!(
            &sections[0][1..7],
            ["5700100019", "57", "57001", "000", "19", "19"]
        );

        // Commune absorbée : le préfixe est l'ancien code de la commune
        let (layout, rows) = encode("fusion/2026-03/edigeo-39434548AB01.tar.bz2", "full");
        let parcelles = lines(&layout, &rows, "edi_parcelles");
        let row = parcelles.iter().find(|r| r[1] == "39434548AB0012").unwrap();
        assert_eq!(&row[3..7], ["39434", "548", "AB", "12"]);
    }

    #[test]
    fn building_is_linked_to_its_parcels() {
        let (layout, rows) = encode("2026-09/edigeo-39001000AB01.tar.bz2", "bati");
        let batiments = lines(&layout, &rows, "edi_batiments");
        assert_eq!(batiments.len(), 128);
        // dur, commune_id, parcelle_ids
        assert!(batiments.iter().all(|r| r[1].starts_with("39Objet_")));
        let linked = batiments
            .iter()
            .filter(|r| r[6].starts_with("{\"39001000AB"))
            .count();
        assert!(linked >= 120, "{linked} bâtiments rattachés à une parcelle");
        assert!(
            batiments.iter().any(|r| r[6].contains(",")),
            "bâtiment à cheval sur deux parcelles"
        );
    }

    #[test]
    fn hash_ignores_target_projection_but_not_content() {
        let path = fixture("2026-09/edigeo-39001000AB01.tar.bz2");
        let parsed = edigeo::parse(&path).unwrap();
        let archive = parsed.archive.clone().unwrap();
        let layout = Config::load("full").unwrap().layout().unwrap();
        let index = layout
            .tables
            .iter()
            .position(|t| t.name == "edi_parcelles")
            .unwrap();

        let hashes = |srid, precision, parsed: &ParseResult| -> Vec<String> {
            let rows = Encoder::new(layout.clone(), srid, precision)
                .encode(parsed, &archive, "x")
                .unwrap();
            String::from_utf8(rows.tables[index].data.clone())
                .unwrap()
                .lines()
                .map(|l| l.rsplit('\t').next().unwrap().to_string())
                .collect()
        };

        let reference = hashes(4326, 7, &parsed);
        assert_eq!(reference, hashes(2154, 2, &parsed));
        assert_eq!(reference, hashes(4326, 7, &edigeo::parse(&path).unwrap()));

        // Un attribut modifié change l'empreinte de la seule parcelle concernée
        let mut changed = edigeo::parse(&path).unwrap();
        changed.features.get_mut("PARCELLE_id").unwrap()[0]
            .properties
            .insert("SUPF".into(), "+1.".into());
        let after = hashes(4326, 7, &changed);
        assert_eq!(
            reference.iter().zip(&after).filter(|(a, b)| a != b).count(),
            1
        );
    }

    #[test]
    fn outre_mer_identifiers() {
        let (layout, rows) = encode("outre-mer/edigeo-97302000AB01.tar.bz2", "full");
        let parcelles = lines(&layout, &rows, "edi_parcelles");
        assert!(!parcelles.is_empty());
        for row in &parcelles {
            assert!(
                row[1].starts_with("97302000AB") && row[1].len() == 14,
                "{}",
                row[1]
            );
            assert_eq!(&row[2..6], ["973", "97302", "000", "AB"]);
            assert_eq!(row[7], "97302");
        }

        // Les objets sans IDU portent le département entier : deux départements
        // d'outre-mer ne peuvent pas produire le même identifiant
        for (archive, departement) in [
            ("outre-mer/edigeo-97101000AB01.tar.bz2", "971"),
            ("outre-mer/edigeo-97302000AB01.tar.bz2", "973"),
            ("outre-mer/edigeo-97411000AB01.tar.bz2", "974"),
        ] {
            let (layout, rows) = encode(archive, "full");
            let batiments = lines(&layout, &rows, "edi_batiments");
            assert!(!batiments.is_empty(), "{archive}");
            assert!(
                batiments
                    .iter()
                    .all(|r| r[1].starts_with(&format!("{departement}Objet_"))),
                "{archive}"
            );
        }
    }
}
