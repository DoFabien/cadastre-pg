//! # edigeo
//!
//! Lecture du format EDIGEO (AFNOR NF Z 52000) tel que le produit la DGFiP pour
//! le plan cadastral informatisé (PCI vecteur).
//!
//! - lit directement les archives `.tar.bz2` de cadastre.data.gouv.fr ;
//! - reconstruit des géométries valides et **déterministes** (voir [`geometry`]) ;
//! - restitue les attributs, les informations d'actualité (fichier QAL) et les
//!   relations entre objets ;
//! - n'invente jamais de géométrie : un objet dont le contour est inexploitable
//!   est restitué sans géométrie, avec la raison dans [`ParseResult::errors`].
//!
//! ```rust,no_run
//! let result = edigeo::parse(std::path::Path::new("edigeo-39001000AB01.tar.bz2"))?;
//! println!("EPSG:{}", result.projection.epsg);
//! for feature in &result.features["PARCELLE_id"] {
//!     println!("{} {:?}", feature.id, feature.properties.get("SUPF"));
//! }
//! # Ok::<(), edigeo::EdigeoError>(())
//! ```

pub mod archive;
pub mod error;
pub mod geometry;
pub mod parser;
pub mod types;

pub use archive::EdigeoArchive;
pub use error::EdigeoError;
pub use types::{ArchiveName, Feature, ParseResult, Projection, Quality, Relation, RelationMember};

use std::collections::HashMap;
use std::path::Path;

use geo::Coord;

use parser::vec::{GeometryLink, ParsedVec, RawFeature};

/// Parse une archive EDIGEO (`.tar.bz2`).
///
/// # Errors
///
/// Retourne une erreur si l'archive est illisible, incomplète (GEO ou VEC
/// absent) ou si sa projection est inconnue. Un THF absent n'est pas une erreur
/// (voir [`ParseResult::thf_missing`]). Une géométrie individuellement
/// inexploitable ne fait pas échouer le parsing : l'objet est restitué sans
/// géométrie et la raison est listée dans [`ParseResult::errors`].
pub fn parse(archive_path: &Path) -> Result<ParseResult, EdigeoError> {
    let archive = archive::extract(archive_path)?;
    let mut result = parse_archive(&archive)?;
    result.archive = ArchiveName::from_path(archive_path);
    Ok(result)
}

/// Parse le contenu d'une archive EDIGEO déjà extraite en mémoire
pub fn parse_archive(archive: &EdigeoArchive) -> Result<ParseResult, EdigeoError> {
    let thf = parser::thf::parse(archive.thf.as_deref().unwrap_or_default());
    let projection = parser::geo::parse(&archive.geo)?;
    let (qal, _, _) = thf.encoding.decode(&archive.qal);
    let quality = parser::qal::parse(&qal);

    let mut features: HashMap<String, Vec<Feature>> = HashMap::new();
    let mut errors = Vec::new();
    let mut associations = Vec::new();
    // Identifiant interne → (type, identifiant métier), tous fichiers confondus
    let mut objects: HashMap<String, (String, String)> = HashMap::new();

    for (_, data) in &archive.vec {
        let (decoded, _, _) = thf.encoding.decode(data);
        let mut parsed = parser::vec::parse(&decoded);

        for raw in &parsed.features {
            objects.insert(
                raw.id.clone(),
                (raw.feature_type.clone(), business_id(raw).to_string()),
            );
        }

        build_features(&mut parsed, &quality, &mut features, &mut errors);
        associations.extend(parsed.associations);
    }

    for list in features.values_mut() {
        list.sort_by(|a, b| a.id.cmp(&b.id).then_with(|| a.object_id.cmp(&b.object_id)));
    }

    let relations = associations
        .into_iter()
        .filter_map(|association| {
            let members = association
                .members
                .into_iter()
                .map(|object_id| {
                    let (feature_type, id) = objects.get(&object_id)?.clone();
                    Some(RelationMember {
                        object_id,
                        feature_type,
                        id,
                    })
                })
                .collect::<Option<Vec<_>>>()?;
            Some(Relation {
                kind: association.kind,
                members,
            })
        })
        .collect();

    Ok(ParseResult {
        features,
        relations,
        projection,
        year: thf.year,
        thf_missing: archive.thf.is_none(),
        archive: None,
        errors,
    })
}

/// Identifiant métier d'un objet : son `IDU` s'il en a un, sinon son identifiant interne
fn business_id(raw: &RawFeature) -> &str {
    raw.attributes
        .get("IDU")
        .map(String::as_str)
        .filter(|idu| !idu.is_empty())
        .unwrap_or(&raw.id)
}

