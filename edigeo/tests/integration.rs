//! Tests d'intégration sur de vraies archives du PCI vecteur (DGFiP, Licence Ouverte)

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use edigeo::{Feature, ParseResult};
use geo::{Area, Coord, Geometry, LineString, Polygon};

fn fixture(relative: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(relative)
}

fn parse(relative: &str) -> ParseResult {
    edigeo::parse(&fixture(relative)).unwrap_or_else(|e| panic!("{relative}: {e}"))
}

fn polygons(geometry: &Geometry) -> Vec<&Polygon> {
    match geometry {
        Geometry::Polygon(p) => vec![p],
        Geometry::MultiPolygon(mp) => mp.0.iter().collect(),
        _ => vec![],
    }
}

fn signed_area(ring: &LineString) -> f64 {
    // Translation à l'origine : en Lambert 93 les coordonnées valent des millions
    let o = ring.0[0];
    ring.0
        .windows(2)
        .map(|w| (w[0].x - o.x) * (w[1].y - o.y) - (w[1].x - o.x) * (w[0].y - o.y))
        .sum::<f64>()
        / 2.0
}

/// Vérifie qu'un anneau est fermé, simple, orienté et démarre au plus petit sommet
fn assert_canonical_ring(ring: &LineString, counter_clockwise: bool, context: &str) {
    let coords = &ring.0;
    assert!(coords.len() >= 4, "{context}: anneau trop court");
    assert_eq!(coords.first(), coords.last(), "{context}: anneau ouvert");

    let open = &coords[..coords.len() - 1];
    let distinct: HashSet<(u64, u64)> = open
        .iter()
        .map(|c| (c.x.to_bits(), c.y.to_bits()))
        .collect();
    assert_eq!(distinct.len(), open.len(), "{context}: sommet répété");

    let area = signed_area(ring);
    assert!(
        (area > 0.0) == counter_clockwise && area != 0.0,
        "{context}: mauvaise orientation (aire {area})"
    );

    let min = open
        .iter()
        .min_by(|a, b| a.x.total_cmp(&b.x).then(a.y.total_cmp(&b.y)))
        .unwrap();
    assert_eq!(
        &coords[0], min,
        "{context}: ne démarre pas au plus petit sommet"
    );
}

fn all_features(result: &ParseResult) -> impl Iterator<Item = &Feature> {
    result.features.values().flatten()
}

#[test]
fn metropole_sheet_content() {
    let result = parse("2026-09/edigeo-39001000AB01.tar.bz2");

    assert_eq!(result.projection.epsg, 2154);
    assert_eq!(result.year, Some(2025));
    let archive = result.archive.as_ref().unwrap();
    assert_eq!(archive.commune, "39001");
    assert_eq!(archive.departement(), "39");
    assert!(result.errors.is_empty(), "{:?}", result.errors);

    let count = |t: &str| result.features.get(t).map_or(0, Vec::len);
    assert_eq!(count("PARCELLE_id"), 307);
    assert_eq!(count("BATIMENT_id"), 128);
    assert_eq!(count("COMMUNE_id"), 1);
    assert_eq!(count("SECTION_id"), 1);
    assert_eq!(count("NUMVOIE_id"), 56);
    assert_eq!(count("TLINE_id"), 22);
    assert_eq!(result.feature_count(), 1330);

    let commune = &result.features["COMMUNE_id"][0];
    assert_eq!(commune.id, "001");
    assert_eq!(commune.properties["TEX2"], "ABERGEMENT-LA-RONCE");

    // Une parcelle connue : identifiant, attributs, actualité, géométrie
    let parcelle = result.features["PARCELLE_id"]
        .iter()
        .find(|f| f.id == "001000AB0237")
        .expect("parcelle 001000AB0237");
    assert!(parcelle.object_id.starts_with("Objet_"));
    assert_eq!(parcelle.properties["TEX"], "237");
    assert_eq!(parcelle.properties["SUPF"], "+1425.");
    assert_eq!(parcelle.properties["createDate"], "20080730");
    assert_eq!(parcelle.properties["updateDate"], "20170518");
    let Some(Geometry::Polygon(polygon)) = &parcelle.geometry else {
        panic!("polygone attendu")
    };
    assert_eq!(
        polygon.exterior().0[0],
        Coord {
            x: 878742.89,
            y: 6666481.24
        }
    );
    assert_eq!(polygon.exterior().0.len(), 7);
    // Contenance cadastrale : 1425 m²
    assert!((polygon.unsigned_area() - 1425.0).abs() < 15.0);
}

#[test]
fn every_polygon_is_canonical() {
    for relative in [
        "2024-01/edigeo-39001000AB01.tar.bz2",
        "2026-09/edigeo-39001000AC01.tar.bz2",
        "outre-mer/edigeo-97411000AB01.tar.bz2",
    ] {
        let result = parse(relative);
        let mut checked = 0;
        for feature in all_features(&result) {
            for polygon in polygons(feature.geometry.as_ref().unwrap()) {
                let context = format!("{relative} {} {}", feature.feature_type, feature.id);
                assert_canonical_ring(polygon.exterior(), true, &context);
                for hole in polygon.interiors() {
                    assert_canonical_ring(hole, false, &context);
                }
                checked += 1;
            }
        }
        assert!(checked > 100, "{relative}: {checked} polygones seulement");
    }
}

