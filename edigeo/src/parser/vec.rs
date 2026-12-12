//! Parser pour les fichiers VEC (données vectorielles)
//!
//! Un fichier VEC est une suite de blocs `RTYSA03:<type>` :
//!
//! - `PNO` : nœud (point), `PAR` : arc (polyligne), `PFE` : face ;
//! - `FEA` : objet métier (parcelle, bâtiment…) avec ses attributs ;
//! - `LNK` : relation. Les relations `REL` rattachent les primitives entre elles
//!   (arc ↔ face) et aux objets (objet → faces / arcs / nœuds) ; les relations
//!   `ASS` associent des objets entre eux (bâtiment ↔ parcelle…).
//!
//! Tout est conservé dans l'ordre du fichier : le résultat ne dépend jamais de
//! l'ordre d'itération d'une table de hachage.

use std::collections::HashMap;

use geo::Coord;

/// Référence vers une autre entité (`SID;GID;RTY;RID`)
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Reference {
    pub sid: String,
    pub gid: String,
    pub rty: String,
    pub rid: String,
}

/// Objet métier brut (bloc `FEA`)
#[derive(Debug, Clone)]
pub struct RawFeature {
    /// Identifiant interne EDIGEO (`Objet_123`)
    pub id: String,
    /// Type d'objet (`PARCELLE_id`, `BATIMENT_id`…)
    pub feature_type: String,
    /// Attributs, clé sans le suffixe `_id` (`IDU`, `TEX`, `SUPF`…)
    pub attributes: HashMap<String, String>,
    /// Identifiant du bloc qualité associé (fichier QAL)
    pub qap: Option<String>,
}

/// Relation de composition objet → primitives géométriques
#[derive(Debug, Clone, Default)]
pub struct GeometryLink {
    pub feature_id: String,
    pub faces: Vec<String>,
    pub arcs: Vec<String>,
    pub nodes: Vec<String>,
}

/// Relation sémantique entre objets (bloc `LNK` de type `ASS`)
#[derive(Debug, Clone)]
pub struct Association {
    /// Nom de la relation (`BATIMENT_PARCELLE`, `NUMVOIE_PARCELLE`…)
    pub kind: String,
    /// Identifiants internes des objets liés, dans l'ordre du fichier
    pub members: Vec<String>,
}

/// Résultat du parsing d'un fichier VEC
#[derive(Debug, Default)]
pub struct ParsedVec {
    /// Nœuds : identifiant → coordonnées
    pub nodes: HashMap<String, Vec<Coord>>,
    /// Arcs : identifiant → coordonnées
    pub arcs: HashMap<String, Vec<Coord>>,
    /// Faces : identifiant → arcs qui la bordent (une entrée par relation
    /// gauche/droite : un arc cité deux fois est intérieur à la face)
    pub face_arcs: HashMap<String, Vec<String>>,
    /// Objets, dans l'ordre du fichier
    pub features: Vec<RawFeature>,
    /// Liens objet → géométrie, dans l'ordre du fichier
    pub geometry_links: Vec<GeometryLink>,
    /// Associations entre objets, dans l'ordre du fichier
    pub associations: Vec<Association>,
}

/// Parse un fichier VEC décodé
pub fn parse(content: &str) -> ParsedVec {
    let mut result = ParsedVec::default();

    for block in content.split("RTYSA03:").skip(1) {
        let mut lines = block.lines();
        let Some(block_type) = lines.next().map(str::trim) else {
            continue;
        };

        match block_type {
            "PNO" => {
                if let Some((id, coords)) = parse_primitive(lines) {
                    result.nodes.insert(id, coords);
                }
            }
            "PAR" => {
                if let Some((id, coords)) = parse_primitive(lines) {
                    result.arcs.insert(id, coords);
                }
            }
            "PFE" => {
                if let Some(id) = parse_id(lines) {
                    result.face_arcs.entry(id).or_default();
                }
            }
            "FEA" => {
                if let Some(feature) = parse_feature(lines) {
                    result.features.push(feature);
                }
            }
            "LNK" => parse_link(lines, &mut result),
            _ => {}
        }
    }

    result
}

/// Sépare une ligne `CLEXX NN:valeur` en (clé sur 3 caractères, valeur)
#[inline]
fn split_line(line: &str) -> Option<(&str, &str)> {
    let colon = line.find(':')?;
    let key = line.get(..3)?;
    Some((key, line[colon + 1..].trim()))
}

/// Parse une référence `SID;GID;RTY;RID`
fn parse_reference(value: &str) -> Reference {
    let mut parts = value.splitn(4, ';');
    let mut next = || parts.next().unwrap_or("").trim().to_string();
    Reference {
        sid: next(),
        gid: next(),
        rty: next(),
        rid: next(),
    }
}

/// Parse des coordonnées `+X;+Y;` (le `;` final est optionnel)
#[inline]
fn parse_coord(value: &str) -> Option<Coord> {
    let mut parts = value.split(';');
    let x: f64 = parts.next()?.trim().parse().ok()?;
    let y: f64 = parts.next()?.trim().parse().ok()?;
    (x.is_finite() && y.is_finite()).then_some(Coord { x, y })
}

