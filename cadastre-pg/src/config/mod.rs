//! Configuration des couches importées : quel type d'objet EDIGEO va dans quelle
//! table, avec quelles colonnes.
//!
//! ```json
//! {
//!   "PARCELLE_id": {
//!     "table": "parcelles",
//!     "fields": [
//!       { "source": "PREFIXE", "target": "prefixe" },
//!       { "source": "SECTION", "target": "section" },
//!       { "source": "TEX", "target": "numero" },
//!       { "source": "SUPF", "target": "contenance", "data_type": "integer" },
//!       { "source": "IDU_SECTION", "target": "section_id", "prefix_dep": true },
//!       { "source": "updateDate", "target": "maj", "data_type": "date" }
//!     ]
//!   }
//! }
//! ```
//!
//! Chaque table reçoit en plus les colonnes communes `id`, `departement`,
//! `commune`, `geometry`, `valid_from`, `valid_to` (voir [`crate::db::schema`]).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

use anyhow::{bail, Context, Result};
use serde::Deserialize;

/// Colonnes gérées par l'outil, qu'une configuration ne peut pas redéfinir
const RESERVED_COLUMNS: &[&str] = &[
    "row_id",
    "id",
    "departement",
    "commune",
    "geometry",
    "valid_from",
    "valid_to",
    "row_hash",
];

/// Configuration telle qu'écrite dans le fichier JSON
#[derive(Debug, Deserialize)]
pub struct Config {
    #[serde(flatten)]
    tables: BTreeMap<String, TableConfig>,
}

#[derive(Debug, Deserialize)]
struct TableConfig {
    table: String,
    #[serde(default)]
    fields: Vec<FieldMapping>,
    /// Ancienne option, sans effet : toute ligne est désormais comparée par empreinte
    #[serde(default, rename = "hash_geom")]
    _hash_geom: Option<bool>,
}

#[derive(Debug, Deserialize)]
struct FieldMapping {
    source: String,
    target: String,
    #[serde(default)]
    data_type: Option<String>,
    #[serde(default)]
    prefix_dep: bool,
}

/// Type d'une colonne
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DataType {
    /// Texte brut ; une valeur vide devient NULL
    Text,
    /// Entier (les formats EDIGEO `+1425.` ou `01` sont acceptés)
    Integer,
    /// Entier court
    Smallint,
    /// Entier long
    Bigint,
    /// Nombre flottant
    Float,
    /// Date : `AAAAMMJJ`, `JJ/MM/AAAA` ou `AAAA-MM-JJ`
    Date,
    /// Tableau de textes (réservé à la source `IDU_PARCELLES`)
    TextArray,
}

impl DataType {
    fn parse(name: &str) -> Option<Self> {
        Some(match name.trim().to_ascii_lowercase().as_str() {
            "text" | "varchar" | "string" => Self::Text,
            "integer" | "int" => Self::Integer,
            "smallint" => Self::Smallint,
            "bigint" => Self::Bigint,
            "float" | "double" | "double precision" | "real" => Self::Float,
            "date" | "date_fr" => Self::Date,
            "text[]" => Self::TextArray,
            _ => return None,
        })
    }

    /// Type PostgreSQL correspondant
    pub fn pg_type(self) -> &'static str {
        match self {
            Self::Text => "TEXT",
            Self::Integer => "INTEGER",
            Self::Smallint => "SMALLINT",
            Self::Bigint => "BIGINT",
            Self::Float => "DOUBLE PRECISION",
            Self::Date => "DATE",
            Self::TextArray => "TEXT[]",
        }
    }
}

/// Origine de la valeur d'une colonne
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// Attribut de l'objet (`TEX`, `SUPF`, `createDate`…)
    Attribute(String),
    /// `IDU` de la commune de la feuille
    CommuneIdu,
    /// `IDU` de la section de la feuille
    SectionIdu,
    /// `IDU` des parcelles associées à l'objet (relations `*_PARCELLE`)
    ParcelleIdus,
    /// Partie de l'`IDU` de l'objet lui-même (préfixe, section, numéro)
    IduPart(IduPart),
}

/// Composante d'un identifiant cadastral.
///
/// L'`IDU` d'une parcelle se lit `CCC PPP SS NNNN` : commune (3 caractères),
/// préfixe (3), section (2), numéro (4). Celui d'une section s'arrête à la
/// section, celui d'une subdivision de section y ajoute le numéro de feuille.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IduPart {
    /// Préfixe de section : `000`, ou le code de l'ancienne commune après une
    /// fusion, ou un quartier dans les grandes villes
    Prefixe,
    /// Section sur 2 caractères : `AB`, `0A`, ou numérique (`12`) en Alsace-Moselle
    Section,
    /// Numéro de parcelle sur 4 caractères : `0012`
    Numero,
}