#[test]
fn parsing_is_deterministic() {
    let relative = "2026-09/edigeo-39001000AB01.tar.bz2";
    let first = parse(relative);
    for _ in 0..3 {
        let again = parse(relative);
        assert_eq!(first.feature_types(), again.feature_types());
        for feature_type in first.feature_types() {
            assert_eq!(
                first.features[feature_type], again.features[feature_type],
                "{feature_type} diffère entre deux lectures du même fichier"
            );
        }
        assert_eq!(first.relations, again.relations);
    }
}

#[test]
fn relations_link_objects_across_files() {
    let result = parse("2026-09/edigeo-39001000AB01.tar.bz2");

    let batiment_parcelle: Vec<_> = result
        .relations
        .iter()
        .filter(|r| r.kind == "BATIMENT_PARCELLE")
        .collect();
    assert_eq!(batiment_parcelle.len(), 175);

    let parcelles: HashSet<&str> = result.features["PARCELLE_id"]
        .iter()
        .map(|f| f.id.as_str())
        .collect();
    for relation in batiment_parcelle {
        assert_eq!(relation.members.len(), 2);
        assert_eq!(relation.members[0].feature_type, "BATIMENT_id");
        assert_eq!(relation.members[1].feature_type, "PARCELLE_id");
        assert!(parcelles.contains(relation.members[1].id.as_str()));
    }
}

#[test]
fn outre_mer_projections() {
    for (relative, epsg, departement) in [
        ("outre-mer/edigeo-97101000AB01.tar.bz2", 5490, "971"),
        ("outre-mer/edigeo-97302000AB01.tar.bz2", 2972, "973"),
        ("outre-mer/edigeo-97411000AB01.tar.bz2", 2975, "974"),
        ("outre-mer/edigeo-97611000AB01.tar.bz2", 4471, "976"),
    ] {
        let result = parse(relative);
        assert_eq!(result.projection.epsg, epsg, "{relative}");
        let archive = result.archive.as_ref().unwrap();
        assert_eq!(archive.departement(), departement);
        assert_eq!(archive.id_prefix(), "97");
        assert!(result.errors.is_empty(), "{relative}: {:?}", result.errors);
        assert!(!result.features["PARCELLE_id"].is_empty(), "{relative}");
    }
}

#[test]
fn conic_conformal_variant_has_same_objects() {
    let lambert = parse("2026-09/edigeo-39001000AB01.tar.bz2");
    let cc = parse("cc/edigeo-cc-39001000AB01.tar.bz2");

    assert_eq!(cc.projection.epsg, 3947);
    assert_eq!(cc.archive.as_ref().unwrap().commune, "39001");

    let ids = |r: &ParseResult| -> Vec<String> {
        r.features["PARCELLE_id"]
            .iter()
            .map(|f| f.id.clone())
            .collect()
    };
    assert_eq!(ids(&lambert), ids(&cc));
}

#[test]
fn prefixes_and_numeric_sections() {
    // (archive, commune, feuille, IDU de la section, début des IDU de parcelles)
    for (relative, commune, feuille, section, parcelles) in [
        // Toulouse : la section AB existe sous plusieurs préfixes (quartiers)
        (
            "toulouse/edigeo-31555829AB01.tar.bz2",
            "31555",
            "829AB01",
            "555829AB",
            "555829AB",
        ),
        (
            "toulouse/edigeo-31555831AB01.tar.bz2",
            "31555",
            "831AB01",
            "555831AB",
            "555831AB",
        ),
        // Moselle : sections numériques
        (
            "moselle/edigeo-570010001901.tar.bz2",
            "57001",
            "0001901",
            "00100019",
            "00100019",
        ),
        // Fusion de communes : 39548 devient le préfixe 548 de la commune 39434
        (
            "fusion/2025-12/edigeo-39548000AB01.tar.bz2",
            "39548",
            "000AB01",
            "548000AB",
            "548000AB",
        ),
        (
            "fusion/2026-03/edigeo-39434548AB01.tar.bz2",
            "39434",
            "548AB01",
            "434548AB",
            "434548AB",
        ),
    ] {
        let result = parse(relative);
        assert!(result.errors.is_empty(), "{relative}: {:?}", result.errors);
        let archive = result.archive.as_ref().unwrap();
        assert_eq!(
            (archive.commune.as_str(), archive.feuille.as_str()),
            (commune, feuille)
        );

        assert_eq!(result.features["SECTION_id"].len(), 1, "{relative}");
        assert_eq!(result.features["SECTION_id"][0].id, section, "{relative}");

        let ids: HashSet<&str> = result.features["PARCELLE_id"]
            .iter()
            .map(|f| f.id.as_str())
            .collect();
        assert_eq!(
            ids.len(),
            result.features["PARCELLE_id"].len(),
            "{relative}"
        );
        for id in ids {
            assert!(
                id.starts_with(parcelles) && id.len() == 12,
                "{relative}: {id}"
            );
            assert!(
                id[8..].bytes().all(|b| b.is_ascii_digit()),
                "{relative}: {id}"
            );
        }
    }
}