fn parse_id<'a>(lines: impl Iterator<Item = &'a str>) -> Option<String> {
    for line in lines {
        if let Some(("RID", value)) = split_line(line) {
            let id = value.trim();
            return (!id.is_empty()).then(|| id.to_string());
        }
    }
    None
}

/// Parse un bloc PNO ou PAR : identifiant + coordonnées.
///
/// Une coordonnée illisible invalide toute la primitive : en sauter le point
/// relierait le précédent au suivant, donc inventerait un tracé. Les objets qui
/// s'appuient dessus sont alors signalés sans géométrie.
fn parse_primitive<'a>(lines: impl Iterator<Item = &'a str>) -> Option<(String, Vec<Coord>)> {
    let mut id = None;
    let mut coords = Vec::new();
    let mut readable = true;

    for line in lines {
        match split_line(line) {
            Some(("RID", value)) => id = Some(value.trim().to_string()),
            Some(("COR", value)) => match parse_coord(value) {
                Some(coord) => coords.push(coord),
                None => readable = false,
            },
            _ => {}
        }
    }

    let id = id.filter(|id| !id.is_empty())?;
    readable.then_some((id, coords))
}

/// Parse un bloc FEA
fn parse_feature<'a>(lines: impl Iterator<Item = &'a str>) -> Option<RawFeature> {
    let mut id = None;
    let mut feature_type = None;
    let mut attributes = HashMap::new();
    let mut qap = None;
    let mut pending_attribute: Option<String> = None;

    for line in lines {
        let Some((key, value)) = split_line(line) else {
            continue;
        };

        match key {
            "RID" => id = Some(value.trim().to_string()),
            "SCP" => feature_type = Some(parse_reference(value).rid),
            "ATP" => {
                // Un attribut annoncé sans valeur est conservé vide
                if let Some(previous) = pending_attribute.take() {
                    attributes.entry(previous).or_insert_with(String::new);
                }
                let rid = parse_reference(value).rid;
                let name = rid.strip_suffix("_id").unwrap_or(&rid).to_string();
                pending_attribute = Some(name);
            }
            "ATV" => {
                if let Some(name) = pending_attribute.take() {
                    attributes.insert(name, value.to_string());
                }
            }
            "QAP" => qap = Some(parse_reference(value).rid),
            // `TEXT` précise l'encodage de la valeur qui suit : déjà géré au décodage
            _ => {}
        }
    }
    if let Some(previous) = pending_attribute.take() {
        attributes.entry(previous).or_insert_with(String::new);
    }

    Some(RawFeature {
        id: id.filter(|id| !id.is_empty())?,
        feature_type: feature_type.filter(|t| !t.is_empty())?,
        attributes,
        qap,
    })
}

