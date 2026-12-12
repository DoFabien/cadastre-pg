//! Parser pour les fichiers GEO (système de coordonnées)

use crate::types::Projection;
use crate::EdigeoError;

/// Correspondance entre les codes de projection EDIGEO et les codes EPSG.
///
/// Les codes marqués « historique » ne sont plus produits par la DGFiP mais
/// restent reconnus pour d'anciens millésimes.
const PROJECTIONS: &[(&str, u32)] = &[
    ("LAMB93", 2154),
    ("RGF93CC42", 3942),
    ("RGF93CC43", 3943),
    ("RGF93CC44", 3944),
    ("RGF93CC45", 3945),
    ("RGF93CC46", 3946),
    ("RGF93CC47", 3947),
    ("RGF93CC48", 3948),
    ("RGF93CC49", 3949),
    ("RGF93CC50", 3950),
    // Antilles (Guadeloupe, Martinique, Saint-Martin, Saint-Barthélemy)
    ("RGAF09UTM20", 5490),
    // Guyane
    ("RGFG95UTM22", 2972),
    // La Réunion
    ("RGR92UTM40S", 2975),
    // Mayotte
    ("RGM04UTM38S", 4471),
    // Saint-Pierre-et-Miquelon
    ("RGSPM06U21", 4467),
    // Historique
    ("GUAD48UTM20", 2970),
    ("MART38UTM20", 2973),
    ("RGR92UTM", 2975),
    ("RGM04", 4471),
];

/// Parse un fichier GEO pour en extraire la projection (champ `RELSA`)
pub fn parse(data: &[u8]) -> Result<Projection, EdigeoError> {
    let content = String::from_utf8_lossy(data);

    let code = content
        .lines()
        .find(|line| line.starts_with("REL"))
        .and_then(|line| line.split_once(':'))
        .map(|(_, value)| value.trim())
        .ok_or_else(|| {
            EdigeoError::UnknownProjection("champ RELSA absent du fichier GEO".to_string())
        })?;

    PROJECTIONS
        .iter()
        .find(|(name, _)| code.eq_ignore_ascii_case(name))
        .map(|&(name, epsg)| Projection { epsg, name })
        .ok_or_else(|| EdigeoError::UnknownProjection(code.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn epsg(code: &str) -> Result<u32, EdigeoError> {
        let data = format!(
            "BOMT 12:X.GEO\r\nRTYSA03:GEO\r\nRELSA{:02}:{}\r\n",
            code.len(),
            code
        );
        parse(data.as_bytes()).map(|p| p.epsg)
    }

    #[test]
    fn metropole() {
        assert_eq!(epsg("LAMB93").unwrap(), 2154);
        assert_eq!(epsg("RGF93CC46").unwrap(), 3946);
    }

    #[test]
    fn outre_mer_codes_produced_by_dgfip() {
        assert_eq!(epsg("RGAF09UTM20").unwrap(), 5490);
        assert_eq!(epsg("RGFG95UTM22").unwrap(), 2972);
        assert_eq!(epsg("RGR92UTM40S").unwrap(), 2975);
        assert_eq!(epsg("RGM04UTM38S").unwrap(), 4471);
    }

    #[test]
    fn unknown_projection_is_an_error() {
        assert!(matches!(
            epsg("UNKNOWN_PROJ"),
            Err(EdigeoError::UnknownProjection(msg)) if msg == "UNKNOWN_PROJ"
        ));
        assert!(parse(b"rien d'utile\r\n").is_err());
    }
}
