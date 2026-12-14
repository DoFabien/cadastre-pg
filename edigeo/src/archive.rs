//! Lecture des archives EDIGEO (.tar.bz2)

use bzip2::read::BzDecoder;
use std::io::Read;
use std::path::Path;
use tar::Archive;

use crate::types::ArchiveName;
use crate::EdigeoError;

/// Contenu extrait d'une archive EDIGEO
#[derive(Debug, Default)]
pub struct EdigeoArchive {
    /// Fichier THF (métadonnées du lot : encodage, année), `None` s'il est absent.
    ///
    /// La DGFiP livre quelques archives sans THF dont les données sont complètes :
    /// elles se lisent avec l'encodage par défaut (ISO-8859-15).
    pub thf: Option<Vec<u8>>,

    /// Fichier GEO (système de coordonnées)
    pub geo: Vec<u8>,

    /// Fichier QAL (qualité / actualité des objets), vide s'il est absent
    pub qal: Vec<u8>,

    /// Fichiers VEC (données vectorielles) : (nom, contenu), triés par nom
    pub vec: Vec<(String, Vec<u8>)>,
}

/// Extrait une archive EDIGEO en mémoire
pub fn extract(path: &Path) -> Result<EdigeoArchive, EdigeoError> {
    let file = std::fs::File::open(path)?;
    read(file)
}

/// Lit une archive EDIGEO `.tar.bz2` depuis un flux
pub fn read(reader: impl Read) -> Result<EdigeoArchive, EdigeoError> {
    let mut archive = Archive::new(BzDecoder::new(reader));

    let mut thf = None;
    let mut geo = None;
    let mut qal = None;
    let mut vec = Vec::new();

    for entry in archive.entries()? {
        let mut entry = entry?;
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let name = entry
            .path()?
            .file_name()
            .map(|n| n.to_string_lossy().to_uppercase())
            .unwrap_or_default();
        let extension = name.rsplit_once('.').map_or("", |(_, extension)| extension);

        let slot = match extension {
            "THF" => &mut thf,
            "GEO" => &mut geo,
            "QAL" => &mut qal,
            "VEC" => {
                let mut content = Vec::with_capacity(initial_capacity(entry.size()));
                entry.read_to_end(&mut content)?;
                vec.push((name, content));
                continue;
            }
            // DIC, SCD, GEN… ne sont pas nécessaires
            _ => continue,
        };
        let mut content = Vec::with_capacity(initial_capacity(entry.size()));
        entry.read_to_end(&mut content)?;
        *slot = Some(content);
    }

    if vec.is_empty() {
        return Err(EdigeoError::MissingFile("VEC".into()));
    }
    vec.sort_by(|a, b| a.0.cmp(&b.0));

    Ok(EdigeoArchive {
        thf,
        geo: geo.ok_or_else(|| EdigeoError::MissingFile("GEO".into()))?,
        qal: qal.unwrap_or_default(),
        vec,
    })
}

/// Réservation initiale pour lire un fichier de l'archive. La taille annoncée
/// par l'en-tête tar n'est pas fiable (archive corrompue ou forgée) : au-delà
/// d'un plafond, le tampon grandit au fil de la lecture réelle.
fn initial_capacity(declared: u64) -> usize {
    const MAX: u64 = 16 * 1024 * 1024;
    declared.min(MAX) as usize
}

impl ArchiveName {
    /// Déduit l'identité d'une archive de son nom de fichier.
    ///
    /// Retourne `None` si le nom ne suit pas la convention de cadastre.data.gouv.fr.
    pub fn from_path(path: &Path) -> Option<Self> {
        let name = path.file_name()?.to_str()?;
        let lower = name.to_ascii_lowercase();
        let rest = lower
            .strip_prefix("edigeo-cc-")
            .or_else(|| lower.strip_prefix("edigeo-"))?;
        let code = rest.split('.').next()?.to_ascii_uppercase();

        // commune (5) + préfixe (3) + section (2) + feuille (2)
        if code.len() != 12 || !code.is_ascii() {
            return None;
        }
        let (commune, feuille) = code.split_at(5);
        // Chiffres uniquement, sauf la Corse : 2A et 2B
        let commune_ok = commune.chars().enumerate().all(|(i, ch)| {
            ch.is_ascii_digit() || (i == 1 && matches!(ch, 'A' | 'B') && commune.starts_with('2'))
        });
        if !commune_ok || !feuille.chars().all(|ch| ch.is_ascii_alphanumeric()) {
            return None;
        }

        Some(Self {
            commune: commune.to_string(),
            feuille: feuille.to_string(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_missing_file_is_an_error() {
        assert!(extract(Path::new("nonexistent.tar.bz2")).is_err());
    }

    #[test]
    fn archive_name_metropole() {
        let a = ArchiveName::from_path(Path::new("/x/edigeo-39001000AB01.tar.bz2")).unwrap();
        assert_eq!(a.commune, "39001");
        assert_eq!(a.feuille, "000AB01");
        assert_eq!(a.departement(), "39");
        assert_eq!(a.id_prefix(), "39");
    }

    #[test]
    fn archive_name_corse_dom_and_cc() {
        let a = ArchiveName::from_path(Path::new("edigeo-2A0010000A01.tar.bz2")).unwrap();
        assert_eq!(a.departement(), "2A");

        let a = ArchiveName::from_path(Path::new("EDIGEO-97101000AB01.tar.bz2")).unwrap();
        assert_eq!(a.commune, "97101");
        assert_eq!(a.departement(), "971");
        assert_eq!(a.id_prefix(), "97");

        let a = ArchiveName::from_path(Path::new("edigeo-cc-39001000AB01.tar.bz2")).unwrap();
        assert_eq!(a.commune, "39001");
    }

    #[test]
    fn declared_size_does_not_drive_allocation() {
        assert_eq!(initial_capacity(1234), 1234);
        assert_eq!(initial_capacity(u64::MAX), 16 * 1024 * 1024);

        // Un fichier sans extension nommé « VEC » n'est pas un fichier VEC
        let dir = std::env::temp_dir().join(format!("edigeo-archive-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("edigeo-39001000AB01.tar.bz2");
        let file = std::fs::File::create(&path).unwrap();
        let mut builder = tar::Builder::new(bzip2::write::BzEncoder::new(
            file,
            bzip2::Compression::fast(),
        ));
        for name in ["VEC", "E0001.THF", "E0001.GEO"] {
            let mut header = tar::Header::new_gnu();
            header.set_size(1);
            header.set_cksum();
            builder.append_data(&mut header, name, &b"x"[..]).unwrap();
        }
        builder.into_inner().unwrap().finish().unwrap();
        let result = extract(&path);
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(matches!(result, Err(EdigeoError::MissingFile(name)) if name == "VEC"));
    }

    #[test]
    fn archive_name_rejects_other_names() {
        // A et B ne désignent que la Corse
        assert!(ArchiveName::from_path(Path::new("edigeo-3A0010000A01.tar.bz2")).is_none());
        assert!(ArchiveName::from_path(Path::new("edigeo-2B0010000A01.tar.bz2")).is_some());
        assert!(ArchiveName::from_path(Path::new("fichier.tar.bz2")).is_none());
        assert!(ArchiveName::from_path(Path::new("edigeo-39.tar.bz2")).is_none());
        assert!(ArchiveName::from_path(Path::new("edigeo-3X001000AB01.tar.bz2")).is_none());
    }
}
