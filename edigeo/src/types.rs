//! Types de données pour le crate edigeo

use geo::{Geometry, Point};
use std::collections::HashMap;

use crate::EdigeoError;

/// Résultat du parsing d'une archive EDIGEO
#[derive(Debug)]
pub struct ParseResult {
    /// Tous les objets de l'archive, groupés par type (`PARCELLE_id`,
    /// `SECTION_id`…) et triés par identifiant. Un objet dont la géométrie est
    /// inexploitable y figure aussi, avec [`Feature::geometry`] à `None`.
    pub features: HashMap<String, Vec<Feature>>,

    /// Associations entre objets (bâtiment ↔ parcelle, numéro de voie ↔ parcelle…)
    pub relations: Vec<Relation>,

    /// Projection source déclarée dans le fichier GEO
    pub projection: Projection,

    /// Année de l'export (champ `TDASD` du fichier THF), si lisible
    pub year: Option<u16>,

    /// L'archive n'a pas de fichier THF : ses données ont été lues avec
    /// l'encodage par défaut (ISO-8859-15) et [`ParseResult::year`] est inconnue
    pub thf_missing: bool,

    /// Identité de l'archive déduite de son nom (département, commune, feuille),
    /// si le nom suit la convention `edigeo-<commune><préfixe><section><feuille>`
    pub archive: Option<ArchiveName>,

    /// Géométries qui n'ont pas pu être reconstruites, avec la raison. Rien n'est
    /// inventé à leur place : l'objet concerné reste dans `features`, sans géométrie.
    pub errors: Vec<EdigeoError>,
}

impl ParseResult {
    /// Nombre total d'objets, avec ou sans géométrie
    pub fn feature_count(&self) -> usize {
        self.features.values().map(Vec::len).sum()
    }

    /// Types d'objets présents, triés
    pub fn feature_types(&self) -> Vec<&str> {
        let mut types: Vec<&str> = self.features.keys().map(String::as_str).collect();
        types.sort_unstable();
        types
    }
}

/// Un objet cadastral avec sa géométrie et ses attributs
#[derive(Debug, Clone, PartialEq)]
pub struct Feature {
    /// Identifiant métier : l'attribut `IDU` s'il existe, sinon `object_id`
    pub id: String,

    /// Identifiant interne EDIGEO (`Objet_123`), stable d'un millésime à l'autre
    pub object_id: String,

    /// Géométrie, dans la projection source. `None` si le contour décrit dans
    /// l'archive est inexploitable (non fermé, de surface nulle, primitive
    /// absente…) : la raison figure dans [`ParseResult::errors`].
    pub geometry: Option<Geometry>,

    /// Position approximative d'un objet sans géométrie : centre du tracé
    /// inexploitable présent dans l'archive, dans la projection source. Ce n'est
    /// pas la géométrie de l'objet, seulement de quoi le situer. `None` si
    /// `geometry` est renseignée ou si l'archive ne donne aucune coordonnée.
    pub approximate_position: Option<Point>,

    /// Attributs (clé sans suffixe `_id`), complétés des informations de qualité :
    /// `createDate`, `updateDate`, `type_update`, `peren_maj`, `tx_changement`,
    /// `date_fin_valid`
    pub properties: HashMap<String, String>,

    /// Type d'objet (ex. `PARCELLE_id`)
    pub feature_type: String,
}

/// Association entre objets
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Relation {
    /// Nom de la relation (`BATIMENT_PARCELLE`, `NUMVOIE_PARCELLE`…)
    pub kind: String,
    /// Objets liés, dans l'ordre du fichier
    pub members: Vec<RelationMember>,
}

/// Membre d'une association
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelationMember {
    /// Identifiant interne EDIGEO de l'objet
    pub object_id: String,
    /// Type de l'objet (ex. `PARCELLE_id`)
    pub feature_type: String,
    /// Identifiant métier de l'objet (`IDU` s'il existe, sinon `object_id`)
    pub id: String,
}

/// Informations de projection
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Projection {
    /// Code EPSG
    pub epsg: u32,

    /// Nom de la projection dans le fichier EDIGEO
    pub name: &'static str,
}

/// Identité d'une archive déduite de son nom de fichier
///
/// `edigeo-39001000AB01.tar.bz2` → commune `39001`, préfixe `000`, section `AB`,
/// feuille `01`. Le préfixe `edigeo-cc-` (projections coniques conformes) est accepté.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ArchiveName {
    /// Code INSEE de la commune (5 caractères)
    pub commune: String,
    /// Reste de l'identifiant : préfixe (3), section (2), feuille (2)
    pub feuille: String,
}

impl ArchiveName {
    /// Code département : 2 caractères en métropole (`39`, `2A`), 3 outre-mer (`971`)
    pub fn departement(&self) -> &str {
        let length = if self.commune.starts_with("97") || self.commune.starts_with("98") {
            3
        } else {
            2
        };
        self.commune.get(..length).unwrap_or(&self.commune)
    }

    /// Préfixe à ajouter aux identifiants `IDU` pour les rendre uniques France
    /// entière : toujours les 2 premiers caractères du code commune, de sorte que
    /// préfixe + IDU commence par le code INSEE de la commune.
    pub fn id_prefix(&self) -> &str {
        self.commune.get(..2).unwrap_or(&self.commune)
    }
}

/// Données extraites du fichier THF
#[derive(Debug)]
pub struct ThfData {
    /// Encodage des fichiers texte
    pub encoding: &'static encoding_rs::Encoding,

    /// Année de l'export
    pub year: Option<u16>,
}

/// Informations de qualité d'un objet (bloc `QUP` du fichier QAL)
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Quality {
    /// Date de création (`ODA`, AAAAMMJJ)
    pub create_date: Option<String>,
    /// Date de mise à jour (`UDA`, AAAAMMJJ)
    pub update_date: Option<String>,
    /// Type de mise à jour (`UTY`)
    pub update_type: Option<String>,
    /// Pérennité de la mise à jour (`ULO`)
    pub update_perennity: Option<String>,
    /// Taux de changement (`RAT`)
    pub change_rate: Option<String>,
    /// Date de fin de validité (`EDA`, AAAAMMJJ)
    pub end_date: Option<String>,
}
