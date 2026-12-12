//! Export GeoJSON (sans base de données)
//!
//! Un fichier par type d'objet et par archive : `<sortie>/<archive>/<type>.geojson`.
//! Par défaut les coordonnées restent dans la projection de l'archive (membre
//! `crs`) ; en EPSG:4326 (`--srid 4326`) les fichiers suivent la RFC 7946.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use edigeo::Feature;
use geo::{Coord, Geometry, LineString, Polygon};
use serde_json::{json, Value};

use crate::record::{is_identified, position_geometry, split_geometry_errors};
use crate::reproject::{default_precision, round_geometry, source_epsg, Reprojector};

/// Paramètres d'un export
#[derive(Debug, Clone)]
pub struct ExportOptions {
    /// Système de coordonnées de sortie (`None` : celui de l'archive)
    pub srid: Option<u32>,
    /// Décimales des coordonnées (défaut : selon le SRID)
    pub precision: Option<u8>,
}

/// Bilan de l'export d'une archive
#[derive(Debug, Default)]
pub struct ExportSummary {
    /// Fichiers écrits
    pub files: Vec<PathBuf>,
    /// Objets écrits
    pub features: usize,
    /// Objets identifiés (parcelles, sections…) dont le contour est inexploitable
    /// dans l'archive : écrits avec un point de position, à défaut `null`
    pub without_geometry: Vec<String>,
    /// Objets anonymes écartés parce que leur contour est inexploitable
    pub rejected: Vec<String>,
}

/// Exporte une archive dans `output/<nom de l'archive>/`
pub fn export_archive(
    archive: &Path,
    output: &Path,
    options: &ExportOptions,
) -> Result<ExportSummary> {
    let parsed = edigeo::parse(archive)?;
    let epsg = source_epsg(
        parsed.projection.epsg,
        parsed.archive.as_ref().map(|a| a.commune.as_str()),
    );
    let srid = options.srid.unwrap_or(epsg);
    let precision = options.precision.unwrap_or_else(|| default_precision(srid));
    let reprojector = Reprojector::new(epsg, srid)?;

    let name = archive
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let stem = name
        .strip_suffix(".tar.bz2")
        .or_else(|| name.strip_suffix(".TAR.BZ2"))
        .unwrap_or(&name);
    let directory = output.join(stem);
    std::fs::create_dir_all(&directory)
        .with_context(|| format!("création de {}", directory.display()))?;

    let (without_geometry, rejected) = split_geometry_errors(&parsed, |_| true);
    let mut summary = ExportSummary {
        without_geometry,
        rejected,
        ..Default::default()
    };
    let by_type: BTreeMap<&String, &Vec<Feature>> = parsed.features.iter().collect();
    for (feature_type, features) in by_type {
        let path = directory.join(format!("{}.geojson", feature_type.to_lowercase()));
        let file =
            File::create(&path).with_context(|| format!("création de {}", path.display()))?;
        let mut writer = BufWriter::new(file);
        summary.features += write_collection(
            &mut writer,
            features,
            &reprojector,
            precision,
            &mut summary.rejected,
        )
        .with_context(|| format!("écriture de {}", path.display()))?;
        writer.flush()?;
        summary.files.push(path);
    }
    Ok(summary)
}

/// Écrit une `FeatureCollection` ; renvoie le nombre d'objets écrits.
///
/// Un objet identifié dont le contour est inexploitable est écrit avec un point
/// de position (ou une géométrie `null`, permise par la RFC 7946, si l'archive ne
/// donne aucune coordonnée) ; un objet anonyme dans ce cas est omis.
pub fn write_collection(
    writer: &mut impl Write,
    features: &[Feature],
    reprojector: &Reprojector,
    precision: u8,
    rejected: &mut Vec<String>,
) -> Result<usize> {
    writer.write_all(b"{\"type\":\"FeatureCollection\",")?;
    // La RFC 7946 impose WGS 84 et interdit le membre `crs` ; pour les autres
    // systèmes on le conserve, compris par GDAL et QGIS
    if reprojector.target() != 4326 {
        let crs = json!({
            "type": "name",
            "properties": { "name": format!("urn:ogc:def:crs:EPSG::{}", reprojector.target()) }
        });
        write!(writer, "\"crs\":{crs},")?;
    }
    writer.write_all(b"\"features\":[\n")?;
    let mut written = 0;
    for feature in features {
        // Sans contour exploitable : un point de position, à défaut `null`.
        // Un objet hors du domaine de la projection est écarté sans interrompre
        // l'écriture : le fichier reste un GeoJSON complet.
        let source = match &feature.geometry {
            Some(geometry) => Some(std::borrow::Cow::Borrowed(geometry)),
            None if is_identified(feature) => {
                position_geometry(feature).map(std::borrow::Cow::Owned)
            }
            None => continue,
        };
        let geometry = match source.map(|g| reprojector.transform_geometry(&g)) {
            Some(Ok(geometry)) => geometry_to_json(&round_geometry(&geometry, precision))?,
            Some(Err(error)) => {
                rejected.push(format!("{} {} : {error}", feature.feature_type, feature.id));
                continue;
            }
            None => Value::Null,
        };
        if written > 0 {
            writer.write_all(b",\n")?;
        }
        written += 1;
        // Propriétés triées : sortie identique d'une exécution à l'autre
        let properties: BTreeMap<&str, &str> = feature
            .properties
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let value = json!({
            "type": "Feature",
            "id": feature.id,
            "properties": properties,
            "geometry": geometry,
        });
        serde_json::to_writer(&mut *writer, &value)?;
    }
    writer.write_all(b"\n]}\n")?;
    Ok(written)
}

