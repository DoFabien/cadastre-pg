//! Parser pour les fichiers THF (métadonnées du lot)

use encoding_rs::Encoding;

use crate::types::ThfData;

/// Parse un fichier THF pour en extraire l'encodage et l'année de l'export
///
/// Ne peut pas échouer : un champ absent ou illisible prend sa valeur par défaut.
pub fn parse(data: &[u8]) -> ThfData {
    let content = String::from_utf8_lossy(data);

    ThfData {
        encoding: field(&content, "CSET")
            .map(cset_to_encoding)
            .unwrap_or(encoding_rs::ISO_8859_15),
        year: field(&content, "TDASD")
            .and_then(|date| date.get(..4))
            .and_then(|year| year.parse().ok()),
    }
}

/// Valeur de la première ligne dont la clé commence par `prefix`
fn field<'a>(content: &'a str, prefix: &str) -> Option<&'a str> {
    content
        .lines()
        .find(|line| line.starts_with(prefix))
        .and_then(|line| line.split_once(':'))
        .map(|(_, value)| value.trim())
}

/// Correspondance entre les jeux de caractères EDIGEO et les encodages.
///
/// Les fichiers de la DGFiP déclarent `IRV` ou `8859-1` mais contiennent du
/// Latin-9 (ISO-8859-15), sur-ensemble utile pour « œ » et « € ».
fn cset_to_encoding(cset: &str) -> &'static Encoding {
    match cset.to_ascii_uppercase().as_str() {
        "8859-2" => encoding_rs::ISO_8859_2,
        "8859-3" => encoding_rs::ISO_8859_3,
        "8859-4" => encoding_rs::ISO_8859_4,
        "8859-5" => encoding_rs::ISO_8859_5,
        "8859-6" => encoding_rs::ISO_8859_6,
        "8859-7" => encoding_rs::ISO_8859_7,
        "8859-8" => encoding_rs::ISO_8859_8,
        "8859-9" => encoding_rs::WINDOWS_1254,
        // IRV, 646-FRANCE, 8859-1, 8859-15 et valeurs inconnues
        _ => encoding_rs::ISO_8859_15,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encoding_from_cset() {
        for (data, expected) in [
            (&b"CSET 03:IRV\r\n"[..], "ISO-8859-15"),
            (b"CSETCC:8859-1\r\n", "ISO-8859-15"),
            (b"CSET 06:8859-2\r\n", "ISO-8859-2"),
            (b"OTHER:value\r\n", "ISO-8859-15"),
        ] {
            assert_eq!(parse(data).encoding.name(), expected);
        }
    }

    #[test]
    fn year_from_tdasd() {
        assert_eq!(parse(b"TDASD08:20250923\r\n").year, Some(2025));
        assert_eq!(parse(b"OTHER:value\r\n").year, None);
        assert_eq!(parse(b"TDASD00:\r\n").year, None);
    }
}