impl IduPart {
    /// Extrait la composante d'un `IDU`, si celui-ci la contient
    pub fn extract(self, idu: &str) -> Option<&str> {
        if !idu.is_ascii() {
            return None;
        }
        match (self, idu.len()) {
            (Self::Prefixe, 8 | 10 | 12) => Some(&idu[3..6]),
            (Self::Section, 8 | 10 | 12) => Some(&idu[6..8]),
            (Self::Numero, 12) => Some(&idu[8..12]),
            _ => None,
        }
    }
}

/// Colonne d'une table
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnSpec {
    /// Nom de la colonne SQL
    pub name: String,
    /// Origine de la valeur
    pub source: Source,
    /// Type
    pub data_type: DataType,
    /// Préfixer la valeur par les deux premiers caractères du code commune
    pub prefix_dep: bool,
}

/// Table cible
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableSpec {
    /// Nom de la table SQL
    pub name: String,
    /// Colonnes propres à la table, dans l'ordre de la configuration
    pub columns: Vec<ColumnSpec>,
}

impl TableSpec {
    /// Signature des colonnes, pour détecter un changement de configuration
    pub fn signature(&self) -> String {
        self.columns
            .iter()
            .map(|c| {
                format!(
                    "{}:{}:{:?}:{}",
                    c.name,
                    c.data_type.pg_type(),
                    c.source,
                    c.prefix_dep
                )
            })
            .collect::<Vec<_>>()
            .join(",")
    }
}

/// Configuration validée et prête à l'emploi
#[derive(Debug, Clone)]
pub struct Layout {
    /// Tables cibles, triées par nom
    pub tables: Vec<TableSpec>,
    feature_types: HashMap<String, usize>,
}

impl Layout {
    /// Signature d'une table : ses colonnes et les types d'objets qui
    /// l'alimentent. Sert à détecter un changement de configuration.
    pub fn table_signature(&self, index: usize) -> String {
        let mut feature_types: Vec<&str> = self
            .feature_types
            .iter()
            .filter(|(_, table)| **table == index)
            .map(|(feature_type, _)| feature_type.as_str())
            .collect();
        feature_types.sort_unstable();
        format!(
            "{} <- {}",
            self.tables[index].signature(),
            feature_types.join("+")
        )
    }

    /// Table associée à un type d'objet EDIGEO (`PARCELLE_id`…), s'il est configuré
    pub fn table_index(&self, feature_type: &str) -> Option<usize> {
        self.feature_types
            .get(&normalize_feature_type(feature_type))
            .copied()
    }
}

fn normalize_feature_type(feature_type: &str) -> String {
    let upper = feature_type.trim().to_ascii_uppercase();
    upper.strip_suffix("_ID").unwrap_or(&upper).to_string()
}

/// Un identifiant SQL simple : minuscules, chiffres et `_`, 63 caractères au plus.
///
/// Un nom validé ainsi ne contient aucun caractère spécial, mais peut être un
/// mot réservé de SQL (`order`, `user`…) : il reste à le citer avec
/// [`crate::db::quote`] avant de l'insérer dans une requête.
pub fn validate_identifier(name: &str, what: &str) -> Result<()> {
    let mut chars = name.chars();
    let first_ok = chars
        .next()
        .is_some_and(|c| c.is_ascii_lowercase() || c == '_');
    if !first_ok
        || !chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        || name.len() > 63
    {
        bail!(
            "{what} invalide : « {name} » (attendu : minuscules, chiffres et _, \
             sans commencer par un chiffre, 63 caractères au plus)"
        );
    }
    Ok(())
}

impl Config {
    /// Charge un préréglage (`full`, `light`, `bati`) ou un fichier JSON
    pub fn load(spec: &str) -> Result<Self> {
        let json = match spec {
            "full" => include_str!("presets/full.json").to_string(),
            "light" => include_str!("presets/light.json").to_string(),
            "bati" => include_str!("presets/bati.json").to_string(),
            path => std::fs::read_to_string(Path::new(path)).with_context(|| {
                format!("configuration « {path} » : ni un préréglage (full, light, bati) ni un fichier lisible")
            })?,
        };
        Self::from_json(&json).with_context(|| format!("configuration « {spec} »"))
    }

    /// Analyse une configuration JSON
    pub fn from_json(json: &str) -> Result<Self> {
        serde_json::from_str(json).context("JSON de configuration invalide")
    }

