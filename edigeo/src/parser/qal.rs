//! Parser pour les fichiers QAL (qualité / actualité des objets)

use std::collections::HashMap;

use crate::types::Quality;

/// Parse un fichier QAL décodé : identifiant du bloc `QUP` → informations
pub fn parse(content: &str) -> HashMap<String, Quality> {
    let mut qualities = HashMap::new();

    for block in content.split("RTYSA03:").skip(1) {
        let mut lines = block.lines();
        if lines.next().map(str::trim) != Some("QUP") {
            continue;
        }

        let mut id = None;
        let mut quality = Quality::default();

        for line in lines {
            let Some((key, value)) = line.split_once(':') else {
                continue;
            };
            let value = value.trim();
            let field = match key.get(..3) {
                Some("RID") => {
                    id = Some(value.to_string());
                    continue;
                }
                Some("ODA") => &mut quality.create_date,
                Some("UDA") => &mut quality.update_date,
                Some("UTY") => &mut quality.update_type,
                Some("ULO") => &mut quality.update_perennity,
                Some("RAT") => &mut quality.change_rate,
                Some("EDA") => &mut quality.end_date,
                _ => continue,
            };
            if !value.is_empty() {
                *field = Some(value.to_string());
            }
        }

        if let Some(id) = id.filter(|id| !id.is_empty()) {
            qualities.insert(id, quality);
        }
    }

    qualities
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_quality_block() {
        let data = "RTYSA03:QUP\r\nRIDSA23:Actualite_Objet_1\r\n\r\nODASD08:20080814\r\nUTYSN01:1\r\nULOSN01:2\r\nUDASD08:20241113\r\nRATSR00:\r\nEDASD00:\r\nCOCSN01:1\r\n";
        let result = parse(data);
        let q = &result["Actualite_Objet_1"];
        assert_eq!(q.create_date.as_deref(), Some("20080814"));
        assert_eq!(q.update_date.as_deref(), Some("20241113"));
        assert_eq!(q.update_type.as_deref(), Some("1"));
        assert_eq!(q.update_perennity.as_deref(), Some("2"));
        assert_eq!(q.change_rate, None);
        assert_eq!(q.end_date, None);
    }

    #[test]
    fn other_blocks_are_ignored() {
        assert!(parse("RTYSA03:QUA\r\nRIDSA03:X_1\r\n").is_empty());
        assert!(parse("").is_empty());
    }
}