fn position(c: &Coord) -> Value {
    json!([c.x, c.y])
}

fn positions(line: &LineString) -> Value {
    Value::Array(line.0.iter().map(position).collect())
}

fn rings(polygon: &Polygon) -> Value {
    let mut rings = vec![positions(polygon.exterior())];
    rings.extend(polygon.interiors().iter().map(positions));
    Value::Array(rings)
}

/// Géométrie GeoJSON
pub fn geometry_to_json(geometry: &Geometry) -> Result<Value> {
    Ok(match geometry {
        Geometry::Point(p) => json!({ "type": "Point", "coordinates": position(&p.0) }),
        Geometry::MultiPoint(mp) => json!({
            "type": "MultiPoint",
            "coordinates": mp.0.iter().map(|p| position(&p.0)).collect::<Vec<_>>()
        }),
        Geometry::LineString(l) => json!({ "type": "LineString", "coordinates": positions(l) }),
        Geometry::MultiLineString(ml) => json!({
            "type": "MultiLineString",
            "coordinates": ml.0.iter().map(positions).collect::<Vec<_>>()
        }),
        Geometry::Polygon(p) => json!({ "type": "Polygon", "coordinates": rings(p) }),
        Geometry::MultiPolygon(mp) => json!({
            "type": "MultiPolygon",
            "coordinates": mp.0.iter().map(rings).collect::<Vec<_>>()
        }),
        other => anyhow::bail!("type de géométrie non pris en charge : {other:?}"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(relative: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../edigeo/tests/fixtures")
            .join(relative)
    }

    fn collection(relative: &str, feature_type: &str, srid: u32) -> Value {
        let parsed = edigeo::parse(&fixture(relative)).unwrap();
        let reprojector = Reprojector::new(parsed.projection.epsg, srid).unwrap();
        let mut out = Vec::new();
        write_collection(
            &mut out,
            &parsed.features[feature_type],
            &reprojector,
            default_precision(srid),
            &mut Vec::new(),
        )
        .unwrap();
        serde_json::from_slice(&out).unwrap()
    }

    #[test]
    fn wgs84_output_follows_rfc_7946() {
        let json = collection("2026-09/edigeo-39001000AB01.tar.bz2", "PARCELLE_id", 4326);
        assert!(json.get("crs").is_none());
        let features = json["features"].as_array().unwrap();
        assert_eq!(features.len(), 307);

        let parcelle = features.iter().find(|f| f["id"] == "001000AB0237").unwrap();
        assert_eq!(parcelle["properties"]["SUPF"], "+1425.");
        assert_eq!(parcelle["geometry"]["type"], "Polygon");
        let ring = parcelle["geometry"]["coordinates"][0].as_array().unwrap();
        assert_eq!(ring.first(), ring.last());
        // Valeur attendue : PostGIS, ST_Transform de (878742.89, 6666481.24)
        let first = ring[0].as_array().unwrap();
        assert!(
            (first[0].as_f64().unwrap() - 5.3558997).abs() < 2e-7,
            "{first:?}"
        );
        assert!(
            (first[1].as_f64().unwrap() - 47.0745807).abs() < 2e-7,
            "{first:?}"
        );
        // Anneau extérieur dans le sens trigonométrique
        let area: f64 = ring
            .windows(2)
            .map(|w| {
                w[0][0].as_f64().unwrap() * w[1][1].as_f64().unwrap()
                    - w[1][0].as_f64().unwrap() * w[0][1].as_f64().unwrap()
            })
            .sum();
        assert!(area > 0.0);
    }

    #[test]
    fn native_projection_keeps_crs_and_centimetres() {
        let json = collection("2026-09/edigeo-39001000AB01.tar.bz2", "PARCELLE_id", 2154);
        assert_eq!(
            json["crs"]["properties"]["name"],
            "urn:ogc:def:crs:EPSG::2154"
        );
        let parcelle = json["features"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["id"] == "001000AB0237")
            .unwrap();
        assert_eq!(
            parcelle["geometry"]["coordinates"][0][0],
            json!([878742.89, 6666481.24])
        );
    }

    #[test]
    fn outre_mer_lands_in_the_right_place() {
        // La Réunion : longitude ≈ 55,5° E, latitude ≈ 21° S
        let json = collection("outre-mer/edigeo-97411000AB01.tar.bz2", "COMMUNE_id", 4326);
        let text = json["features"][0]["geometry"]["coordinates"].to_string();
        let numbers: Vec<f64> = text
            .split(|c: char| !(c.is_ascii_digit() || c == '.' || c == '-'))
            .filter_map(|n| n.parse().ok())
            .collect();
        assert!(numbers.len() > 8);
        for pair in numbers.chunks(2) {
            assert!(
                (55.0..56.0).contains(&pair[0]) && (-21.5..-20.5).contains(&pair[1]),
                "{pair:?}"
            );
        }
    }

    #[test]
    fn identified_object_without_outline_is_a_point() {
        let json = collection(
            "sans-geometrie/edigeo-90008000AE01.tar.bz2",
            "PARCELLE_id",
            4326,
        );
        let features = json["features"].as_array().unwrap();
        let without: Vec<&Value> = features
            .iter()
            .filter(|f| f["geometry"]["type"] != "Polygon")
            .collect();
        assert_eq!(without.len(), 1);
        assert_eq!(without[0]["geometry"]["type"], "Point");
        let position = without[0]["geometry"]["coordinates"].as_array().unwrap();
        assert!((position[0].as_f64().unwrap() - 6.8417).abs() < 0.01);
        assert!((position[1].as_f64().unwrap() - 47.6225).abs() < 0.01);
        assert_eq!(without[0]["id"], "008000AE0404");
        assert_eq!(without[0]["properties"]["TEX"], "404");
        assert!(features.len() > 100);

        let output = std::env::temp_dir().join(format!("cadastre-pg-null-{}", std::process::id()));
        let summary = export_archive(
            &fixture("sans-geometrie/edigeo-90008000AE01.tar.bz2"),
            &output,
            &ExportOptions {
                srid: None,
                precision: None,
            },
        )
        .unwrap();
        std::fs::remove_dir_all(&output).unwrap();
        assert_eq!(summary.without_geometry.len(), 1);
        assert!(summary.rejected.is_empty());
    }

    #[test]
    fn feature_outside_the_projection_domain_does_not_truncate_the_file() {
        let mut parsed = edigeo::parse(&fixture("2026-09/edigeo-39001000AB01.tar.bz2")).unwrap();
        let features = parsed.features.get_mut("PARCELLE_id").unwrap();
        let total = features.len();
        // Coordonnée que la projection ne sait pas transformer
        features[1].geometry = Some(Geometry::Point(geo::Point::new(f64::NAN, 0.0)));

        let reprojector = Reprojector::new(2154, 4326).unwrap();
        let (mut out, mut rejected) = (Vec::new(), Vec::new());
        let written = write_collection(&mut out, features, &reprojector, 7, &mut rejected).unwrap();
        assert_eq!(written, total - 1);
        assert_eq!(rejected.len(), 1);
        assert!(rejected[0].contains("hors du domaine"), "{}", rejected[0]);
        // Le fichier reste un GeoJSON complet
        let json: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(json["features"].as_array().unwrap().len(), total - 1);
    }

    #[test]
    fn export_writes_one_file_per_type() {
        let output = std::env::temp_dir().join(format!("cadastre-pg-test-{}", std::process::id()));
        let summary = export_archive(
            &fixture("2026-09/edigeo-39001000AB01.tar.bz2"),
            &output,
            &ExportOptions {
                srid: Some(4326),
                precision: None,
            },
        )
        .unwrap();
        assert_eq!(summary.features, 1330);
        assert!(summary.rejected.is_empty());
        assert!(output
            .join("edigeo-39001000AB01/parcelle_id.geojson")
            .is_file());
        assert_eq!(summary.files.len(), 17);
        std::fs::remove_dir_all(&output).unwrap();
    }
}