/// Parse un bloc LNK et le range selon sa nature
fn parse_link<'a>(lines: impl Iterator<Item = &'a str>, result: &mut ParsedVec) {
    let mut scp: Option<Reference> = None;
    let mut members: Vec<Reference> = Vec::new();

    for line in lines {
        match split_line(line) {
            Some(("SCP", value)) => scp = Some(parse_reference(value)),
            Some(("FTP", value)) => members.push(parse_reference(value)),
            _ => {}
        }
    }

    let Some(scp) = scp else { return };

    match scp.rty.as_str() {
        "ASS" => {
            if members.len() >= 2 && members.iter().all(|m| m.rty == "FEA") {
                result.associations.push(Association {
                    kind: scp.rid,
                    members: members.into_iter().map(|m| m.rid).collect(),
                });
            }
        }
        "REL" => {
            if scp.rid.starts_with("ID_S_RCO_FAC") {
                // Arc ↔ face (face à gauche ou à droite de l'arc)
                let arc = members.iter().find(|m| m.rty == "PAR");
                let face = members.iter().find(|m| m.rty == "PFE");
                if let (Some(arc), Some(face)) = (arc, face) {
                    result
                        .face_arcs
                        .entry(face.rid.clone())
                        .or_default()
                        .push(arc.rid.clone());
                }
            } else if let Some(feature) = members.iter().find(|m| m.rty == "FEA") {
                // Objet → primitives géométriques
                let mut link = GeometryLink {
                    feature_id: feature.rid.clone(),
                    ..Default::default()
                };
                for member in &members {
                    match member.rty.as_str() {
                        "PFE" => link.faces.push(member.rid.clone()),
                        "PAR" => link.arcs.push(member.rid.clone()),
                        "PNO" => link.nodes.push(member.rid.clone()),
                        _ => {}
                    }
                }
                if !(link.faces.is_empty() && link.arcs.is_empty() && link.nodes.is_empty()) {
                    result.geometry_links.push(link);
                }
            }
            // Les relations arc ↔ nœud (ID_S_RCO_NOD_*) ne sont pas nécessaires :
            // les arcs portent déjà toutes leurs coordonnées.
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_reference_splits_four_parts() {
        let reference = parse_reference("EDAB01;SeSD;PGE;Noeud_123");
        assert_eq!(reference.sid, "EDAB01");
        assert_eq!(reference.gid, "SeSD");
        assert_eq!(reference.rty, "PGE");
        assert_eq!(reference.rid, "Noeud_123");
    }

    #[test]
    fn primitive_with_an_unreadable_coordinate_is_discarded() {
        let block = "RIDSA05:Arc_1\r\nCORCC24:+0.00;+0.00;\r\nCORCC24:+1.00;abc;\r\nCORCC24:+2.00;+0.00;\r\n";
        assert!(parse_primitive(block.lines()).is_none());
        let block = "RIDSA05:Arc_1\r\nCORCC24:+0.00;+0.00;\r\nCORCC24:+2.00;+0.00;\r\n";
        assert_eq!(parse_primitive(block.lines()).unwrap().1.len(), 2);
    }

    #[test]
    fn parse_coord_accepts_sign_and_trailing_separator() {
        let c = parse_coord("+881824.53;+6663821.17;").unwrap();
        assert_eq!((c.x, c.y), (881824.53, 6663821.17));
        let c = parse_coord("881824.53;-6663821.17").unwrap();
        assert_eq!((c.x, c.y), (881824.53, -6663821.17));
        assert!(parse_coord("abc;1").is_none());
        assert!(parse_coord("12").is_none());
    }

    const SAMPLE: &str = "BOMT 12:X.VEC\r\n\r\n\
RTYSA03:PAR\r\nRIDSA05:Arc_1\r\n\r\nSCPCP28:L;SeSD;PGE;ID_S_PRI_ARC\r\nCORCC24:+0.00;+0.00;\r\nCORCC24:+1.00;+0.00;\r\n\r\n\
RTYSA03:PFE\r\nRIDSA06:Face_1\r\n\r\nSCPCP28:L;SeSD;PGE;ID_S_PRI_FAC\r\n\r\n\
RTYSA03:LNK\r\nRIDSA03:L_1\r\n\r\nSCPCP33:L;SeSD;REL;ID_S_RCO_FAC_GCHE\r\nFTCSN01:2\r\nFTPCP20:L;SeTOP_1;PAR;Arc_1\r\nFTPCP21:L;SeTOP_1;PFE;Face_1\r\n\r\n\
RTYSA03:FEA\r\nRIDSA07:Objet_1\r\n\r\nSCPCP27:L;SeSD;OBJ;PARCELLE_id\r\nATCSN01:3\r\n\
ATPCP22:L;SeSD;ATT;TEX_id\r\nTEXT 06:8859-1\r\nATVST04:12:3\r\n\
ATPCP22:L;SeSD;ATT;VIDE_id\r\n\
ATPCP22:L;SeSD;ATT;IDU_id\r\nATVST12:001000AB0021\r\nQACSN01:1\r\nQAPCP33:L;SeQL;QUP;Actualite_Objet_1\r\n\r\n\
RTYSA03:LNK\r\nRIDSA03:L_2\r\n\r\nSCPCP36:L;SeSD;REL;ID_S_RCO_PARCELLE_id\r\nFTCSN01:2\r\nFTPCP20:L;SeTOP_1;FEA;Objet_1\r\nFTPCP21:L;SeTOP_1;PFE;Face_1\r\n\r\n\
RTYSA03:LNK\r\nRIDSA03:L_3\r\n\r\nSCPCP33:L;SeSD;ASS;BATIMENT_PARCELLE\r\nFTCSN01:2\r\nFTPCP20:L;SeSPA_1;FEA;Objet_9\r\nFTPCP21:L;SeTOP_1;FEA;Objet_1\r\n";

    #[test]
    fn parse_sample_block_structure() {
        let parsed = parse(SAMPLE);

        assert_eq!(parsed.arcs["Arc_1"].len(), 2);
        assert_eq!(parsed.face_arcs["Face_1"], vec!["Arc_1".to_string()]);

        assert_eq!(parsed.features.len(), 1);
        let feature = &parsed.features[0];
        assert_eq!(feature.id, "Objet_1");
        assert_eq!(feature.feature_type, "PARCELLE_id");
        // La valeur conserve les ':' qu'elle contient
        assert_eq!(feature.attributes["TEX"], "12:3");
        assert_eq!(feature.attributes["VIDE"], "");
        assert_eq!(feature.attributes["IDU"], "001000AB0021");
        assert_eq!(feature.qap.as_deref(), Some("Actualite_Objet_1"));

        assert_eq!(parsed.geometry_links.len(), 1);
        assert_eq!(parsed.geometry_links[0].feature_id, "Objet_1");
        assert_eq!(parsed.geometry_links[0].faces, vec!["Face_1".to_string()]);

        assert_eq!(parsed.associations.len(), 1);
        assert_eq!(parsed.associations[0].kind, "BATIMENT_PARCELLE");
        assert_eq!(parsed.associations[0].members, vec!["Objet_9", "Objet_1"]);
    }
}