#[test]
fn merged_commune_keeps_its_parcels_under_a_new_prefix() {
    let before = parse("fusion/2025-12/edigeo-39548000AB01.tar.bz2");
    let after = parse("fusion/2026-03/edigeo-39434548AB01.tar.bz2");

    // Mêmes parcelles, mêmes géométries : seuls la commune et le préfixe changent
    let key = |f: &Feature| (f.id[6..].to_string(), f.geometry.clone());
    let old: Vec<_> = before.features["PARCELLE_id"].iter().map(key).collect();
    let new: Vec<_> = after.features["PARCELLE_id"].iter().map(key).collect();
    assert_eq!(old.len(), 186);
    assert_eq!(old, new);
    assert!(before.features["PARCELLE_id"]
        .iter()
        .all(|f| f.id.starts_with("548000")));
    assert!(after.features["PARCELLE_id"]
        .iter()
        .all(|f| f.id.starts_with("434548")));
}

/// Cas réel : la parcelle 90008000AE0404 (1 m²) est décrite par un aller-retour
/// entre deux points. Aucun polygone n'est inventé, mais la parcelle reste connue.
#[test]
fn object_with_unusable_outline_is_kept_without_geometry() {
    let result = parse("sans-geometrie/edigeo-90008000AE01.tar.bz2");

    assert_eq!(result.errors.len(), 1);
    assert_eq!(
        result.errors[0].to_string(),
        "géométrie invalide pour PARCELLE_id 008000AE0404 : contour fermé de surface nulle"
    );

    let parcelles = &result.features["PARCELLE_id"];
    let without: Vec<&Feature> = parcelles.iter().filter(|f| f.geometry.is_none()).collect();
    assert_eq!(without.len(), 1);
    assert_eq!(without[0].id, "008000AE0404");
    assert_eq!(without[0].properties["TEX"], "404");
    assert_eq!(without[0].properties["SUPF"].parse::<f64>().unwrap(), 1.0);
    // Le tracé (un aller-retour de 87 cm) situe tout de même la parcelle
    assert_eq!(
        without[0].approximate_position,
        Some(geo::Point::new(988591.8, 6732011.115))
    );
    assert!(parcelles
        .iter()
        .all(|f| f.geometry.is_none() || f.approximate_position.is_none()));
    assert!(parcelles.len() > 100);

    // Tous les autres objets de la feuille ont une géométrie
    let total = result.feature_count();
    let with_geometry = result
        .features
        .values()
        .flatten()
        .filter(|f| f.geometry.is_some())
        .count();
    assert_eq!(with_geometry, total - 1);
}

#[test]
fn archive_without_thf_reads_like_with_it() {
    // Seuls l'encodage et l'année viennent du THF : sans lui, l'encodage par
    // défaut est celui que déclarent les archives de la DGFiP (CSET IRV)
    let path = fixture("2026-09/edigeo-39001000AB01.tar.bz2");
    let mut archive = edigeo::archive::extract(&path).unwrap();
    let with = edigeo::parse_archive(&archive).unwrap();
    assert!(archive.thf.take().is_some());
    let without = edigeo::parse_archive(&archive).unwrap();

    assert!(!with.thf_missing);
    assert!(without.thf_missing);
    assert_eq!(with.year, Some(2025));
    assert_eq!(without.year, None);
    assert_eq!(with.feature_types(), without.feature_types());
    for feature_type in with.feature_types() {
        assert_eq!(with.features[feature_type], without.features[feature_type]);
    }
    assert_eq!(with.relations, without.relations);
}

#[test]
fn real_archive_without_thf_is_read() {
    // Livrée sans THF par la DGFiP (millésime 2026-09) : sa commune restait figée
    let result = parse("sans-thf/edigeo-51460000ZP01.tar.bz2");
    assert!(result.thf_missing);
    assert_eq!(result.year, None);
    let parcelles = &result.features["PARCELLE_id"];
    assert_eq!(parcelles.len(), 18);
    assert!(parcelles.iter().all(|p| p.id.starts_with("460000ZP")));
    assert!(parcelles.iter().all(|p| p.geometry.is_some()));
    assert_eq!(result.features["SECTION_id"].len(), 1);
    assert_eq!(result.features["BATIMENT_id"].len(), 10);
}

#[test]
fn unreadable_archive_is_an_error() {
    assert!(edigeo::parse(Path::new("absent.tar.bz2")).is_err());
    assert!(edigeo::parse(&fixture("../integration.rs")).is_err());
}