    /// Valide la configuration et la met en forme pour l'import
    pub fn layout(&self) -> Result<Layout> {
        let mut tables: BTreeMap<String, TableSpec> = BTreeMap::new();
        let mut table_of_type: Vec<(String, String)> = Vec::new();

        if self.tables.is_empty() {
            bail!("la configuration ne définit aucune table");
        }

        for (feature_type, config) in &self.tables {
            validate_identifier(&config.table, "nom de table")?;
            if config.table.len() > 48 {
                bail!(
                    "nom de table « {} » trop long (48 caractères au plus)",
                    config.table
                );
            }
            if config.table.starts_with('_') {
                bail!(
                    "nom de table « {} » : le préfixe _ est réservé aux tables internes",
                    config.table
                );
            }

            let mut columns = Vec::new();
            let mut seen = HashSet::new();
            for field in &config.fields {
                // Tolérance historique : la colonne `id` est toujours gérée par l'outil
                if field.target == "id" {
                    continue;
                }
                let context = || format!("{feature_type}, colonne « {} »", field.target);
                validate_identifier(&field.target, "nom de colonne").with_context(context)?;
                if RESERVED_COLUMNS.contains(&field.target.as_str()) {
                    bail!("{} : nom réservé", context());
                }
                if field.target.starts_with('_') {
                    bail!(
                        "{} : le préfixe _ est réservé aux colonnes internes",
                        context()
                    );
                }
                if !seen.insert(field.target.clone()) {
                    bail!("{} : définie deux fois", context());
                }

                let source = match field.source.as_str() {
                    "IDU_COMMUNE" => Source::CommuneIdu,
                    "IDU_SECTION" => Source::SectionIdu,
                    "IDU_PARCELLES" => Source::ParcelleIdus,
                    "PREFIXE" => Source::IduPart(IduPart::Prefixe),
                    "SECTION" => Source::IduPart(IduPart::Section),
                    "NUMERO" => Source::IduPart(IduPart::Numero),
                    "" => bail!("{} : source vide", context()),
                    other => Source::Attribute(other.to_string()),
                };

                let data_type = match (&field.data_type, &source) {
                    (None, Source::ParcelleIdus) => DataType::TextArray,
                    (None, _) => DataType::Text,
                    (Some(name), _) => DataType::parse(name).with_context(|| {
                        format!(
                            "{} : type « {name} » inconnu (text, integer, smallint, bigint, \
                             float, date, text[])",
                            context()
                        )
                    })?,
                };
                if (data_type == DataType::TextArray) != (source == Source::ParcelleIdus) {
                    bail!(
                        "{} : le type text[] va de pair avec la source IDU_PARCELLES",
                        context()
                    );
                }

                if field.prefix_dep && !matches!(data_type, DataType::Text | DataType::TextArray) {
                    bail!("{} : prefix_dep ne s'applique qu'aux textes", context());
                }

                columns.push(ColumnSpec {
                    name: field.target.clone(),
                    source,
                    data_type,
                    prefix_dep: field.prefix_dep,
                });
            }

            match tables.get(&config.table) {
                Some(existing) if existing.columns != columns => bail!(
                    "la table « {} » est alimentée par plusieurs types d'objets avec des colonnes différentes",
                    config.table
                ),
                Some(_) => {}
                None => {
                    tables.insert(
                        config.table.clone(),
                        TableSpec {
                            name: config.table.clone(),
                            columns,
                        },
                    );
                }
            }
            let normalized = normalize_feature_type(feature_type);
            if table_of_type.iter().any(|(known, _)| *known == normalized) {
                bail!(
                    "le type d'objet « {normalized} » est défini plusieurs fois \
                     (« {feature_type} » et une autre écriture du même type)"
                );
            }
            table_of_type.push((normalized, config.table.clone()));
        }

        let tables: Vec<TableSpec> = tables.into_values().collect();
        let feature_types = table_of_type
            .into_iter()
            .map(|(feature_type, table)| {
                let index = tables.iter().position(|t| t.name == table).unwrap();
                (feature_type, index)
            })
            .collect();

        Ok(Layout {
            tables,
            feature_types,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presets_are_valid() {
        for preset in ["full", "light", "bati"] {
            let layout = Config::load(preset).unwrap().layout().unwrap();
            assert!(!layout.tables.is_empty(), "{preset}");
        }
        let full = Config::load("full").unwrap().layout().unwrap();
        assert!(full.table_index("PARCELLE_id").is_some());
        assert_eq!(
            full.table_index("PARCELLE_id"),
            full.table_index("parcelle")
        );
        assert!(full.table_index("INCONNU_id").is_none());
    }

    #[test]
    fn types_and_computed_sources() {
        let layout = Config::from_json(
            r#"{"BATIMENT_id": {"table": "bati", "hash_geom": true, "fields": [
                {"source": "IDU", "target": "id"},
                {"source": "DUR", "target": "dur", "data_type": "integer"},
                {"source": "updateDate", "target": "maj", "data_type": "date"},
                {"source": "IDU_PARCELLES", "target": "parcelles", "prefix_dep": true}
            ]}}"#,
        )
        .unwrap()
        .layout()
        .unwrap();
        let columns = &layout.tables[0].columns;
        assert_eq!(columns.len(), 3); // `id` est ignorée
        assert_eq!(columns[0].data_type, DataType::Integer);
        assert_eq!(columns[1].data_type, DataType::Date);
        assert_eq!(columns[2].source, Source::ParcelleIdus);
        assert_eq!(columns[2].data_type, DataType::TextArray);
    }