/// Construit les objets d'un fichier VEC (qui y perd sa liste d'objets bruts :
/// leurs attributs sont repris tels quels, sans copie)
fn build_features(
    parsed: &mut ParsedVec,
    quality: &HashMap<String, Quality>,
    features: &mut HashMap<String, Vec<Feature>>,
    errors: &mut Vec<EdigeoError>,
) {
    let raws = std::mem::take(&mut parsed.features);
    let parsed = &*parsed;

    // Un objet peut être relié à ses primitives par plusieurs relations : on les fusionne
    let mut links: HashMap<&str, GeometryLink> = HashMap::new();
    for link in &parsed.geometry_links {
        let merged = links.entry(link.feature_id.as_str()).or_default();
        merged.faces.extend(link.faces.iter().cloned());
        merged.arcs.extend(link.arcs.iter().cloned());
        merged.nodes.extend(link.nodes.iter().cloned());
    }

    for raw in raws {
        let id = business_id(&raw).to_string();
        let geometry = match links.get(raw.id.as_str()) {
            Some(link) => build_geometry(parsed, link),
            None => Err("aucune primitive géométrique n'est associée à l'objet".to_string()),
        };

        // Un contour inexploitable ne fait pas disparaître l'objet : son
        // identifiant et ses attributs restent valables, et le tracé permet
        // au moins de le situer
        let mut approximate_position = None;
        let geometry = match geometry {
            Ok(geometry) => Some(geometry),
            Err(reason) => {
                approximate_position = links
                    .get(raw.id.as_str())
                    .and_then(|link| trace_center(parsed, link));
                errors.push(EdigeoError::InvalidGeometry {
                    entity_id: id.clone(),
                    feature_type: raw.feature_type.clone(),
                    reason,
                });
                None
            }
        };

        let mut properties = raw.attributes;
        if let Some(q) = raw.qap.as_ref().and_then(|qap| quality.get(qap)) {
            for (name, value) in [
                ("createDate", &q.create_date),
                ("updateDate", &q.update_date),
                ("type_update", &q.update_type),
                ("peren_maj", &q.update_perennity),
                ("tx_changement", &q.change_rate),
                ("date_fin_valid", &q.end_date),
            ] {
                if let Some(value) = value {
                    properties.insert(name.to_string(), value.clone());
                }
            }
        }

        features
            .entry(raw.feature_type.clone())
            .or_default()
            .push(Feature {
                id,
                object_id: raw.id,
                geometry,
                approximate_position,
                properties,
                feature_type: raw.feature_type,
            });
    }
}

/// Centre des primitives (arcs des faces, arcs, nœuds) reliées à un objet
fn trace_center(parsed: &ParsedVec, link: &GeometryLink) -> Option<geo::Point> {
    let mut seen = std::collections::HashSet::new();
    let lines: Vec<&[Coord]> = link
        .faces
        .iter()
        .filter_map(|face| parsed.face_arcs.get(face))
        .flatten()
        .chain(&link.arcs)
        .filter(|arc| seen.insert(arc.as_str()))
        .filter_map(|arc| parsed.arcs.get(arc))
        .map(Vec::as_slice)
        .collect();
    let points: Vec<&[Coord]> = link
        .nodes
        .iter()
        .filter_map(|node| parsed.nodes.get(node))
        .map(Vec::as_slice)
        .collect();
    geometry::trace_center(&lines, &points).map(geo::Point::from)
}

/// Construit la géométrie d'un objet : surface s'il référence des faces, sinon
/// ligne s'il référence des arcs, sinon point
fn build_geometry(parsed: &ParsedVec, link: &GeometryLink) -> Result<geo::Geometry, String> {
    if !link.faces.is_empty() {
        let mut arcs: Vec<(&str, &[Coord])> = Vec::new();
        for face in &link.faces {
            let face_arcs = parsed
                .face_arcs
                .get(face)
                .ok_or_else(|| format!("face {face} absente du fichier"))?;
            for arc in face_arcs {
                let coords = parsed
                    .arcs
                    .get(arc)
                    .ok_or_else(|| format!("arc {arc} absent du fichier ou illisible"))?;
                arcs.push((arc.as_str(), coords.as_slice()));
            }
        }
        return geometry::build_surface(&arcs).map_err(|e| e.to_string());
    }

    if !link.arcs.is_empty() {
        let mut arcs: Vec<&[Coord]> = Vec::new();
        for arc in &link.arcs {
            let coords = parsed
                .arcs
                .get(arc)
                .ok_or_else(|| format!("arc {arc} absent du fichier ou illisible"))?;
            arcs.push(coords.as_slice());
        }
        return geometry::build_lines(&arcs)
            .ok_or_else(|| "ligne de moins de deux points".to_string());
    }

    let mut nodes: Vec<&[Coord]> = Vec::new();
    for node in &link.nodes {
        let coords = parsed
            .nodes
            .get(node)
            .ok_or_else(|| format!("nœud {node} absent du fichier ou illisible"))?;
        nodes.push(coords.as_slice());
    }
    geometry::build_points(&nodes).ok_or_else(|| "nœud sans coordonnées".to_string())
}