    #[test]
    fn idu_parts() {
        // Parcelle : commune 001, préfixe 000, section AB, numéro 0237
        let parcelle = "001000AB0237";
        assert_eq!(IduPart::Prefixe.extract(parcelle), Some("000"));
        assert_eq!(IduPart::Section.extract(parcelle), Some("AB"));
        assert_eq!(IduPart::Numero.extract(parcelle), Some("0237"));
        // Commune absorbée (préfixe 548), section à une lettre, section numérique de Moselle
        assert_eq!(IduPart::Prefixe.extract("4345480A0012"), Some("548"));
        assert_eq!(IduPart::Section.extract("4345480A0012"), Some("0A"));
        assert_eq!(IduPart::Section.extract("001000190004"), Some("19"));
        // Section (8 caractères) et subdivision de section (10) : pas de numéro
        assert_eq!(IduPart::Section.extract("555829AB"), Some("AB"));
        assert_eq!(IduPart::Prefixe.extract("555829AB01"), Some("829"));
        assert_eq!(IduPart::Numero.extract("555829AB01"), None);
        // Commune (3 caractères) ou valeur inattendue
        assert_eq!(IduPart::Prefixe.extract("001"), None);
        assert_eq!(IduPart::Section.extract("é01000AB023"), None);

        let layout = Config::from_json(
            r#"{"PARCELLE_id": {"table": "p", "fields": [
                {"source": "PREFIXE", "target": "prefixe"},
                {"source": "SECTION", "target": "section"},
                {"source": "NUMERO", "target": "numero", "data_type": "integer"}
            ]}}"#,
        )
        .unwrap()
        .layout()
        .unwrap();
        let sources: Vec<&Source> = layout.tables[0].columns.iter().map(|c| &c.source).collect();
        assert_eq!(
            sources,
            [
                &Source::IduPart(IduPart::Prefixe),
                &Source::IduPart(IduPart::Section),
                &Source::IduPart(IduPart::Numero)
            ]
        );
    }

    #[test]
    fn invalid_configurations_are_rejected() {
        let reject = |json: &str| Config::from_json(json).and_then(|c| c.layout()).is_err();
        // Injection SQL par le nom de table ou de colonne
        assert!(reject(
            r#"{"A_id": {"table": "t; DROP TABLE x", "fields": []}}"#
        ));
        assert!(reject(
            r#"{"A_id": {"table": "t", "fields": [{"source": "X", "target": "a b"}]}}"#
        ));
        assert!(reject(r#"{"A_id": {"table": "Parcelles", "fields": []}}"#));
        assert!(reject(r#"{"A_id": {"table": "_interne", "fields": []}}"#));
        // Nom réservé, doublon, type inconnu
        assert!(reject(
            r#"{"A_id": {"table": "t", "fields": [{"source": "X", "target": "geometry"}]}}"#
        ));
        assert!(reject(
            r#"{"A_id": {"table": "t", "fields": [{"source": "X", "target": "a"}, {"source": "Y", "target": "a"}]}}"#
        ));
        assert!(reject(
            r#"{"A_id": {"table": "t", "fields": [{"source": "X", "target": "a", "data_type": "jsonb"}]}}"#
        ));
        // Noms utilisés en interne par les tables de transit et la fusion
        for name in ["_source", "_valide", "_x"] {
            assert!(reject(&format!(
                r#"{{"A_id": {{"table": "t", "fields": [{{"source": "X", "target": "{name}"}}]}}}}"#
            )));
        }
        // … alors que « source » et « valide » sont des noms de colonne permis
        assert!(!reject(
            r#"{"A_id": {"table": "t", "fields": [
                {"source": "X", "target": "source"}, {"source": "Y", "target": "valide"}]}}"#
        ));
        // Le même type d'objet écrit de deux façons
        assert!(reject(
            r#"{"PARCELLE_id": {"table": "a", "fields": []}, "parcelle": {"table": "b", "fields": []}}"#
        ));
        // text[] sans IDU_PARCELLES
        assert!(reject(
            r#"{"A_id": {"table": "t", "fields": [{"source": "X", "target": "a", "data_type": "text[]"}]}}"#
        ));
        // Deux types vers la même table avec des colonnes différentes
        assert!(reject(
            r#"{"A_id": {"table": "t", "fields": [{"source": "X", "target": "a"}]},
                "B_id": {"table": "t", "fields": [{"source": "X", "target": "b"}]}}"#
        ));
        assert!(reject("{}"));
    }
}
